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

use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post};
use paperclip_db::agent_settings::SettingsChange;
use paperclip_db::assets::{Asset, Branding};
use paperclip_db::budgets::{Answer, Scope};
use paperclip_db::built_in_agents::NewBuiltIn;
use paperclip_db::fast_responses::FastTurn;
use paperclip_db::new_projects::{NewProject, ProjectMade, ProjectPage};
use paperclip_db::{
    AgentUpdate, ByServer, IssueCreator, SecretRef, Store, UserSecretDeclarationRef, fmt_time,
};
use paperclip_domain::appearance::Appearance;
use paperclip_domain::{
    AdapterType, AgentRole, AgentStatus, ApprovalStatus, ApprovalType, CompanyStatus,
    DEFAULT_ISSUE_PREFIX, GoalLevel, GoalStatus, HeartbeatRun, ProjectStatus,
};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, hash_agent_key, sha256_hex};
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_adapter_switches::require_offered;
use crate::routes_agent_instructions::{owner_of, reads_instructions, require_host_right};
use crate::routes_agent_settings::{fingerprint, settings_as_read};
use crate::routes_assets::{change_branding, company_with_logo, logo_id, require_logo, with_logo};
use crate::routes_budgets::{amount, limit_month, monthly};
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;
use crate::routes_project_repositories::FirstRepositories;
use crate::routes_project_tools::{may_make_projects, only_talks};
use crate::routes_project_workspaces::{shown as shown_workspace, told as workspace_refused};
use crate::routes_secrets::check_readable;
use crate::services::agent_accounts;
use crate::services::agent_config::{masked, unmasked};
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::agent_first_files::FirstFiles;
use crate::services::agent_identity::ensure as identity_of;
use crate::services::agent_instructions::{self as instructions, Owner, synced};
use crate::services::agent_skills;
use crate::services::attention_receipts::Handled;
use crate::services::authorization::{
    issue_creator, issue_readable, read_scope, redact_issue_references, require_readable_approval,
    require_readable_project, require_readable_run,
};
use crate::services::built_in_setup;
use crate::services::built_in_skills;
use crate::services::fast_responses::acknowledge;
use crate::services::live_runs::spent;
use crate::services::new_tasks;
use crate::services::secrets::global_provider;
use crate::services::workspace_policy::{self, new_project_policy};

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

/// So many short descriptions of projects are given at once.
const MOST_SUMMARIES: i64 = 50;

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
        .route("/api/agents/{id}/identity", get(agent_identity))
        .route("/api/agents/{id}/pause", post(agent_pause))
        .route("/api/agents/{id}/resume", post(agent_resume))
        .route("/api/agents/{id}/lifecycle/retry", post(retry_lifecycle))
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
pub(crate) fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

/// Board after the company gate: cross-company agents already got 404
/// from `require_company`; same-company agents get the honest 403.
fn require_company_board(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    actor.require_board()
}

/// Who may start, stop, remove and hand out keys for a company's agents
/// (TS `assertBoardCanManageAgentsForCompany`).
pub(crate) async fn require_agent_manager(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<(), ApiError> {
    require_company_board(actor, company_id)?;
    assert_company_permission(state, actor, company_id, "agents:create").await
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
/// people get them with everything masked that may be a secret.
fn strip_agent_config(actor: &Actor, value: &mut Value) {
    let hidden = matches!(actor, Actor::Agent { .. });
    if let Some(obj) = value.as_object_mut() {
        for key in ["adapterConfig", "runtimeConfig"] {
            if let Some(config) = obj.get_mut(key) {
                *config = match hidden {
                    true => json!({}),
                    false => masked(config),
                };
            }
        }
    }
}

/// The settings in a request, with what is masked in them put back from
/// what is saved.
pub(crate) fn unmask_settings(
    mut body: Value,
    saved: Option<&paperclip_domain::Agent>,
) -> Result<Value, ApiError> {
    let of = |config: fn(&paperclip_domain::Agent) -> &Value| saved.map_or(&Value::Null, config);
    for (key, saved) in [
        ("adapterConfig", of(|agent| &agent.adapter_config)),
        ("runtimeConfig", of(|agent| &agent.runtime_config)),
    ] {
        if let Some(sent) = body.get_mut(key) {
            *sent = unmasked(sent, saved)?;
        }
    }
    Ok(body)
}

pub(crate) fn agent_value(
    actor: &Actor,
    agent: &paperclip_domain::Agent,
) -> Result<Value, ApiError> {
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

/// How an agent is to look, if that is said.
fn present_appearance(body: &Value) -> Result<Option<Appearance>, ApiError> {
    let wrong = || ApiError::validation("invalid field: appearance");
    let said = body.get("appearance").map(Appearance::parse);
    said.map(|said| said.ok_or_else(wrong)).transpose()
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

pub(crate) async fn fetch_agent(
    store: &Store,
    id: Uuid,
) -> Result<paperclip_domain::Agent, ApiError> {
    Ok(store.get_agent(id).await?)
}

// -- companies -------------------------------------------------------------

#[derive(serde::Deserialize)]
struct CompanyDirectoryQuery {
    scope: Option<String>,
}

async fn list_companies(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<CompanyDirectoryQuery>,
) -> JsonResult {
    actor.require_board()?;
    let accessible = match query.scope.as_deref() {
        None => false,
        Some("accessible") => true,
        Some(_) => {
            return Err(ApiError::bad_request(
                "scope must be a single accessible value when provided",
            ));
        }
    };
    let mut companies = state.store.list_companies().await?;
    companies.retain(|company| {
        if accessible {
            actor.has_company_membership(company.id)
        } else {
            actor.can_access_company(company.id)
        }
    });
    let logos = state.store.company_logos().await?;
    let shown = companies.iter();
    let shown = shown.map(|company| with_logo(company, logos.get(&company.id).copied()));
    ok(Value::Array(shown.collect::<Result<_, _>>()?))
}

async fn create_company(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> JsonResult {
    actor.require_instance_admin()?;
    object(&body)?;
    let name = required_str(&body, "name")?;
    let prefix = opt_str(&body, "issuePrefix")?.unwrap_or_else(|| DEFAULT_ISSUE_PREFIX.to_owned());
    let owner = board_user_id(&actor);
    let grants = crate::routes_access::grants_for_human_role("owner");
    let company = state
        .store
        .create_company_with_owner(&name, &prefix, &owner, &grants)
        .await?;
    built_in_skills::company_made();
    created(with_logo(&company, None)?)
}

async fn get_company(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let company = fetch_company(&state.store, cid).await?;
    ok(company_with_logo(&state, &company).await?)
}

async fn patch_company(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    fetch_company(&state.store, cid).await?;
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
    budget.map(amount).transpose()?;
    let require_board = opt_bool(&body, "requireBoardApprovalForNewAgents")?;
    let logo = body.get("logoAssetId").map(logo_id).transpose()?;
    if let Some(Some(logo)) = logo {
        require_logo(&state, &actor, cid, logo).await?;
    }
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
    if let Some(cents) = budget {
        // Only the board gets here with one.
        let by = board_user_id(&actor);
        limit_month(&state, cid, (Scope::Company, cid), cents, Some(&by)).await?;
    }
    // Last, as the logo before is gone then.
    if let Some(logo) = logo {
        let change = Branding {
            logo: Some(logo),
            ..Branding::default()
        };
        let details = json!({ "logoAssetId": logo });
        let changed = change_branding(&state, &actor, cid, &change, &details).await?;
        return ok(changed.0);
    }
    ok(company_with_logo(&state, &updated).await?)
}

async fn delete_company(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    fetch_company(&state.store, cid).await?;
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
pub(crate) const ADAPTER_CONFIG_CREDENTIAL_ALLOWLIST: &[&str] = &[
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
/// unchanged, and are masked on read.
pub(crate) fn reject_credential_adapter_config(value: &Value) -> Result<(), ApiError> {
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
pub(crate) struct ParsedUserSecretBinding {
    pub(crate) key: String,
    pub(crate) version_selector: String,
    pub(crate) required: bool,
    pub(crate) allow_missing_override: bool,
}

pub(crate) fn parse_user_secret_binding(value: &Value) -> Option<ParsedUserSecretBinding> {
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
pub(crate) fn looks_like_credential_token(value: &str) -> bool {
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
pub(crate) fn is_env_var_name(text: &str) -> bool {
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
pub(crate) struct ParsedPlainSecretBinding {
    pub(crate) secret_id: Uuid,
    pub(crate) version_selector: String,
    pub(crate) projection_class: Option<String>,
    projection_allowlist_key: Option<String>,
}

pub(crate) fn parse_plain_secret_binding(value: &Value) -> Option<ParsedPlainSecretBinding> {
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
/// secret existence via `get_secret` (absent/deleted/foreign ⇒ 404;
/// non-company scope ⇒ 422). Wire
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
        let secret = secret
            .filter(|row| {
                row.company_id == company_id && row.status != "deleted" && row.deleted_at.is_none()
            })
            .ok_or_else(|| ApiError::not_found("Secret not found"))?;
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

/// The files a new agent begins with, if its adapter reads them (TS
/// `materializeDefaultInstructionsBundleForNewAgent`).
fn first_files(
    actor: &Actor,
    body: &Value,
    company: &paperclip_domain::Company,
    role: &AgentRole,
    adapter_type: &AdapterType,
) -> Result<Option<FirstFiles>, ApiError> {
    let asked = FirstFiles::asked(&body["instructionsBundle"])?;
    let is_first = opt_bool(body, "onboardingFirstAgent")? == Some(true);
    if !reads_instructions(adapter_type.as_str()) {
        return Ok(None);
    }
    let config = &body["adapterConfig"];
    if config.get("promptTemplate").is_some() || config.get("bootstrapPromptTemplate").is_some() {
        return Err(ApiError::validation(
            "New agents must use instructionsBundle/AGENTS.md instead of \
             adapterConfig.promptTemplate or bootstrapPromptTemplate",
        ));
    }
    // Only a person sets up a company.
    if is_first && matches!(actor, Actor::Board { .. }) {
        let name = body["name"].as_str().unwrap_or_default();
        return Ok(Some(FirstFiles::of_first_agent(name, &company.name)));
    }
    Ok(Some(asked.unwrap_or_else(|| FirstFiles::of_role(role))))
}

pub(crate) async fn create_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    to_the_end(do_create_agent(State(state), actor, Path(cid), Json(body))).await
}

async fn do_create_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    require_agent_manager(&state, &actor, cid).await?;
    let company = fetch_company(&state.store, cid).await?;
    let agent = hire(&state, &actor, &company, body, None).await?;
    created(agent_value(&actor, &agent)?)
}

/// Make a new agent, which waits for its approval where the company wants
/// one. Whoever calls has checked the right to it.
pub(crate) async fn hire(
    state: &AppState,
    actor: &Actor,
    company: &paperclip_domain::Company,
    body: Value,
    built_in: Option<&NewBuiltIn>,
) -> Result<paperclip_domain::Agent, ApiError> {
    let cid = company.id;
    object(&body)?;
    let body = unmask_settings(body, None)?;
    let name = required_str(&body, "name")?;
    let role: Option<AgentRole> = opt_enum(&body, "role")?;
    let adapter_type = match opt_str(&body, "adapterType")? {
        Some(text) => AdapterType::new(text)
            .map_err(|e| ApiError::validation(format!("field adapterType: {e}")))?,
        None => AdapterType::new("process").expect("static adapter type"),
    };
    require_offered(state, adapter_type.as_str()).await?;
    let adapter_config = match body.get("adapterConfig") {
        None | Some(Value::Null) => json!({}),
        Some(value) => value.clone(),
    };
    reject_credential_adapter_config(&adapter_config)?;
    let adapter_config = match body.get("desiredSkills") {
        None | Some(Value::Null) => adapter_config,
        Some(said) => {
            let asked = agent_skills::asked(said)?;
            let asked = (agent_skills::Mode::Add, asked.as_slice());
            let store = &state.store;
            let chosen = agent_skills::chosen(store, actor, cid, &adapter_config, asked, true);
            chosen.await?.0
        }
    };
    let role = role.unwrap_or(AgentRole::General);
    // Only a person sets up a company.
    let is_first = opt_bool(&body, "onboardingFirstAgent")? == Some(true)
        && matches!(actor, Actor::Board { .. });
    let adapter_config = match agent_skills::has_skills(adapter_type.as_str()) {
        true => {
            let more = built_in_skills::of_role(&role, is_first);
            agent_skills::with_more(&adapter_config, &more)
        }
        false => adapter_config,
    };
    // Nobody knows its folder yet, so that each one named is the host's.
    let id = Uuid::new_v4();
    let owner = Owner::new(&state.config.paperclip_home, cid, id);
    let adapter_config = synced(&owner, &json!({}), &adapter_config)?;
    require_host_right(actor, &owner, &adapter_config)?;
    let runtime_config = body.get("runtimeConfig").filter(|said| !said.is_null());
    let mut account = None;
    if let Some(said) = runtime_config {
        if !said.is_object() {
            return Err(ApiError::validation("runtimeConfig must be an object"));
        }
        let (with, said) = (
            (adapter_type.as_str(), &adapter_config),
            &said[agent_accounts::SETTING],
        );
        account = agent_accounts::of_new_agent(state, actor, cid, with, said).await?;
    }
    let runtime_config = runtime_config.cloned();
    let first_files = first_files(actor, &body, company, &role, &adapter_type)?;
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
    check_settings_secrets(state, actor, cid, &Value::Null, &adapter_config).await?;
    let title = present_str(&body, "title")?;
    let reports_to = present_uuid(&body, "reportsTo")?;
    let capabilities = present_str(&body, "capabilities")?;
    let budget = agent_budget(&body)?;
    let appearance = present_appearance(&body)?;
    if appearance
        .as_ref()
        .is_some_and(|appearance| appearance.custom_avatar_asset_id.is_some())
    {
        return Err(ApiError::validation(
            "Create the agent before uploading its avatar",
        ));
    }
    let created_by = board_user_id(actor);
    let person = agent_accounts::person_of(actor);
    let pending = company.require_board_approval_for_new_agents;
    // Phase 29 X1 + Phase 30 H2 (contract section 12
    // E29-10/E29-11, E30-7/E30-8): one composed store
    // transaction — agent row + plain sync + user sync
    // (plain before user, regardless of `pending`), then the
    // pending-hire approval iff `pending`, then the optional
    // org-chart fields iff any is present. Any failure inside
    // rolls the whole transaction back (no agent row, no
    // bindings, no approval), so the post-commit org update,
    // the post-commit approval insert, and the H1 hire
    // compensation invocation on this branch are removed;
    // the helper stays live for the portability sibling the
    // contract excludes. A negative budget now answers 409
    // pre-tx with zero residue (E30-7 intended surface
    // change). The store error surfaces unchanged through
    // `?`, exactly as the create/sync/approval errors did
    // before.
    let has_more = title.is_some()
        || reports_to.is_some()
        || capabilities.is_some()
        || appearance.is_some()
        || runtime_config.is_some()
        || budget.is_some();
    let org_update = has_more.then(|| AgentUpdate {
        title,
        reports_to,
        capabilities,
        appearance,
        runtime_config,
        budget_monthly_cents: budget,
        ..Default::default()
    });
    let hire_approval_requested_by_user = if pending {
        Some(created_by.as_str())
    } else {
        None
    };
    // Its files come first, so that its settings are right from the start.
    let first_files = first_files.filter(|_| !instructions::is_named(&adapter_config));
    let adapter_config = match first_files.clone() {
        Some(first) => {
            let owner = owner.clone();
            blocking(move || first.write(&owner, &adapter_config)).await?
        }
        None => adapter_config,
    };
    let made = state
        .store
        .create_agent_as(
            id,
            cid,
            &name,
            role,
            &adapter_type,
            &adapter_config,
            Some(&created_by),
            pending,
            hire_approval_requested_by_user,
            org_update,
            &plain_refs,
            &resolved_refs,
            built_in,
            account.map(|connection| (connection, person.as_str())),
        )
        .await;
    let agent = match made {
        Ok(agent) => agent,
        Err(err) => {
            // Only when it is certain that nobody has them.
            let nobody = state.store.get_agent(id).await;
            let nobody = matches!(nobody, Err(paperclip_db::StoreError::NotFound(_)));
            if let Some(first) = first_files.filter(|_| nobody)
                && let Err(err) = blocking(move || first.take_back(&owner)).await
            {
                tracing::warn!(agent_id = %id, %err, "files of an agent that was not made are left");
            }
            return Err(err.into());
        }
    };
    if let Some(cents) = budget.filter(|cents| *cents > 0) {
        let by = actor.is_board().then_some(created_by.as_str());
        // It is there already, and what it may spend holds also without this.
        if let Err(err) = limit_month(state, cid, (Scope::Agent, agent.id), cents, by).await {
            tracing::error!(agent_id = %agent.id, %err, "the budget of a new agent was not set");
        }
    }
    // It gets one with its first run otherwise.
    let key = match global_provider(&state.config) {
        Ok(provider) => identity_of(&state.store, &provider, &agent).await.map(drop),
        Err(err) => Err(err.to_string()),
    };
    if let Err(err) = key {
        tracing::warn!(agent_id = %agent.id, %err, "a new agent has no key yet");
    }
    let entity = ("agent", agent.id);
    note_change(state, actor, cid, "agent.created", entity, &json!({})).await;
    Ok(agent)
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

/// The public half of the key of an agent, or null when it has none yet.
pub(crate) async fn agent_identity(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    actor.require_company(agent.company_id)?;
    let saved = state.store.agent_identity(id).await?;
    ok(saved.map_or(Value::Null, |saved| {
        json!({
            "algorithm": saved.identity.algorithm,
            "keyId": saved.identity.key_id,
            "publicKeyPem": saved.identity.public_key_pem,
            "createdAt": saved.identity.created_at,
        })
    }))
}

async fn agent_me(State(state): State<AppState>, actor: Actor) -> JsonResult {
    let (agent_id, _) = require_agent_actor(&actor)?;
    let agent = fetch_agent(&state.store, agent_id).await?;
    // Its own settings, in the form people see.
    let mut value = to_json(&agent)?;
    for key in ["adapterConfig", "runtimeConfig"] {
        value[key] = masked(&value[key]);
    }
    ok(value)
}

/// Tasks in an agent's short inbox.
const INBOX_LITE_LIMIT: i64 = 50;

async fn agent_inbox_lite(State(state): State<AppState>, actor: Actor) -> JsonResult {
    let (agent_id, company_id) = require_agent_actor(&actor)?;
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let issues = state
        .store
        .list_readable_issues(
            company_id,
            &scope,
            None,
            Some(agent_id),
            (Some(INBOX_LITE_LIMIT), false),
        )
        .await?;
    let mut first = Vec::new();
    for issue in &issues {
        first.push(to_json(issue)?);
    }
    redact_issue_references(&state.store, &actor, company_id, &mut first).await?;
    ok(Value::Array(first))
}

/// See that these settings go with the account that the agent will name.
pub(crate) async fn check_account(
    state: &AppState,
    actor: &Actor,
    agent: &paperclip_domain::Agent,
    body: &Value,
) -> Result<(), ApiError> {
    let next = |field: &str| body.get(field).filter(|next| !next.is_null());
    let (config, runtime) = (next("adapterConfig"), next("runtimeConfig"));
    if config.is_none() && runtime.is_none() {
        return Ok(());
    }
    let before = &agent.runtime_config[agent_accounts::SETTING];
    let said = runtime.map_or(before, |next| &next[agent_accounts::SETTING]);
    agent_accounts::check_named(
        state,
        actor,
        (agent.company_id, agent.id),
        agent.adapter_type.as_str(),
        config.unwrap_or(&agent.adapter_config),
        (before, said),
    )
    .await
}

/// See that whoever names new secrets in these settings may read them.
pub(crate) async fn check_named_secrets(
    state: &AppState,
    actor: &Actor,
    agent: &paperclip_domain::Agent,
    body: &Value,
) -> Result<(), ApiError> {
    let (now, next) = (&agent.adapter_config, &body["adapterConfig"]);
    check_settings_secrets(state, actor, agent.company_id, now, next).await
}

/// The same for settings that go from `now` to `next`.
pub(crate) async fn check_settings_secrets(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    now: &Value,
    next: &Value,
) -> Result<(), ApiError> {
    let named = |settings: &Value| -> Vec<Uuid> {
        let used = collect_secret_refs(settings).into_iter();
        used.map(|used| used.secret_id).collect()
    };
    let (known, mut new) = (named(now), named(next));
    new.retain(|id| !known.contains(id));
    check_readable(state, actor, company, new).await
}

/// Save settings that an agent is given, with the secrets they refer to.
/// Whoever calls has checked the right to it, and put back what was masked.
pub(crate) async fn save_settings(
    state: &AppState,
    agent: &paperclip_domain::Agent,
    body: &Value,
    change: SettingsChange,
) -> Result<paperclip_domain::Agent, ApiError> {
    save_settings_with(state, agent, body, ByServer::default(), change).await
}

/// The same with what no request can say.
pub(crate) async fn save_settings_with(
    state: &AppState,
    agent: &paperclip_domain::Agent,
    body: &Value,
    by_server: ByServer,
    change: SettingsChange,
) -> Result<paperclip_domain::Agent, ApiError> {
    let id = agent.id;
    let by = change.by.user_id.clone();
    let by = by.or_else(|| change.by.is_operator.then(|| "local-board".to_owned()));
    let status: Option<AgentStatus> = opt_enum(body, "status")?;
    // E: pending_approval is entered only via the hire gate, never PATCH.
    if status == Some(AgentStatus::PendingApproval) {
        return Err(ApiError::validation(
            "status pending_approval cannot be set via PATCH; use the hire approval flow",
        ));
    }
    if agent.status == AgentStatus::PendingApproval
        && status.is_some_and(|status| status != AgentStatus::Terminated)
    {
        return Err(waits_for_approval());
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
    let budget = agent_budget(body)?;
    let appearance = present_appearance(body)?;
    let picture = appearance
        .as_ref()
        .and_then(|new| new.custom_avatar_asset_id);
    if let Some(picture) = picture {
        let picture = state.store.asset(picture).await?;
        let is_its = |picture: Asset| {
            picture.company_id == agent.company_id && picture.is_avatar_of(agent.id)
        };
        if !picture.is_some_and(is_its) {
            return Err(ApiError::validation(
                "Use the avatar upload endpoint to set this agent's image",
            ));
        }
    }
    let upd = AgentUpdate {
        name: opt_str(body, "name")?,
        title: present_str(body, "title")?,
        role: opt_enum(body, "role")?,
        status,
        reports_to: present_uuid(body, "reportsTo")?,
        capabilities: present_str(body, "capabilities")?,
        appearance,
        adapter_config: body.get("adapterConfig").cloned(),
        runtime_config: body.get("runtimeConfig").cloned(),
        budget_monthly_cents: budget,
        by_server,
        change,
    };
    // Phase 30 U1 (contract section 12 E30-6): present
    // `adapterConfig` => one composed transaction (row
    // update + both replace-all syncs, plain before user);
    // any failure inside rolls back to the old config AND
    // old bindings, so no snapshot/restore remains.
    // Absent => plain `update_agent` only (also avoids the
    // sync locks on name/title-only self-patches). Both
    // resolve sets are `Some` exactly when `adapterConfig`
    // is present (above).
    let updated = match (plain_refs, resolved_refs) {
        (Some(plain_refs), Some(user_refs)) => {
            state
                .store
                .update_agent_with_bindings(agent.company_id, id, upd, &plain_refs, &user_refs)
                .await?
        }
        (None, None) => state.store.update_agent(id, upd).await?,
        _ => unreachable!("adapterConfig presence resolves both binding sets"),
    };
    // Also when it is the same: the limit may be missing.
    if let Some(cents) = budget {
        let of = (Scope::Agent, id);
        limit_month(state, agent.company_id, of, cents, by.as_deref()).await?;
        // It can be paused for it now, or go on.
        return Ok(state.store.get_agent(id).await?);
    }
    Ok(updated)
}

/// What an agent may spend in a month, when that is said.
fn agent_budget(body: &Value) -> Result<Option<i64>, ApiError> {
    let budget = opt_i64(body, "budgetMonthlyCents")?;
    // One below zero is refused as a conflict later on.
    budget.filter(|cents| *cents > 0).map(amount).transpose()?;
    Ok(budget)
}

/// Nothing but an approval lets an agent out of waiting for one.
fn waits_for_approval() -> ApiError {
    ApiError::conflict("The agent waits for its approval; approve or terminate it")
}

pub(crate) async fn patch_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let mut agent = fetch_agent(&state.store, id).await?;
    actor.require_company(agent.company_id)?;
    object(&body)?;
    match &actor {
        // Whoever sets its command and environment has all its runs have.
        Actor::Board { .. } => {
            assert_company_permission(&state, &actor, agent.company_id, "agents:configure").await?;
        }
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
    let mut body = body;
    let mut change = SettingsChange {
        by: issue_creator(&actor),
        ..SettingsChange::default()
    };
    // The version the form was opened on.
    if let Some(expected) = body
        .as_object_mut()
        .and_then(|fields| fields.remove("expectedConfigurationRevision"))
    {
        let now = state.store.agent_settings(id).await?;
        if expected != fingerprint(&state, &now)? {
            return Err(ApiError::conflict(
                "Agent configuration changed while you were editing. Reload the saved \
                 configuration and apply your changes again.",
            ));
        }
        change.from = Some(now.settings);
        // Not older than those, as what is not sent is taken from it.
        agent = fetch_agent(&state.store, id).await?;
    }
    let has_settings = ["adapterConfig", "runtimeConfig"]
        .iter()
        .any(|field| body.get(field).is_some());
    if has_settings && change.from.is_none() {
        // What was masked is put back from the agent as it was read.
        change.from = Some(settings_as_read(&state, &agent).await?);
    }
    let mut body = unmask_settings(body, Some(&agent))?;
    let replaces = body
        .as_object_mut()
        .and_then(|fields| fields.remove("replaceAdapterConfig"));
    if let Some(sent) = body.get("adapterConfig").and_then(Value::as_object) {
        // What is not sent stays, unless they are said to be all there is.
        let mut next = agent
            .adapter_config
            .as_object()
            .cloned()
            .unwrap_or_default();
        if replaces == Some(Value::Bool(true)) {
            next.clear();
        }
        next.extend(sent.clone());
        let owner = owner_of(&state, &agent);
        let next = synced(&owner, &agent.adapter_config, &Value::Object(next))?;
        for config in [&agent.adapter_config, &next] {
            require_host_right(&actor, &owner, config)?;
        }
        body["adapterConfig"] = next;
    }
    check_account(&state, &actor, &agent, &body).await?;
    check_named_secrets(&state, &actor, &agent, &body).await?;
    let updated = save_settings(&state, &agent, &body, change).await?;
    let details = changed_keys(&body);
    let entity = ("agent", id);
    note_change(
        &state,
        &actor,
        agent.company_id,
        "agent.updated",
        entity,
        &details,
    )
    .await;
    ok(agent_value(&actor, &updated)?)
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
    let monthly_cents = monthly(&body)?;
    state
        .store
        .update_agent(
            id,
            AgentUpdate {
                budget_monthly_cents: Some(monthly_cents),
                change: SettingsChange {
                    by: issue_creator(&actor),
                    ..SettingsChange::default()
                },
                ..Default::default()
            },
        )
        .await?;
    let (company, by) = (agent.company_id, board_user_id(&actor));
    limit_month(
        &state,
        company,
        (Scope::Agent, id),
        monthly_cents,
        Some(&by),
    )
    .await?;
    // It can be paused for it now, or go on.
    let updated = state.store.get_agent(id).await?;
    let details = json!({ "changedKeys": ["budgetMonthlyCents"] });
    let entity = ("agent", id);
    note_change(
        &state,
        &actor,
        agent.company_id,
        "agent.updated",
        entity,
        &details,
    )
    .await;
    ok(agent_value(&actor, &updated)?)
}

async fn delete_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_agent_manager(&state, &actor, agent.company_id).await?;
    let terminated = state.store.terminate_agent(id).await?;
    let entity = ("agent", id);
    note_change(
        &state,
        &actor,
        agent.company_id,
        "agent.terminated",
        entity,
        &json!({}),
    )
    .await;
    ok(agent_value(&actor, &terminated)?)
}

async fn transition_agent(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
    allowed_from: &[AgentStatus],
    target: AgentStatus,
    action: &str,
) -> JsonResult {
    let id = path_uuid(raw_id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_agent_manager(state, actor, agent.company_id).await?;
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
    let details = json!({ "_previous": { "status": agent.status } });
    let entity = ("agent", id);
    note_change(state, actor, agent.company_id, action, entity, &details).await;
    ok(agent_value(actor, &updated)?)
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
    require_agent_manager(&state, &actor, agent.company_id).await?;
    if agent.status == AgentStatus::Terminated {
        return Err(ApiError::conflict("agent is terminated"));
    }
    if agent.status == AgentStatus::PendingApproval {
        return Err(waits_for_approval());
    }
    let paused = transition_agent(
        &state,
        &actor,
        &id,
        &[],
        AgentStatus::Paused,
        "agent.paused",
    )
    .await?;
    state.store.hold_by_hand(uuid).await?;
    Ok(paused)
}

/// Have a step of an agent's setup tried again. Agents are set up at once here,
/// so that there is never one at which it stopped.
pub(crate) async fn retry_lifecycle(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let agent = fetch_agent(&state.store, path_uuid(&id)?).await?;
    require_agent_manager(&state, &actor, agent.company_id).await?;
    let stands = match agent.status {
        AgentStatus::PendingApproval => "pending_approval",
        AgentStatus::Terminated => "terminated",
        AgentStatus::Paused => "paused",
        _ => "ready",
    };
    let why = format!("Cannot retry an agent in state {stands}");
    Err(ApiError::conflict(why))
}

pub(crate) async fn agent_resume(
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
        "agent.resumed",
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
        "agent.error_cleared",
    )
    .await
}

async fn agent_approve(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let approved = transition_agent(
        &state,
        &actor,
        &id,
        &[AgentStatus::PendingApproval],
        AgentStatus::Idle,
        "agent.approved",
    )
    .await?;
    deliver_to_new(&state, path_uuid(&id)?).await;
    Ok(approved)
}

async fn agent_terminate(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_agent_manager(&state, &actor, agent.company_id).await?;
    let terminated = state.store.terminate_agent(id).await?;
    let entity = ("agent", id);
    note_change(
        &state,
        &actor,
        agent.company_id,
        "agent.terminated",
        entity,
        &json!({}),
    )
    .await;
    ok(agent_value(&actor, &terminated)?)
}

pub(crate) async fn agent_wakeup(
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
    let comment_id = opt_uuid(body, "commentId")?;
    let payload = if let Some(comment_id) = comment_id {
        actor.require_board()?;
        let issue_id =
            issue_id.ok_or_else(|| ApiError::validation("commentId requires issueId"))?;
        let payload = json!({
            "issueId": issue_id, "commentId": comment_id,
            "wakeReason": "issue_commented", "source": "issue.comment",
        });
        if !state
            .store
            .verify_human_comment_wake(agent.company_id, issue_id, &payload, &actor_id)
            .await?
        {
            return Err(ApiError::not_found("Comment not found"));
        }
        // W2-12: the verified board comment wake additionally needs
        // issue read visibility before it may enter the queue.
        crate::routes_queued_comments::load_queued_comment_issue(
            &state,
            &actor,
            &issue_id.to_string(),
        )
        .await?;
        payload
    } else {
        // Before the store looks: whose task it is would answer a
        // hidden one differently from a missing one.
        if let Some(issue_id) = issue_id {
            let issue = state.store.get_issue(issue_id).await?;
            if issue.company_id != agent.company_id
                || !issue_readable(&state.store, &actor, &issue).await?
            {
                return Err(ApiError::resource_not_found());
            }
        }
        let mut payload = json!({ "issueId": issue_id.map(|u| u.to_string()) });
        // Run-identity step 3 (D29): server-stamped manual-wake
        // marker for authenticated board wakes (TS agents.ts);
        // the store strips it for agent actors.
        if matches!(&actor, Actor::Board { .. }) {
            payload["manualUserWake"] = json!(true);
            // To see whether an account that was used up works again.
            payload[paperclip_db::run_retries::BY_HAND] = json!(true);
        }
        payload
    };
    // The run would speak for the caller, and being an administrator does
    // not count there (D82): refused now rather than stopped later.
    if let Some(issue_id) = issue_id
        && actor_type == "board"
        && !state
            .store
            .agent_may_work_for(agent.company_id, id, &actor_id, issue_id)
            .await?
    {
        return Err(ApiError::forbidden(
            "This task is private. For the agent to work on it for you, you must be a member of this company, and both of you must have access to the task.",
        ));
    }
    // A key is unique in the company and replays the run it made. The
    // server builds its own from IDs a caller may know, so a caller's
    // keys are kept apart, each caller's from the others'.
    let idempotency_key =
        idempotency_key.map(|key| format!("caller:{actor_type}:{actor_id}:{id}:{key}"));
    let accepted_at = paperclip_domain::now();
    let wake = state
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
        .await;
    // As it was set to, or to wait a little. Neither is an error (TS
    // `buildSkippedWakeupResponse`).
    let skipped = match &wake {
        Err(paperclip_db::StoreError::NotStartedByOthers) => {
            Some(("wakeup_skipped", "Wakeup was skipped.".to_owned()))
        }
        Err(err @ paperclip_db::StoreError::HasRun { .. }) => {
            Some(("issue_execution_deferred", err.to_string()))
        }
        Err(err @ paperclip_db::StoreError::HeldBack { .. }) => {
            Some((paperclip_db::idle_runs::HELD_BACK, err.to_string()))
        }
        _ => None,
    };
    if let Some((reason, message)) = skipped {
        let until = match &wake {
            Err(paperclip_db::StoreError::HeldBack { until }) => Some(fmt_time(*until)),
            _ => None,
        };
        // Not every run is for them to know.
        let run = match &wake {
            Err(paperclip_db::StoreError::HasRun { run }) => {
                let run = require_readable_run(&state.store, &actor, *run).await;
                run.ok().map(|run| run.id)
            }
            _ => None,
        };
        let told = json!({
            "status": "skipped",
            "reason": reason,
            "message": message,
            "nextAllowedAt": until,
            "issueId": issue_id,
            "executionRunId": run,
            "executionAgentId": null,
            "executionAgentName": null,
        });
        return Ok((StatusCode::ACCEPTED, Json(told)));
    }
    let run = ApiError::with_tree_access(&state, &actor, agent.company_id, wake).await?;
    // A run from before has other things to do first, or did it already.
    let is_new = fmt_time(run.created_at) >= fmt_time(accepted_at);
    if let Some(issue) = issue_id.filter(|_| is_new && actor_type == "board") {
        let turn = FastTurn {
            company: agent.company_id,
            issue,
            comment: comment_id,
            agent: id,
            run: run.id,
            person: actor_id,
            accepted_at,
        };
        acknowledge(&state, &actor, turn);
    }
    // A replayed run may be for a task the caller has lost since.
    let run = require_readable_run(&state.store, &actor, run.id).await?;
    Ok((StatusCode::ACCEPTED, Json(to_json(&run)?)))
}

fn require_agent_key_access(actor: &Actor) -> Result<(), ApiError> {
    actor.require_board()?;
    crate::auth::forbid_restricted_agent_key_manager(actor)
}

async fn list_agent_keys(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    require_agent_key_access(&actor)?;
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    actor.require_company(agent.company_id)?;
    require_agent_manager(&state, &actor, agent.company_id).await?;
    let keys = state.store.list_agent_keys(id).await?;
    ok(Value::Array(keys))
}

async fn create_agent_key(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    require_agent_key_access(&actor)?;
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    actor.require_company(agent.company_id)?;
    require_agent_manager(&state, &actor, agent.company_id).await?;
    object(&body)?;
    let name = required_str(&body, "name")?;
    let responsible = board_user_id(&actor);
    crate::auth::require_agent_key_delegation(
        &state.store,
        agent.company_id,
        &responsible,
        &axum::http::Method::POST,
    )
    .await?;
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
    require_agent_key_access(&actor)?;
    let id = path_uuid(&id)?;
    let key_id = path_uuid(&key_id)?;
    let agent = fetch_agent(&state.store, id).await?;
    actor.require_company(agent.company_id)?;
    require_agent_manager(&state, &actor, agent.company_id).await?;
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

/// The names of the fields a request sets, for the feed.
pub(crate) fn changed_keys(body: &Value) -> Value {
    const LONGEST: usize = 64;
    let mut keys: Vec<&str> = body
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.keys().map(String::as_str))
        .filter(|key| key.len() <= LONGEST)
        .take(LONGEST)
        .collect();
    keys.sort_unstable();
    json!({ "changedKeys": keys })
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
    let details = json!({ "parentId": goal.parent_id });
    let entity = ("goal", goal.id);
    note_change(&state, &actor, cid, "goal.created", entity, &details).await;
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
    let details = changed_keys(&body);
    let entity = ("goal", id);
    note_change(
        &state,
        &actor,
        goal.company_id,
        "goal.updated",
        entity,
        &details,
    )
    .await;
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
    let entity = ("goal", id);
    note_change(
        &state,
        &actor,
        goal.company_id,
        "goal.deleted",
        entity,
        &json!({}),
    )
    .await;
    ok(to_json(&cancelled)?)
}

// -- projects --------------------------------------------------------------

pub(crate) async fn list_projects(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    if query.get("view").is_some_and(|view| view == "summary") {
        let page = page_of(&query)?;
        let (projects, next) = state.store.project_summaries(cid, &scope, page).await?;
        return ok(json!({ "projects": projects, "nextCursor": next }));
    }
    let projects = state.store.list_readable_projects(cid, &scope).await?;
    ok(to_json(&projects)?)
}

fn page_of(query: &HashMap<String, String>) -> Result<ProjectPage, ApiError> {
    let limit = match query.get("limit") {
        Some(limit) => limit.parse().unwrap_or(0),
        None => MOST_SUMMARIES,
    };
    if !(1..=MOST_SUMMARIES).contains(&limit) {
        return Err(ApiError::validation(format!(
            "limit must be 1 to {MOST_SUMMARIES}"
        )));
    }
    let after = query.get("cursor").map(|after| after.parse::<Uuid>());
    let after = after.transpose();
    Ok(ProjectPage {
        after: after.map_err(|_| ApiError::validation("cursor must be the id of a project"))?,
        limit,
        with_archived: query
            .get("includeArchived")
            .is_some_and(|with| with == "true"),
    })
}

/// `visibility` in a project body: whether to make it private.
fn body_private(body: &Value) -> Result<Option<bool>, ApiError> {
    match body.get("visibility") {
        None => Ok(None),
        Some(value) if value == "private" => Ok(Some(true)),
        Some(value) if value == "open" => Ok(Some(false)),
        Some(_) => Err(ApiError::validation("visibility must be open or private")),
    }
}

/// `executionWorkspacePolicy` in a project body, as it is to be saved. Only
/// people set it, with the trust it gives and the commands it names.
async fn sent_policy(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    body: &Value,
    saved: &Value,
) -> Result<Option<(Value, Option<bool>)>, ApiError> {
    let Some(sent) = body.get("executionWorkspacePolicy") else {
        return Ok(None);
    };
    if matches!(actor, Actor::Agent { .. }) {
        return Err(ApiError::forbidden(
            "executionWorkspacePolicy can only be set by board users",
        ));
    }
    match sent {
        Value::Null => {}
        Value::Object(_) => {
            crate::services::trust_preset::validate_trust_policy(sent).map_err(|reason| {
                ApiError::validation(format!("invalid executionWorkspacePolicy: {reason}"))
            })?;
        }
        _ => {
            return Err(ApiError::validation(
                "field executionWorkspacePolicy must be an object or null",
            ));
        }
    }
    let new = new_project_policy(state, actor, company_id, sent, saved);
    Ok(Some(new.await?))
}

pub(crate) async fn create_project(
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
    let task = may_make_projects(&state, &actor).await?;
    let policy = sent_policy(&state, &actor, cid, &body, &Value::Null).await?;
    let repositories = FirstRepositories::sent(&state, &actor, cid, &body).await?;
    let mut details = json!({ "goalId": body["goalId"], "sourceIssueId": task });
    if let Some(repositories) = &repositories {
        details["repositories"] = repositories.told();
    }
    let has_repositories = repositories.is_some();
    let new = NewProject {
        goal: opt_uuid(&body, "goalId")?,
        name,
        description: opt_str(&body, "description")?,
        status: opt_enum(&body, "status")?,
        lead: opt_uuid(&body, "leadAgentId")?,
        repositories: repositories.map(FirstRepositories::taken),
        policy,
        task,
        once: once_for(&actor, task, &body)?,
    };
    let by = IssueCreator {
        private: body_private(&body)? == Some(true),
        ..crate::services::authorization::issue_creator(&actor)
    };
    let made = state.store.make_project(cid, &new, &by).await;
    let (project, workspaces, is_new) = match made.map_err(workspace_refused)? {
        ProjectMade::New(project, workspaces) => (project, workspaces, true),
        ProjectMade::Before(project, workspaces) => {
            // Somebody can have made it private meanwhile.
            let project = require_readable_project(&state.store, &actor, project).await?;
            (project, workspaces, false)
        }
        ProjectMade::TaskMakesNothing => return Err(only_talks()),
        ProjectMade::KeyIsUsed => {
            return Err(ApiError::conflict(
                "Project idempotency key was used with different inputs",
            ));
        }
    };
    let mut value = to_json(&project)?;
    if has_repositories {
        let shown = workspaces.into_iter().map(shown_workspace);
        value["workspaces"] = shown.collect();
    }
    if new.policy.is_some() {
        let policy = state.store.get_project_execution_policy(project.id).await?;
        value["executionWorkspacePolicy"] = workspace_policy::shown(policy.as_ref());
    }
    if !is_new {
        return ok(value);
    }
    let entity = ("project", project.id);
    note_change(&state, &actor, cid, "project.created", entity, &details).await;
    created(value)
}

/// The key of a new project, which counts for who asks and the task they do that
/// from, and the hash of all else that is said.
fn once_for(
    actor: &Actor,
    task: Option<Uuid>,
    body: &Value,
) -> Result<Option<(String, String)>, ApiError> {
    let key = opt_str(body, "idempotencyKey")?;
    let Some(key) = new_tasks::creation_key(key.as_deref())? else {
        return Ok(None);
    };
    let who = match actor {
        Actor::Agent { agent_id, .. } => agent_id.to_string(),
        _ => board_user_id(actor),
    };
    let of = task.map_or_else(|| "board".to_owned(), |task| task.to_string());
    let mut asked = body.clone();
    if let Some(asked) = asked.as_object_mut() {
        asked.remove("idempotencyKey");
    }
    let asked = sha256_hex(&asked.to_string());
    Ok(Some((format!("{who}:{of}:{key}"), asked)))
}

async fn get_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let project = state.store.get_project(id).await?;
    let project = require_readable_project(&state.store, &actor, project).await?;
    let policy = state.store.get_project_execution_policy(id).await?;
    let mut value = to_json(&project)?;
    value["executionWorkspacePolicy"] = workspace_policy::shown(policy.as_ref());
    ok(value)
}

async fn patch_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let project = state.store.get_project(id).await?;
    let project = require_readable_project(&state.store, &actor, project).await?;
    object(&body)?;
    let private = body_private(&body)?;
    if private.is_some() {
        crate::routes_privacy::require_project_privacy_manager(&state, &actor, &project).await?;
    }
    let saved_policy = state.store.get_project_execution_policy(id).await?;
    let saved_policy = saved_policy.unwrap_or_default();
    let policy_value =
        sent_policy(&state, &actor, project.company_id, &body, &saved_policy).await?;
    let name = opt_str(&body, "name")?;
    let description = present_str(&body, "description")?;
    let status: Option<ProjectStatus> = opt_enum(&body, "status")?;
    let goal_id = present_uuid(&body, "goalId")?;
    let lead_agent_id = present_uuid(&body, "leadAgentId")?;
    // First, since this is what can be refused.
    if let Some(private) = private {
        crate::routes_privacy::change_project_privacy(&state, &actor, &project, private).await?;
    }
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
    if let Some((policy, agreed)) = &policy_value {
        state
            .store
            .replace_project_policy(project.company_id, id, &saved_policy, policy, *agreed)
            .await?;
    }
    let details = changed_keys(&body);
    let entity = ("project", id);
    let company_id = project.company_id;
    note_change(
        &state,
        &actor,
        company_id,
        "project.updated",
        entity,
        &details,
    )
    .await;
    let mut value = to_json(&updated)?;
    if policy_value.is_some()
        && let Some(map) = value.as_object_mut()
    {
        let read_back = state
            .store
            .get_project_execution_policy(id)
            .await?
            .unwrap_or(Value::Null);
        map.insert(
            "executionWorkspacePolicy".to_owned(),
            workspace_policy::shown(Some(&read_back)),
        );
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
    let project = require_readable_project(&state.store, &actor, project).await?;
    let archived = state.store.delete_project(id).await?;
    let entity = ("project", id);
    let company_id = project.company_id;
    note_change(
        &state,
        &actor,
        company_id,
        "project.deleted",
        entity,
        &json!({}),
    )
    .await;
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
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let approvals = state
        .store
        .list_approvals(cid, &scope, status_filter)
        .await?;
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
    let mut payload = match body.get("payload") {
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
            Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::validation("payload.agentId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    // Both decide who may read the approval, so its author must be able
    // to read them, and they are stored in the form the rule compares.
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    for key in ["issueId", "sourceIssueId"] {
        let Some(raw) = payload.get(key).filter(|v| !v.is_null()) else {
            continue;
        };
        let issue_ref = raw
            .as_str()
            .and_then(|text| Uuid::parse_str(text.trim()).ok())
            .ok_or_else(|| ApiError::validation(format!("payload.{key} must be a UUID")))?;
        let readable = state
            .store
            .readable_issue_ids(cid, &scope, &BTreeSet::from([issue_ref]))
            .await?;
        if readable.is_empty() {
            return Err(ApiError::validation(format!("payload.{key} not found")));
        }
        payload[key] = json!(issue_ref);
    }
    let body_requested_by = opt_uuid(&body, "requestedByAgentId")?;
    let (requested_by_agent, requested_by_user) = match &actor {
        Actor::Agent { agent_id, .. } => (Some(*agent_id), None),
        Actor::Board { .. } => (body_requested_by, Some(board_user_id(&actor))),
        Actor::None => {
            return Err(ApiError::unauthorized("authentication required"));
        }
    };
    let requester_not_found = || ApiError::validation("requestedByAgentId not found");
    if let Some(agent_id) = requested_by_agent {
        match state.store.get_agent(agent_id).await {
            Ok(agent) if agent.company_id == cid => {}
            Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => return Err(requester_not_found()),
            Err(err) => return Err(ApiError::from(err)),
        }
    }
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
    let details = json!({ "type": approval.approval_type });
    let entity = ("approval", approval.id);
    note_change(&state, &actor, cid, "approval.created", entity, &details).await;
    created(to_json(&approval)?)
}

async fn get_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    ok(to_json(
        &require_readable_approval(&state.store, &actor, id).await?,
    )?)
}

async fn decide(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
    decision: ApprovalStatus,
    board_only: bool,
    note: Option<&str>,
) -> JsonResult {
    let id = path_uuid(raw_id)?;
    require_readable_approval(&state.store, actor, id).await?;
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
    // A budget that was used up needs another amount, which nobody says here.
    let is_answer = matches!(
        decision,
        ApprovalStatus::Approved | ApprovalStatus::Rejected
    );
    let used_up = match is_answer {
        true => {
            let company = state.store.get_approval(id).await?.company_id;
            state.store.incident_asked_by(company, id).await?
        }
        false => None,
    };
    if used_up.is_some() && decision == ApprovalStatus::Approved {
        return Err(ApiError::conflict(
            "Raise the budget instead: it was used up, and nothing goes on without another amount",
        ));
    }
    let decided = match state
        .store
        .decide_approval(id, decision, &decided_by, note)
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
    let action = match decided.status {
        ApprovalStatus::Pending => "approval.resubmitted".to_owned(),
        status => format!("approval.{status}"),
    };
    let mut details = json!({ "type": decided.approval_type });
    let outcome = match decided.status {
        ApprovalStatus::Approved => Some("approved"),
        ApprovalStatus::Rejected => Some("rejected"),
        ApprovalStatus::RevisionRequested => Some("revision_requested"),
        ApprovalStatus::Cancelled => Some("withdrawn"),
        ApprovalStatus::Pending => None,
    };
    if let Some(outcome) = outcome {
        Handled::approval(decided.id, outcome, note)
            .note_in(&state.store, decided.company_id, actor, &mut details)
            .await;
    }
    let entity = ("approval", decided.id);
    note_change(state, actor, decided.company_id, &action, entity, &details).await;
    // Hire gate hook (upstream routes hire approvals into the agent
    // lifecycle): approve activates the pending agent, reject terminates
    // it. The decision itself is already durable; a hook failure is
    // logged loudly but does not un-decide the approval.
    apply_hire_hook(state, &decided).await;
    // Whoever says no to more keeps it paused.
    if let Some(incident) = used_up {
        let by = (decided_by.as_str(), note);
        let kept =
            state
                .store
                .answer_incident(decided.company_id, incident, Answer::KeepPaused, by);
        if let Err(err) = kept.await {
            tracing::error!(%err, %incident, "a budget that stays used up was not closed");
        }
    }
    // C: an approved budget override resumes the requesting agent.
    if decided.approval_type == ApprovalType::BudgetOverrideRequired
        && decided.status == ApprovalStatus::Approved
        && let Some(agent_id) = decided.requested_by_agent_id
        && let Err(err) = state
            .store
            .resume_budget_paused_agent(decided.company_id, agent_id)
            .await
    {
        tracing::error!(%err, %agent_id, "budget override approved but agent resume failed");
    }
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
    let approved = match approval.status {
        ApprovalStatus::Approved => true,
        ApprovalStatus::Rejected => false,
        _ => return,
    };
    if let Err(err) = state
        .store
        .apply_hire_approval(approval.company_id, agent_id, approved)
        .await
    {
        tracing::error!(%err, %agent_id, "hire approval decided but agent activation failed");
        return;
    }
    if approved {
        deliver_to_new(state, agent_id).await;
    }
}

/// Bring a built-in agent what comes with it, once it may work.
async fn deliver_to_new(state: &AppState, agent_id: Uuid) {
    if let Err(err) = Box::pin(built_in_setup::finish_hire(state, agent_id)).await {
        tracing::error!(?err, %agent_id, "what comes with a built-in agent was not delivered");
    }
}

pub(crate) async fn approve_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    decide(&state, &actor, &id, ApprovalStatus::Approved, true, None).await
}

async fn reject_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    decide(&state, &actor, &id, ApprovalStatus::Rejected, true, None).await
}

async fn request_revision_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    decide(
        &state,
        &actor,
        &id,
        ApprovalStatus::RevisionRequested,
        true,
        None,
    )
    .await
}

async fn cancel_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    withdraw_approval(&state, &actor, &id, None).await
}

/// Take back what was asked for, and say why.
pub(crate) async fn withdraw_approval(
    state: &AppState,
    actor: &Actor,
    id: &str,
    reason: Option<&str>,
) -> JsonResult {
    decide(state, actor, id, ApprovalStatus::Cancelled, true, reason).await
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
    let approval = require_readable_approval(&state.store, &actor, uuid).await?;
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
    decide(&state, &actor, &id, ApprovalStatus::Pending, false, None).await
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
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let ids = runs.iter().map(|run| run.id).collect();
    let readable = state.store.readable_run_ids(cid, &scope, &ids).await?;
    let rows = runs
        .iter()
        .map(|run| {
            if readable.contains(&run.id) {
                to_json(run)
            } else {
                locked_run_row(run)
            }
        })
        .collect::<Result<Vec<Value>, ApiError>>()?;
    ok(Value::Array(rows))
}

/// What the list says about a run whose task the caller may not read
/// (TS `redactHeartbeatRunListRow`): who ran, when, how it ended and
/// what it cost, but not which task or what was said.
fn locked_run_row(run: &HeartbeatRun) -> Result<Value, ApiError> {
    let (cost, usage) = spent(run.usage_json.as_ref(), run.result_json.as_ref());
    let duration = run.started_at.map(|started| {
        let ended = run.finished_at.unwrap_or_else(paperclip_domain::now);
        (ended - started).whole_milliseconds().max(0) as i64
    });
    let mut row = to_json(run)?;
    if let Some(row) = row.as_object_mut() {
        row.retain(|key, _| {
            matches!(
                key.as_str(),
                "id" | "companyId"
                    | "agentId"
                    | "invocationSource"
                    | "status"
                    | "startedAt"
                    | "finishedAt"
                    | "createdAt"
                    | "updatedAt"
            )
        });
        row.insert("durationMs".to_owned(), json!(duration));
        row.insert("costUsd".to_owned(), json!(cost));
        row.insert("usageJson".to_owned(), usage);
        row.insert("redacted".to_owned(), json!(true));
    }
    Ok(row)
}

async fn get_heartbeat_run(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
) -> JsonResult {
    let run_id = path_uuid(&run_id)?;
    let run = require_readable_run(&state.store, &actor, run_id).await?;
    let mut shown = to_json(&run)?;
    shown["logBytes"] = json!(state.store.run_log_bytes(run_id).await?);
    ok(shown)
}

async fn list_heartbeat_run_events(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
) -> JsonResult {
    let run_id = path_uuid(&run_id)?;
    require_readable_run(&state.store, &actor, run_id).await?;
    let events = state.store.list_run_events(run_id).await?;
    ok(Value::Array(events))
}

async fn cancel_heartbeat_run(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
) -> JsonResult {
    let run_id = path_uuid(&run_id)?;
    let run = require_readable_run(&state.store, &actor, run_id).await?;
    require_company_board(&actor, run.company_id)?;
    let cancelled = state.store.cancel_run(run_id).await?;
    crate::services::heartbeat::signal_cancel(&run_id);
    ok(to_json(&cancelled)?)
}

#[cfg(test)]
mod agent_key_policy_tests {
    use super::*;
    use crate::auth::BoardSource;

    #[test]
    fn restricted_board_keys_cannot_manage_agent_credentials() {
        let company_id = Uuid::new_v4();
        let mut actor = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::BoardKey,
            company_scope: Some(company_id),
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: true,
        };
        assert_eq!(
            require_agent_key_access(&actor).unwrap_err().status(),
            StatusCode::FORBIDDEN
        );
        if let Actor::Board { restricted_key, .. } = &mut actor {
            *restricted_key = false;
        }
        assert!(require_agent_key_access(&actor).is_ok());
    }
}
