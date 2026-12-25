//! AI connections (W5-20): list, defaults, usage/identity
//! probes, active runs over purpose='ai' tool connections +
//! connection grants (migration 0108 defaults).
//!
//! The guard subset, GET list, GET active-runs, POST create (API
//! keys only), PUT default, and the GET usage/identity checks.
//! Frozen-absent (recorded in the plan): connection-management
//! per-row capability filter depth, pools (W5-22), Copilot
//! subprocess probe, delivery notify, provider-limit release.
//!
//! Guard is the TS managementGuard + decide-leaf subset (plan
//! D53): company access -> responsible person -> active
//! membership (agents need their own AND the person's) -> for
//! agents: active, standard trust and their own unscoped
//! tools:manage_connections grant -> viewer configure deny.
//! manager = local board, or a non-viewer who is instance admin
//! or holds that permission by grant or owner/admin default.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use paperclip_db::ai_connections::{
    AiActor, AiCredentialMaterial, AiDefaultOutcome, AiSaveOutcome, AiSaveRefusal, SaveAiConnection,
};
use paperclip_db::{AiConnectionRow, NewSecretAccessEvent, SecretRow, Store};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::services::ai_account_probe as probe;
use crate::services::secrets::{
    SecretProvider, SecretResult, global_provider, record_secret_access_event,
};
use crate::services::trust_preset::agent_has_standard_trust;

pub(crate) type HandlerResult = Result<Response, ApiError>;

/// Local sqlx->ApiError mapping (routes_mcp4 precedent).
fn db_err(err: sqlx::Error) -> ApiError {
    ApiError::from(paperclip_db::StoreError::Database(err))
}

const PROVIDERS: [&str; 6] = [
    "anthropic",
    "openai",
    "openrouter",
    "xai",
    "github",
    "google",
];
const METHODS: [&str; 2] = ["subscription", "api_key"];
const MEMBERSHIP_MSG: &str =
    "Connection management requires an active, eligible company membership.";
/// Person id of the implicit local board (no user row).
pub(crate) const LOCAL_BOARD: &str = "local-board";
const MANAGER_PERMISSION: &str = "tools:manage_connections";
const AI_CREDENTIAL_PATH: &str = "ai.credential";
const CREDENTIAL_MISSING: &str = "ai_connection_credential_missing";
const BINDING_MISSING: &str = "binding_missing";
pub(crate) const SCOPED_KEY_MSG: &str =
    "Scoped board API key cannot access unrestricted company routes";
const PROFILE_PERMISSION: &str = "tools:manage_profiles";
const TOOLS_ADMIN_PERMISSION: &str = "tools:admin";
const AGENT_CONFIGURE_PERMISSION: &str = "agents:configure";

// aiProviderRoutingSchema limits (wire contract, not tunable).
const ROUTING_URL_MAX: usize = 2048;
const ROUTING_MODELS_MAX: usize = 200;
const ROUTING_MODEL_ID_MAX: usize = 256;
const ROUTING_MODEL_LABEL_MAX: usize = 160;

/// House path parse (routes_core precedent): bad uuid -> 404.
pub(crate) fn company_path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::resource_not_found())
}

/// Hyphenated UUIDs only, as zod accepts (`parse_str` alone also
/// takes simple, braced and URN forms).
pub(crate) fn canonical_uuid(raw: &str) -> Option<Uuid> {
    (raw.len() == uuid::fmt::Hyphenated::LENGTH)
        .then(|| Uuid::parse_str(raw).ok())
        .flatten()
}

/// Step-1 D1 no-person ids (blank / sentinels never name a person).
pub(crate) fn stampable(id: &str) -> bool {
    !(id.trim().is_empty() || id == "unknown" || id == LOCAL_BOARD)
}

/// Active membership role for a user principal (None = no active row).
pub(crate) async fn active_role(
    store: &Store,
    company_id: Uuid,
    user_id: &str,
) -> Result<Option<Option<String>>, ApiError> {
    let row: Option<Option<String>> = sqlx::query_scalar(
        "SELECT membership_role FROM company_memberships \
         WHERE company_id = ? AND principal_type = 'user' \
           AND principal_id = ? AND status = 'active'",
    )
    .bind(company_id.to_string())
    .bind(user_id)
    .fetch_optional(store.pool())
    .await
    .map_err(db_err)?;
    Ok(row)
}

async fn agent_is_member(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
) -> Result<bool, ApiError> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM company_memberships \
         WHERE company_id = ? AND principal_type = 'agent' \
           AND principal_id = ? AND status = 'active' LIMIT 1",
    )
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .fetch_optional(store.pool())
    .await
    .map_err(db_err)?;
    Ok(found.is_some())
}

/// Explicit grant of one permission: `None` = no row, `Some(_)` =
/// a row exists and is (or is not) unscoped. A scoped row never
/// grants here (house rule, `assert_company_permission`).
async fn explicit_permission(
    store: &Store,
    company_id: Uuid,
    principal_type: &str,
    principal_id: &str,
    permission: &str,
) -> Result<Option<bool>, ApiError> {
    let grants = store
        .list_principal_grants(company_id, principal_type, principal_id)
        .await?;
    let mut scopes = grants
        .iter()
        .filter(|g| g["permissionKey"].as_str() == Some(permission))
        .map(|g| &g["scope"])
        .peekable();
    if scopes.peek().is_none() {
        return Ok(None);
    }
    Ok(Some(scopes.any(|scope| {
        scope.is_null() || scope.as_object().is_some_and(Map::is_empty)
    })))
}

/// TS decidePrincipalGrant for `tools:manage_connections`: an
/// explicit row decides alone, and the role default applies only
/// when there is none.
async fn holds_manager_permission(
    store: &Store,
    company_id: Uuid,
    principal_type: &str,
    principal_id: &str,
    role_default: bool,
) -> Result<bool, ApiError> {
    Ok(explicit_permission(
        store,
        company_id,
        principal_type,
        principal_id,
        MANAGER_PERMISSION,
    )
    .await?
    .unwrap_or(role_default))
}

/// Agent half of the guard: the agent itself must be active, run
/// at standard trust and hold the permission, for reads as well
/// (TS decides the agent first, then intersects with the person).
async fn require_agent_authority(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Option<Uuid>,
    configure: bool,
) -> Result<(), ApiError> {
    use paperclip_domain::AgentStatus;
    let agent = store.get_agent(agent_id).await?;
    if agent.company_id != company_id
        || matches!(
            agent.status,
            AgentStatus::Terminated | AgentStatus::PendingApproval | AgentStatus::Paused
        )
    {
        return Err(ApiError::forbidden("Agent is not active"));
    }
    if !agent_has_standard_trust(store, company_id, agent_id, run_id).await? {
        let action = if configure { "configure" } else { "read" };
        return Err(ApiError::forbidden(format!(
            "low_trust_review agents cannot use company-wide or privileged connections:{action} APIs by default."
        )));
    }
    if !holds_manager_permission(store, company_id, "agent", &agent_id.to_string(), false).await? {
        return Err(ApiError::forbidden(format!(
            "Missing permission: {MANAGER_PERMISSION}."
        )));
    }
    Ok(())
}

/// Guard outcome (plan D53 subset). `person` is always known:
/// the guard rejects actors without a responsible person.
#[derive(Debug)]
pub(crate) struct AiPrincipal {
    pub(crate) person: String,
    pub(crate) manager: bool,
    pub(crate) viewer: bool,
}

/// TS managementGuard subset for purpose='ai' (plan D53).
/// `configure` selects viewer denial; reads allow viewers.
pub(crate) async fn ai_guard(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
    configure: bool,
) -> Result<AiPrincipal, ApiError> {
    actor.require_company(company_id)?;
    match actor {
        Actor::None => Err(ApiError::unauthorized("authentication required")),
        Actor::Board { user_id, .. } if user_id.is_nil() => Ok(AiPrincipal {
            person: LOCAL_BOARD.to_owned(),
            manager: true,
            viewer: false,
        }),
        // TS assertCompanyAccess: a scoped key never reaches these
        // routes, not even to reconnect its owner's own account.
        Actor::Board {
            restricted_key: true,
            ..
        } => Err(ApiError::forbidden(SCOPED_KEY_MSG)),
        Actor::Board {
            user_id,
            instance_admin,
            ..
        } => {
            let person = user_id.to_string();
            let Some(role) = active_role(store, company_id, &person).await? else {
                return Err(ApiError::forbidden(MEMBERSHIP_MSG));
            };
            let viewer = role.as_deref() == Some("viewer");
            if configure && viewer {
                return Err(ApiError::forbidden(MEMBERSHIP_MSG));
            }
            let role_default = matches!(role.as_deref(), Some("owner" | "admin"));
            let manager = !viewer
                && (*instance_admin
                    || holds_manager_permission(store, company_id, "user", &person, role_default)
                        .await?);
            Ok(AiPrincipal {
                person,
                manager,
                viewer,
            })
        }
        Actor::Agent {
            agent_id,
            responsible_user_id,
            run_id,
            ..
        } => {
            if !stampable(responsible_user_id) {
                return Err(ApiError::forbidden(
                    "Connection management requires a responsible user",
                ));
            }
            let person = responsible_user_id.clone();
            let role = active_role(store, company_id, &person).await?;
            let agent_member = agent_is_member(store, company_id, *agent_id).await?;
            let (Some(role), true) = (role, agent_member) else {
                return Err(ApiError::forbidden(
                    "Connection management requires active agent and responsible-user memberships",
                ));
            };
            require_agent_authority(store, company_id, *agent_id, *run_id, configure).await?;
            let viewer = role.as_deref() == Some("viewer");
            if configure && viewer {
                return Err(ApiError::forbidden(MEMBERSHIP_MSG));
            }
            // The agent's own permission is proven above; managing
            // also needs the person's.
            let role_default = matches!(role.as_deref(), Some("owner" | "admin"));
            let manager = !viewer
                && holds_manager_permission(store, company_id, "user", &person, role_default)
                    .await?;
            Ok(AiPrincipal {
                person,
                manager,
                viewer,
            })
        }
    }
}

/// Parsed `config.ai` metadata (TS aiConnectionMetadataSchema:
/// provider + method enums, optional routing, strict keys —
/// unknown keys fail the parse and the row is skipped upstream).
pub(crate) fn ai_metadata(config_json: &str) -> Option<(String, String, Option<Value>)> {
    let config: Value = serde_json::from_str(config_json).ok()?;
    let ai = config.get("ai")?;
    let obj = ai.as_object()?;
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "provider" | "method" | "routing"))
    {
        return None;
    }
    let provider = obj.get("provider")?.as_str()?;
    if !PROVIDERS.contains(&provider) {
        return None;
    }
    let method = obj.get("method")?.as_str()?;
    if !METHODS.contains(&method) {
        return None;
    }
    let routing = match obj.get("routing") {
        None => None,
        Some(raw) => Some(ai_routing(raw)?),
    };
    Some((provider.to_owned(), method.to_owned(), routing))
}

/// JS `string.length` (UTF-16 units), which zod limits count.
fn js_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Bedrock region: /^[a-z]{2}(?:-[a-z]+)+-\d$/.
fn is_aws_region(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    let [head, middle @ .., tail] = parts.as_slice() else {
        return false;
    };
    let lower = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase());
    head.len() == 2
        && lower(head)
        && !middle.is_empty()
        && middle.iter().all(|part| lower(part))
        && tail.len() == 1
        && tail.bytes().all(|b| b.is_ascii_digit())
}

/// Gateway/local endpoint rule: HTTPS (or HTTP on loopback), no
/// credentials, query or fragment; local kinds are loopback only.
fn routing_url_ok(base_url: &str, local_only: bool) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let filled = |part: Option<&str>| part.is_some_and(|p| !p.is_empty());
    url.username().is_empty()
        && !filled(url.password())
        && !filled(url.query())
        && !filled(url.fragment())
        && (url.scheme() == "https" || (url.scheme() == "http" && loopback))
        && (loopback || !local_only)
}

/// TS aiProviderRoutingSchema: strict parse, trims and defaults
/// included. None = invalid (the whole account is then skipped).
fn ai_routing(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    if obj.keys().any(|k| {
        !matches!(
            k.as_str(),
            "kind" | "protocol" | "baseUrl" | "auth" | "region" | "models"
        )
    }) {
        return None;
    }
    let kind = obj.get("kind")?.as_str()?;
    let protocol = obj.get("protocol")?.as_str()?;
    if !matches!(kind, "openrouter" | "bedrock" | "gateway" | "local")
        || !matches!(protocol, "responses" | "messages" | "chat" | "bedrock")
    {
        return None;
    }
    let base_url = match obj.get("baseUrl") {
        None => None,
        Some(v) => Some(v.as_str()?.trim()),
    };
    if base_url.is_some_and(|url| js_len(url) > ROUTING_URL_MAX) {
        return None;
    }
    let auth = match obj.get("auth") {
        None => "bearer",
        Some(v) => v.as_str()?,
    };
    if !matches!(auth, "bearer" | "api_key" | "none") {
        return None;
    }
    let region = match obj.get("region") {
        None => None,
        Some(v) => Some(v.as_str().filter(|r| is_aws_region(r))?),
    };
    let models = match obj.get("models") {
        None => Vec::new(),
        Some(v) => v
            .as_array()?
            .iter()
            .map(routing_model)
            .collect::<Option<Vec<_>>>()?,
    };
    if models.len() > ROUTING_MODELS_MAX {
        return None;
    }
    // Cross-field rules (superRefine).
    let has_url = base_url.is_some_and(|url| !url.is_empty());
    let valid = match kind {
        "bedrock" => protocol == "bedrock" && region.is_some() && auth == "bearer" && !has_url,
        _ => {
            protocol != "bedrock"
                && region.is_none()
                && (auth != "api_key" || protocol == "messages")
                && match kind {
                    "openrouter" => !has_url && auth == "bearer",
                    _ => routing_url_ok(base_url.unwrap_or(""), kind == "local"),
                }
        }
    };
    if !valid {
        return None;
    }
    let mut out = json!({ "kind": kind, "protocol": protocol, "auth": auth, "models": models });
    if let Some(url) = base_url {
        out["baseUrl"] = json!(url);
    }
    if let Some(region) = region {
        out["region"] = json!(region);
    }
    Some(out)
}

/// One `routing.models` entry (strict `{ id, label? }`, trimmed).
fn routing_model(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    if obj.keys().any(|k| !matches!(k.as_str(), "id" | "label")) {
        return None;
    }
    let id = obj.get("id")?.as_str()?.trim();
    if id.is_empty() || js_len(id) > ROUTING_MODEL_ID_MAX {
        return None;
    }
    let mut out = json!({ "id": id });
    if let Some(label) = obj.get("label") {
        let label = label.as_str()?.trim();
        if js_len(label) > ROUTING_MODEL_LABEL_MAX {
            return None;
        }
        out["label"] = json!(label);
    }
    Some(out)
}

/// TS aiSubscriptionNeedsIsolatedLogin (shared): preview-era
/// subscription copies for openai/xai/google not yet isolated.
fn needs_isolated_login(config_json: &str, provider: &str, method: &str) -> bool {
    if method != "subscription" || !matches!(provider, "openai" | "xai" | "google") {
        return false;
    }
    match serde_json::from_str::<Value>(config_json) {
        Ok(config) => config.get("aiIsolatedSubscription") != Some(&json!(true)),
        Err(_) => true,
    }
}

/// TS supportsAiConnectionUsage (shared table).
fn supports_usage(provider: &str, method: &str) -> bool {
    if method == "subscription" {
        matches!(provider, "openai" | "anthropic" | "xai")
    } else {
        provider == "openrouter"
    }
}

/// TS canUseCredential.
pub(crate) fn can_use(
    grant_kind: &str,
    subject_user_id: Option<&str>,
    person: &str,
    audience: &[String],
) -> bool {
    match grant_kind {
        "user" => subject_user_id == Some(person),
        "organization" => audience.is_empty() || audience.iter().any(|m| m == person),
        _ => false,
    }
}

/// One summary row of GET list (TS service.list mapping).
fn account_json(
    row: &AiConnectionRow,
    company_id: Uuid,
    person: &str,
    is_default: bool,
    owner_name: Option<&str>,
) -> Option<Value> {
    let (provider, method, routing) = ai_metadata(&row.config_json)?;
    let needs_reconnect = needs_isolated_login(&row.config_json, &provider, method.as_str());
    let status = if row.grant_status == "revoked" {
        "revoked"
    } else if row.grant_status == "expired" {
        "expired"
    } else if row.grant_status != "active"
        || !row.enabled
        || row.status != "active"
        || row.health_status != "ok"
        || needs_reconnect
    {
        "needs_attention"
    } else {
        "connected"
    };
    let tenant_name = serde_json::from_str::<Value>(&row.provider_tenant_json)
        .ok()
        .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned));
    let owner_name = owner_name.map(str::to_owned).unwrap_or_else(|| {
        if row.subject_user_id.as_deref() == Some(person) {
            "You".to_owned()
        } else {
            "Account owner".to_owned()
        }
    });
    let mut out = json!({
        "id": row.connection_id,
        "grantId": row.grant_id,
        "companyId": company_id.to_string(),
        "provider": provider,
        "method": method,
        "usageProbeSupported": supports_usage(&provider, &method),
        "name": row.name,
        "ownership": if row.grant_kind == "user" { "personal" } else { "shared" },
        "ownerName": owner_name,
        "isDefault": is_default,
        "status": status,
    });
    if let Some(routing) = routing {
        out["routing"] = routing;
    }
    if let Some(label) = tenant_name {
        out["accountLabel"] = json!(label);
    }
    if needs_reconnect {
        out["unavailableReason"] =
            json!("Reconnect with a separate sign-in to protect your existing terminal login.");
    }
    if let Some(subject) = &row.subject_user_id {
        out["ownerUserId"] = json!(subject);
    }
    Some(out)
}

/// Grant id -> people it is limited to (absent = whole company).
pub(crate) async fn grant_audiences(
    store: &Store,
    company_id: Uuid,
) -> Result<HashMap<String, Vec<String>>, ApiError> {
    use sqlx::Row as _;
    let member_rows = sqlx::query(
        "SELECT grant_id, subject_id FROM connection_grant_members WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_all(store.pool())
    .await
    .map_err(db_err)?;
    // Members are always people (0057 subject_type CHECK).
    let mut audiences: HashMap<String, Vec<String>> = HashMap::new();
    for member in &member_rows {
        let grant_id: String = member.try_get("grant_id").map_err(db_err)?;
        let subject_id: String = member.try_get("subject_id").map_err(db_err)?;
        audiences.entry(grant_id).or_default().push(subject_id);
    }
    Ok(audiences)
}

/// TS service.list: every AI account whose credential `person`
/// may use, sorted by (id, grantId). Both GET routes read through
/// this, so list and active-runs visibility cannot drift apart.
pub(crate) async fn visible_accounts(
    store: &Store,
    company_id: Uuid,
    person: &str,
) -> Result<Vec<Value>, ApiError> {
    use sqlx::Row as _;
    let rows = store.list_ai_connection_rows(company_id).await?;
    let audiences = grant_audiences(store, company_id).await?;
    let default_grants: HashSet<String> = store
        .list_ai_provider_defaults(company_id, person)
        .await?
        .into_iter()
        .map(|(_, grant_id)| grant_id)
        .collect();
    // Names of company people only; other owners stay anonymous.
    let owner_rows = sqlx::query(
        "SELECT u.id, u.name FROM \"user\" u \
         JOIN company_memberships m ON m.principal_id = u.id \
         WHERE m.company_id = ? AND m.principal_type = 'user'",
    )
    .bind(company_id.to_string())
    .fetch_all(store.pool())
    .await
    .map_err(db_err)?;
    let mut owner_names: HashMap<String, String> = HashMap::new();
    for owner in &owner_rows {
        owner_names.insert(
            owner.try_get("id").map_err(db_err)?,
            owner.try_get("name").map_err(db_err)?,
        );
    }
    let mut accounts: Vec<Value> = rows
        .iter()
        .filter(|row| {
            can_use(
                &row.grant_kind,
                row.subject_user_id.as_deref(),
                person,
                audiences.get(&row.grant_id).map_or(&[], Vec::as_slice),
            )
        })
        .filter_map(|row| {
            let owner_name = row
                .subject_user_id
                .as_ref()
                .and_then(|subject| owner_names.get(subject))
                .map(String::as_str);
            let is_default = default_grants.contains(&row.grant_id);
            account_json(row, company_id, person, is_default, owner_name)
        })
        .collect();
    accounts.sort_by(|a, b| {
        a["id"]
            .as_str()
            .cmp(&b["id"].as_str())
            .then_with(|| a["grantId"].as_str().cmp(&b["grantId"].as_str()))
    });
    Ok(accounts)
}

pub(crate) fn no_store_json(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}

/// GET /companies/:companyId/ai-connections (list).
async fn list_ai_connections(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let company_id = company_path_uuid(&company_id)?;
    let principal = ai_guard(&state.store, &actor, company_id, false).await?;
    if let Some(agent_id) = query.get("agentId")
        && canonical_uuid(agent_id).is_none()
    {
        return Err(ApiError::validation("Invalid agent ID"));
    }
    let person = principal.person.as_str();
    let mut connections = visible_accounts(&state.store, company_id, person).await?;
    // Only board callers choose a personal default (TS omits the
    // field for agents).
    if matches!(actor, Actor::Board { .. }) {
        for account in &mut connections {
            let can_set = !principal.viewer
                && account["ownership"] == "personal"
                && account["ownerUserId"] == person
                && account.get("routing").is_none();
            account["canSetDefault"] = json!(can_set);
        }
    }
    Ok(no_store_json(
        StatusCode::OK,
        json!({
            "currentUserId": person,
            "pools": [],
            "canManageConnections": principal.manager,
            "connections": connections,
        }),
    ))
}

/// GET /companies/:companyId/ai-connections/:connectionId/active-runs.
async fn list_ai_active_runs(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id, connection_id)): Path<(String, String)>,
) -> HandlerResult {
    let company_id = company_path_uuid(&company_id)?;
    let principal = ai_guard(&state.store, &actor, company_id, false).await?;
    let connection_id = canonical_uuid(&connection_id)
        .ok_or_else(|| ApiError::validation("Invalid connection ID"))?
        .to_string();
    let accounts = visible_accounts(&state.store, company_id, &principal.person).await?;
    if !accounts
        .iter()
        .any(|account| account["id"] == connection_id.as_str())
    {
        return Err(ApiError::not_found("AI connection not found"));
    }
    let runs = sqlx::query(
        "SELECT r.id, a.id AS agent_id, a.name AS agent_name, r.status \
         FROM heartbeat_runs r \
         JOIN agents a ON a.id = r.agent_id \
         WHERE r.company_id = ? AND r.status IN ('queued', 'running') \
           AND CASE WHEN json_valid(r.context_snapshot) \
                    THEN json_extract(r.context_snapshot, '$.aiConnection.connectionId') \
                    END = ?",
    )
    .bind(company_id.to_string())
    .bind(&connection_id)
    .fetch_all(state.store.pool())
    .await
    .map_err(db_err)?;
    use sqlx::Row as _;
    let mut out = Vec::new();
    for run in &runs {
        out.push(json!({
            "id": run.try_get::<String, _>("id").map_err(db_err)?,
            "agentId": run.try_get::<String, _>("agent_id").map_err(db_err)?,
            "agentName": run.try_get::<String, _>("agent_name").map_err(db_err)?,
            "status": run.try_get::<String, _>("status").map_err(db_err)?,
        }));
    }
    Ok(no_store_json(StatusCode::OK, json!(out)))
}

// zod createAiConnectionSchema limits (wire contract).
const NAME_MAX: usize = 160;
const API_KEY_MAX: usize = 32_768;
const LOGIN_SESSION_ID_MAX: usize = 128;
const AGENT_IDS_MAX: usize = 1000;
/// Body keys that claim an identity; agents may not send them.
const IDENTITY_KEYS: [&str; 4] = [
    "responsibleUserId",
    "onBehalfOfUserId",
    "createdByUserId",
    "createdByAgentId",
];

/// Parsed POST body. No `Debug`: it holds the plaintext key.
pub(crate) struct CreateInput {
    pub(crate) provider: String,
    pub(crate) method: String,
    pub(crate) name: String,
    pub(crate) personal: bool,
    routing: Option<Value>,
    api_key: Option<String>,
    pub(crate) connection_id: Option<Uuid>,
    pub(crate) agent_ids: Vec<Uuid>,
    pub(crate) all_agents: bool,
}

/// Optional string field: absent is fine, any other type (null
/// included) is not. Trimmed, as zod does.
fn optional_text<'a>(
    body: &'a Map<String, Value>,
    field: &str,
    max: usize,
) -> Result<Option<&'a str>, ApiError> {
    let Some(raw) = body.get(field) else {
        return Ok(None);
    };
    raw.as_str()
        .map(str::trim)
        .filter(|text| js_len(text) <= max)
        .map(Some)
        .ok_or_else(|| ApiError::validation(format!("Invalid {field}")))
}

fn required_choice(
    body: &Map<String, Value>,
    field: &str,
    choices: &[&str],
) -> Result<String, ApiError> {
    body.get(field)
        .and_then(Value::as_str)
        .filter(|value| choices.contains(value))
        .map(str::to_owned)
        .ok_or_else(|| ApiError::validation(format!("Invalid {field}")))
}

/// TS aiConnectionLoginIntentSchema: an account that somebody signs in to.
pub(crate) fn parse_target(body: &Map<String, Value>) -> Result<CreateInput, ApiError> {
    const FIELDS: [&str; 7] = [
        "provider",
        "method",
        "name",
        "ownership",
        "connectionId",
        "agentIds",
        "allAgents",
    ];
    if let Some(key) = body.keys().find(|key| !FIELDS.contains(&key.as_str())) {
        return Err(ApiError::validation(format!("Unrecognized key: {key}")));
    }
    let provider = required_choice(body, "provider", &["anthropic", "openai", "xai", "google"])?;
    let method = required_choice(body, "method", &["subscription"])?;
    let ownership = required_choice(body, "ownership", &["personal", "shared"])?;
    let name = optional_text(body, "name", NAME_MAX)?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ApiError::validation("Invalid name"))?;
    let (connection_id, agent_ids, all_agents) = parse_reach(body)?;
    Ok(CreateInput {
        provider,
        method,
        name: name.to_owned(),
        personal: ownership == "personal",
        routing: None,
        api_key: None,
        connection_id,
        agent_ids,
        all_agents,
    })
}

fn id_field(body: &Map<String, Value>, field: &str) -> Result<Option<Uuid>, ApiError> {
    body.get(field)
        .map(|raw| {
            raw.as_str()
                .and_then(canonical_uuid)
                .ok_or_else(|| ApiError::validation(format!("Invalid {field}")))
        })
        .transpose()
}

/// The connection to sign in to again, and the agents that get a new one.
fn parse_reach(body: &Map<String, Value>) -> Result<(Option<Uuid>, Vec<Uuid>, bool), ApiError> {
    let invalid = |message: &str| ApiError::validation(message);
    let connection_id = id_field(body, "connectionId")?;
    let agent_ids = match body.get("agentIds") {
        None => Vec::new(),
        Some(raw) => raw
            .as_array()
            .filter(|ids| ids.len() <= AGENT_IDS_MAX)
            .and_then(|ids| {
                ids.iter()
                    .map(|id| id.as_str().and_then(canonical_uuid))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| invalid("Invalid agentIds"))?,
    };
    let all_agents = match body.get("allAgents") {
        None => false,
        Some(raw) => raw.as_bool().ok_or_else(|| invalid("Invalid allAgents"))?,
    };
    Ok((connection_id, agent_ids, all_agents))
}

/// TS createAiConnectionSchema, strict keys and cross-field rules.
fn parse_create(body: &Value) -> Result<CreateInput, ApiError> {
    let invalid = |message: &str| ApiError::validation(message);
    let body = body
        .as_object()
        .ok_or_else(|| invalid("Body must be an object"))?;
    if let Some(key) = body.keys().find(|key| {
        !matches!(
            key.as_str(),
            "provider"
                | "method"
                | "name"
                | "ownership"
                | "routing"
                | "apiKey"
                | "environmentId"
                | "loginSessionId"
                | "connectionId"
                | "agentIds"
                | "allAgents"
        )
    }) {
        return Err(ApiError::validation(format!("Unrecognized key: {key}")));
    }
    let provider = required_choice(body, "provider", &PROVIDERS)?;
    let method = required_choice(body, "method", &METHODS)?;
    let ownership = required_choice(body, "ownership", &["personal", "shared"])?;
    let name = optional_text(body, "name", NAME_MAX)?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| invalid("Invalid name"))?;
    let api_key = optional_text(body, "apiKey", API_KEY_MAX)?;
    if api_key == Some("") {
        return Err(invalid("Invalid apiKey"));
    }
    let login_session = optional_text(body, "loginSessionId", LOGIN_SESSION_ID_MAX)?;
    if !body.get("environmentId").is_some_and(Value::is_null) {
        id_field(body, "environmentId")?;
    }
    let (connection_id, agent_ids, all_agents) = parse_reach(body)?;
    let routing = body
        .get("routing")
        .map(|raw| ai_routing(raw).ok_or_else(|| invalid("Invalid routing")))
        .transpose()?;

    if method == "subscription" && matches!(provider.as_str(), "github" | "openrouter") {
        return Err(invalid("Unsupported sign-in method"));
    }
    if let Some(routing) = &routing {
        let kind = routing["kind"].as_str().unwrap_or_default();
        if method != "api_key"
            || (kind == "openrouter" && provider != "openrouter")
            || (kind == "bedrock" && provider != "anthropic")
        {
            return Err(invalid(
                "Routing requires the matching provider and API authentication.",
            ));
        }
        let expected = if routing["protocol"] == "messages" {
            "anthropic"
        } else {
            "openai"
        };
        if matches!(kind, "gateway" | "local") && provider != expected {
            return Err(invalid(
                "The provider must match the endpoint’s API format.",
            ));
        }
    }
    let has_login = login_session.is_some_and(|id| !id.is_empty());
    if routing.as_ref().is_some_and(|r| r["auth"] == "none") {
        if api_key.is_some() || has_login {
            return Err(invalid("Provide only the selected authentication method."));
        }
    } else if (method == "api_key") != api_key.is_some() || (method == "api_key") == has_login {
        return Err(invalid(
            "Provide exactly the credential for the selected sign-in method",
        ));
    }
    Ok(CreateInput {
        provider,
        method,
        name: name.to_owned(),
        personal: ownership == "personal",
        routing,
        api_key: api_key.map(str::to_owned),
        connection_id,
        agent_ids,
        all_agents,
    })
}

/// (catalog slug, application name) for a new connection: TS
/// aiConnectionCatalogSlug + the catalog definition names.
pub(crate) fn catalog_entry(
    provider: &str,
    routing: Option<&Value>,
) -> (&'static str, &'static str) {
    if let Some(routing) = routing {
        return match (routing["kind"].as_str(), routing["protocol"].as_str()) {
            (Some("gateway"), Some("messages")) => ("messages-api", "Messages API"),
            (Some("gateway"), Some("chat")) => ("chat-completions-api", "Chat Completions API"),
            (Some("gateway"), _) => ("responses-api", "Responses API"),
            (Some("bedrock"), _) => ("bedrock", "Amazon Bedrock"),
            (Some("local"), _) => ("local", "Local endpoint"),
            _ => ("openrouter", "OpenRouter"),
        };
    }
    match provider {
        "anthropic" => ("anthropic", "Anthropic (Claude)"),
        "openai" => ("openai", "OpenAI"),
        "xai" => ("xai", "Grok"),
        "google" => ("antigravity", "Antigravity"),
        "github" => ("github-copilot", "GitHub Copilot"),
        _ => ("openrouter", "OpenRouter"),
    }
}

/// Whether a `SELECT COUNT(*)` with these bound values finds a row.
async fn count_matches(store: &Store, sql: &'static str, binds: &[&str]) -> Result<bool, ApiError> {
    let mut query = sqlx::query_scalar::<_, i64>(sql);
    for value in binds {
        query = query.bind((*value).to_owned());
    }
    Ok(query.fetch_one(store.pool()).await.map_err(db_err)? > 0)
}

/// Extra authority an agent needs to create or reconnect (TS runs a
/// second `connections:profiles` decision for agents, and requires
/// the run to own open, standard-mode work). Stricter than TS:
/// agents connect personal accounts only and target no agents.
async fn require_agent_can_connect(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Option<Uuid>,
    person: &str,
    input: &CreateInput,
) -> Result<(), ApiError> {
    if !input.personal || input.all_agents || !input.agent_ids.is_empty() {
        return Err(ApiError::forbidden(
            "Agents can only connect a personal account for their responsible user",
        ));
    }
    // TS wants agent-configure rights over every agent that runs on
    // the account; here an installed account is a person's to change.
    if let Some(connection_id) = input.connection_id
        && count_matches(
            store,
            "SELECT COUNT(*) FROM tool_connection_installs \
             WHERE company_id = ? AND connection_id = ?",
            &[&company_id.to_string(), &connection_id.to_string()],
        )
        .await?
    {
        return Err(ApiError::forbidden(
            "Agents cannot reconnect an account that agents already use",
        ));
    }
    let missing = || ApiError::forbidden(format!("Missing permission: {PROFILE_PERMISSION}."));
    let agent = agent_id.to_string();
    if explicit_permission(store, company_id, "agent", &agent, PROFILE_PERMISSION).await?
        != Some(true)
    {
        return Err(missing());
    }
    let allowed = match explicit_permission(store, company_id, "user", person, PROFILE_PERMISSION)
        .await?
    {
        Some(granted) => granted,
        None => {
            let role = active_role(store, company_id, person).await?.flatten();
            matches!(role.as_deref(), Some("owner" | "admin"))
                && explicit_permission(store, company_id, "user", person, TOOLS_ADMIN_PERMISSION)
                    .await?
                    .unwrap_or(true)
        }
    };
    if !allowed {
        return Err(missing());
    }
    match run_id {
        Some(run_id) => require_eligible_run(store, company_id, agent_id, run_id, person).await,
        None => Ok(()),
    }
}

/// TS connection-management run checks for a change.
async fn require_eligible_run(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
    person: &str,
) -> Result<(), ApiError> {
    use sqlx::Row as _;
    let lost = || ApiError::forbidden("Run no longer owns an eligible task");
    let run = store
        .get_run_context(company_id, run_id)
        .await?
        .filter(|run| run.agent_id == agent_id && run.status == "running")
        .ok_or_else(lost)?;
    if run.responsible_user_id.as_deref() != Some(person) {
        return Err(ApiError::forbidden(
            "Run responsible-user authority has changed",
        ));
    }
    let snapshot: Value = match run.context_snapshot.as_deref() {
        None => Value::Null,
        Some(raw) => serde_json::from_str(raw).map_err(|_| lost())?,
    };
    let skill_test = || ApiError::forbidden("Skill tests cannot administer connections");
    if !matches!(
        snapshot.get("paperclipSkillTest"),
        None | Some(Value::Null | Value::Bool(false))
    ) {
        return Err(skill_test());
    }
    let issue_id = run.issue_id.map(|id| id.to_string()).or_else(|| {
        ["issueId", "taskId"]
            .iter()
            .find_map(|key| snapshot.get(key)?.as_str())
            .map(str::to_owned)
    });
    let Some(issue_id) = issue_id else {
        return Ok(());
    };
    let issue = sqlx::query(
        "SELECT assignee_agent_id, status, work_mode FROM issues \
         WHERE company_id = ? AND id = ?",
    )
    .bind(company_id.to_string())
    .bind(issue_id)
    .fetch_optional(store.pool())
    .await
    .map_err(db_err)?
    .ok_or_else(lost)?;
    let assignee: Option<String> = issue.try_get("assignee_agent_id").map_err(db_err)?;
    let status: String = issue.try_get("status").map_err(db_err)?;
    let mode: String = issue.try_get("work_mode").map_err(db_err)?;
    if assignee != Some(agent_id.to_string()) || matches!(status.as_str(), "cancelled" | "done") {
        return Err(lost());
    }
    match mode.as_str() {
        "standard" => Ok(()),
        "skill_test" => Err(skill_test()),
        _ => Err(ApiError::forbidden(
            "Connection changes are unavailable in Ask and Plan modes",
        )),
    }
}

/// TS assertAiConnectionCreateAccess, after the guard.
pub(crate) async fn require_create_access(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    principal: &AiPrincipal,
    input: &CreateInput,
) -> Result<(), ApiError> {
    let store = &state.store;
    if let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    {
        require_agent_can_connect(
            store,
            company_id,
            *agent_id,
            *run_id,
            &principal.person,
            input,
        )
        .await?;
    }
    if let Some(connection_id) = input.connection_id {
        let connection_id = connection_id.to_string();
        let rows = store.list_ai_connection_rows(company_id).await?;
        let owner = rows
            .iter()
            .find(|row| row.connection_id == connection_id)
            .and_then(|row| {
                row.subject_user_id
                    .as_ref()
                    .or(row.connection_created_by_user_id.as_ref())
            });
        return if owner == Some(&principal.person) {
            Ok(())
        } else {
            Err(ApiError::forbidden(
                "Only the account owner can reconnect this AI connection",
            ))
        };
    }
    let company_shared = !input.personal || input.all_agents;
    if company_shared && !principal.manager {
        return Err(ApiError::forbidden(
            "A connection manager must authorize company-shared access",
        ));
    }
    let targets_agents = !input.agent_ids.is_empty();
    if targets_agents
        && !principal.manager
        && !crate::routes_access::effective_grant_keys(state, actor, company_id)
            .await?
            .contains(AGENT_CONFIGURE_PERMISSION)
    {
        return Err(ApiError::forbidden("You cannot configure this agent"));
    }
    Ok(())
}

/// (type, id, agent, run) recorded for a change or a secret read.
fn audit_actor(actor: &Actor, person: &str) -> (&'static str, String, Option<Uuid>, Option<Uuid>) {
    match actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => ("agent", agent_id.to_string(), Some(*agent_id), *run_id),
        _ => ("user", person.to_owned(), None, None),
    }
}

fn save_refusal(refusal: AiSaveRefusal) -> ApiError {
    match refusal {
        AiSaveRefusal::NotMember => {
            ApiError::forbidden("An active company member must own this connection")
        }
        AiSaveRefusal::NotFound => ApiError::not_found("AI connection not found"),
        AiSaveRefusal::NotOwner => ApiError::forbidden("Only the account owner can reconnect it"),
        AiSaveRefusal::ProviderChanged => ApiError::validation("Reconnect cannot change providers"),
        AiSaveRefusal::RoutingChanged => ApiError::validation(
            "Reconnect must retain this connection’s routing. Create another connection to change its destination.",
        ),
        AiSaveRefusal::MethodOrOwnershipChanged => {
            ApiError::validation("Reconnect cannot change the sign-in method or ownership")
        }
        AiSaveRefusal::ChangedSinceStart => {
            ApiError::validation("The connection changed. Start reconnect again.")
        }
        AiSaveRefusal::SlotTampered => ApiError::conflict(
            "This account's saved sign-in slot was changed outside this connection. Add the account as a new connection.",
        ),
        AiSaveRefusal::ForeignAgent => ApiError::forbidden("Agent does not belong to this company"),
    }
}

/// POST /companies/:companyId/ai-connections: save an account from
/// an API key, after the provider has accepted the key.
async fn create_ai_connection(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = company_path_uuid(&company_id)?;
    let principal = ai_guard(&state.store, &actor, company_id, true).await?;
    let is_agent = matches!(actor, Actor::Agent { .. });
    if is_agent && IDENTITY_KEYS.iter().any(|key| body.get(key).is_some()) {
        return Err(ApiError::forbidden(
            "Management identity is derived from authentication",
        ));
    }
    let input = parse_create(&body)?;
    require_create_access(&state, &actor, company_id, &principal, &input).await?;
    if input.method != "api_key" {
        return Err(ApiError::validation(
            "Use the existing provider sign-in flow to connect a subscription",
        ));
    }
    let attempt_started_at = OffsetDateTime::now_utc();
    let api_key = input.api_key.as_deref();
    if input.provider == "github" {
        let coded = |message: &str, code: &str| {
            ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, message, code, json!({}))
        };
        // The Copilot check needs an execution environment, which
        // this port does not have (plan D55): never saved unchecked.
        return Err(
            if api_key.is_some_and(|key| key.starts_with("github_pat_")) {
                coded(
                    "Copilot requires verification in the selected execution environment.",
                    "copilot_environment_required",
                )
            } else {
                coded(
                    "Use a personal fine-grained token with Copilot Requests permission.",
                    "COPILOT_AUTH_REQUIRED",
                )
            },
        );
    }
    // Custom endpoints are not contacted (TS): the key must never
    // go to a caller-supplied address from here.
    let fixed_endpoint = input
        .routing
        .as_ref()
        .is_none_or(|routing| routing["kind"] == "openrouter");
    if fixed_endpoint && let Some(key) = api_key {
        state
            .ai_key_verifier
            .clone()
            .verify(input.provider.clone(), key.to_owned())
            .await?;
        // The provider may take seconds; authority must still hold.
        let principal = ai_guard(&state.store, &actor, company_id, true).await?;
        require_create_access(&state, &actor, company_id, &principal, &input).await?;
    }
    let credential = api_key
        .map(|key| encrypted(&state, company_id, key))
        .transpose()?;
    let account = to_save(
        (company_id, &principal, &actor),
        input,
        credential,
        attempt_started_at,
    );
    let saved = outcome(state.store.save_ai_connection(&account).await?)?;
    Ok(no_store_json(StatusCode::CREATED, saved_json(saved)))
}

/// A credential in the form in which it is kept.
pub(crate) fn encrypted(
    state: &AppState,
    company_id: Uuid,
    key: &str,
) -> Result<AiCredentialMaterial, ApiError> {
    let ciphertext = global_provider(&state.config)
        .and_then(|provider| provider.encrypt(&company_id.to_string(), key))
        .map_err(|err| ApiError::internal(err.to_string()))?;
    Ok(AiCredentialMaterial {
        value_sha256: sha256_hex(key),
        fingerprint_sha256: sha256_hex(&ciphertext),
        ciphertext,
    })
}

/// What is to be saved of an account that somebody may have.
pub(crate) fn to_save(
    (company_id, principal, actor): (Uuid, &AiPrincipal, &Actor),
    input: CreateInput,
    credential: Option<AiCredentialMaterial>,
    attempt_started_at: OffsetDateTime,
) -> SaveAiConnection {
    let (catalog_slug, application_name) = catalog_entry(&input.provider, input.routing.as_ref());
    let (actor_type, actor_id, actor_agent_id, actor_run_id) =
        audit_actor(actor, &principal.person);
    SaveAiConnection {
        company_id,
        require_membership: principal.person != LOCAL_BOARD,
        user_id: principal.person.clone(),
        connection_id: input.connection_id,
        provider: input.provider,
        method: input.method,
        name: input.name,
        personal: input.personal,
        routing: input.routing,
        all_agents: input.all_agents,
        agent_ids: input.agent_ids,
        catalog_slug: catalog_slug.to_owned(),
        application_name: application_name.to_owned(),
        is_signed_in_apart: false,
        credential,
        attempt_started_at,
        actor_type: actor_type.to_owned(),
        actor_id,
        actor_agent_id,
        actor_run_id,
    }
}

pub(crate) fn outcome(outcome: AiSaveOutcome) -> Result<(Uuid, Uuid), ApiError> {
    match outcome {
        AiSaveOutcome::Saved {
            connection_id,
            grant_id,
        } => Ok((connection_id, grant_id)),
        AiSaveOutcome::Refused(refusal) => Err(save_refusal(refusal)),
    }
}

pub(crate) fn saved_json((connection, grant): (Uuid, Uuid)) -> Value {
    json!({ "connectionId": connection.to_string(), "grantId": grant.to_string() })
}

/// PUT /companies/:companyId/ai-connections/default: the person
/// chooses one of their own accounts for its provider.
async fn set_default_ai_connection(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = company_path_uuid(&company_id)?;
    let principal = ai_guard(&state.store, &actor, company_id, true).await?;
    let person = principal.person.as_str();
    if let Actor::Agent {
        agent_id,
        run_id: Some(run_id),
        ..
    } = &actor
    {
        require_eligible_run(&state.store, company_id, *agent_id, *run_id, person).await?;
    }
    let grant_id = body["grantId"]
        .as_str()
        .and_then(canonical_uuid)
        .ok_or_else(|| ApiError::validation("Choose a personal connection"))?;
    // As on reconnect: an account other agents run on is a person's
    // to change (TS wants agent-configure rights over each of them).
    if matches!(actor, Actor::Agent { .. })
        && count_matches(
            &state.store,
            "SELECT COUNT(*) FROM tool_connection_installs i \
             JOIN connection_grants g ON g.company_id = i.company_id \
               AND g.connection_id = i.connection_id \
             WHERE g.company_id = ? AND g.id = ? AND g.subject_user_id = ?",
            &[&company_id.to_string(), &grant_id.to_string(), person],
        )
        .await?
    {
        return Err(ApiError::forbidden(
            "Agents cannot choose an account that agents already use",
        ));
    }
    let (kind, id, agent_id, run_id) = audit_actor(&actor, person);
    let audit = AiActor {
        kind,
        id: &id,
        agent_id,
        run_id,
    };
    match state
        .store
        .choose_ai_provider_default(company_id, person, grant_id, &audit)
        .await?
    {
        AiDefaultOutcome::Changed => Ok(no_store_json(StatusCode::OK, json!({ "ok": true }))),
        AiDefaultOutcome::NotOwner => Err(ApiError::forbidden(
            "Only the owner can choose their personal default",
        )),
        AiDefaultOutcome::NotConnected => Err(ApiError::validation(
            "Reconnect this account before making it your default",
        )),
        AiDefaultOutcome::CustomEndpoint => Err(ApiError::validation(
            "Custom providers use an explicit connection selection on the agent.",
        )),
    }
}

/// One account the person may check, with its parsed metadata.
struct ReadableAccount {
    row: AiConnectionRow,
    provider: String,
    method: String,
    routing: Option<Value>,
}

impl ReadableAccount {
    fn connected(&self) -> bool {
        is_connected(&self.row, &self.provider, &self.method)
    }
}

/// Whether an account works, as far as is known.
pub(crate) fn is_connected(row: &AiConnectionRow, provider: &str, method: &str) -> bool {
    row.grant_status == "active"
        && row.enabled
        && row.status == "active"
        && row.health_status == "ok"
        && !needs_isolated_login(&row.config_json, provider, method)
}

/// A plan that somebody signed in to.
pub(crate) struct PlanAccount {
    pub(crate) row: AiConnectionRow,
    pub(crate) provider: String,
    pub(crate) is_connected: bool,
    /// Which secret it is, and its version. None when there is no good one.
    pub(crate) secret: Option<(Uuid, i64)>,
}

/// The plans that `person` may work with (TS `subscriptionAccounts`).
pub(crate) async fn plan_accounts(
    store: &Store,
    company_id: Uuid,
    person: &str,
) -> Result<Vec<PlanAccount>, ApiError> {
    let audiences = grant_audiences(store, company_id).await?;
    let mut accounts = Vec::new();
    for row in store.list_ai_connection_rows(company_id).await? {
        let audience = audiences.get(&row.grant_id).map_or(&[][..], Vec::as_slice);
        let subject = row.subject_user_id.as_deref();
        if !can_use(&row.grant_kind, subject, person, audience) {
            continue;
        }
        let Some((provider, method, routing)) = ai_metadata(&row.config_json) else {
            continue;
        };
        if method != "subscription" || !["openai", "anthropic", "xai"].contains(&provider.as_str())
        {
            continue;
        }
        let account = ReadableAccount {
            row,
            provider,
            method,
            routing,
        };
        let secret = account_secret(store, company_id, &account.row).await.ok();
        accounts.push(PlanAccount {
            is_connected: account.connected(),
            secret: secret.map(|secret| (secret.id, secret.version)),
            row: account.row,
            provider: account.provider,
        });
    }
    let id = |account: &PlanAccount| {
        let row = &account.row;
        (row.connection_id.clone(), row.grant_id.clone())
    };
    accounts.sort_by_key(id);
    Ok(accounts)
}

/// TS readableAccount: same visibility as the list.
async fn readable_account(
    store: &Store,
    company_id: Uuid,
    person: &str,
    connection_id: Uuid,
    grant_id: Option<Uuid>,
) -> Result<ReadableAccount, ApiError> {
    let missing = || ApiError::not_found("AI connection not found");
    let connection_id = connection_id.to_string();
    let grant_id = grant_id.map(|id| id.to_string());
    let audiences = grant_audiences(store, company_id).await?;
    let mut visible = store
        .list_ai_connection_rows(company_id)
        .await?
        .into_iter()
        .filter(|row| {
            row.connection_id == connection_id
                && grant_id.as_ref().is_none_or(|id| *id == row.grant_id)
                && can_use(
                    &row.grant_kind,
                    row.subject_user_id.as_deref(),
                    person,
                    audiences.get(&row.grant_id).map_or(&[], Vec::as_slice),
                )
        });
    let row = visible.next().ok_or_else(missing)?;
    if visible.next().is_some() {
        return Err(ApiError::validation(
            "Choose a credential grant for this account check",
        ));
    }
    let (provider, method, routing) = ai_metadata(&row.config_json).ok_or_else(missing)?;
    Ok(ReadableAccount {
        row,
        provider,
        method,
        routing,
    })
}

/// The answer for an account whose credential cannot be used.
fn reconnect_error(code: &str) -> ApiError {
    ApiError::detailed(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Reconnect this AI account",
        code,
        json!({}),
    )
}

/// The secret a grant names, if its owner matches the grant. Its
/// value and version share one row here, so one read is never torn by
/// a rotation (TS re-reads the version and retries). A match is not
/// enough to open it: see [`credential_refusal`].
pub(crate) async fn account_secret(
    store: &Store,
    company_id: Uuid,
    row: &AiConnectionRow,
) -> Result<SecretRow, ApiError> {
    let missing = || reconnect_error(CREDENTIAL_MISSING);
    let mismatch = || ApiError::forbidden("Credential ownership mismatch");
    let refs: Value = serde_json::from_str(&row.credential_refs_json).map_err(|_| missing())?;
    let secret_id = refs
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["configPath"] == AI_CREDENTIAL_PATH)
        .and_then(|r| r["secretId"].as_str())
        .and_then(canonical_uuid)
        .ok_or_else(missing)?;
    let secret = store
        .get_secret(secret_id)
        .await?
        .filter(|secret| secret.company_id == company_id && secret.deleted_at.is_none())
        .ok_or_else(missing)?;
    if row.grant_kind == "user" {
        let definition_id = secret
            .user_secret_definition_id
            .as_deref()
            .and_then(canonical_uuid)
            .filter(|_| {
                secret.scope == "user"
                    && secret.owner_user_id.is_some()
                    && secret.owner_user_id == row.subject_user_id
            })
            .ok_or_else(mismatch)?;
        let definition = store
            .get_user_secret_definition(company_id, definition_id)
            .await?;
        if !definition.is_some_and(|d| d.status == "active" && d.deleted_at.is_none()) {
            return Err(missing());
        }
    } else if secret.scope != "company" {
        return Err(mismatch());
    }
    Ok(secret)
}

/// Why this secret may not be opened for this connection, as an audit
/// code. A grant's reference is only a claim: other routes can store
/// any secret id of the company in one. The binding is what the save
/// wrote for this very connection (TS assertBindingContext and the
/// declaration check in resolveUserSecretValue).
pub(crate) async fn credential_refusal(
    store: &Store,
    company_id: Uuid,
    secret: &SecretRow,
    connection_id: &str,
) -> Result<Option<&'static str>, ApiError> {
    if secret.status != "active" {
        return Ok(Some("secret_inactive"));
    }
    let (sql, subject) = if secret.scope == "user" {
        (
            "SELECT COUNT(*) FROM user_secret_declarations \
             WHERE company_id = ? AND user_secret_definition_id = ? \
               AND target_type = 'tool_connection' AND target_id = ? AND config_path = ?",
            secret.user_secret_definition_id.clone().unwrap_or_default(),
        )
    } else {
        (
            "SELECT COUNT(*) FROM company_secret_bindings \
             WHERE company_id = ? AND secret_id = ? \
               AND target_type = 'tool_connection' AND target_id = ? AND config_path = ?",
            secret.id.to_string(),
        )
    };
    let company = company_id.to_string();
    let binds = [
        company.as_str(),
        &subject,
        connection_id,
        AI_CREDENTIAL_PATH,
    ];
    let bound = count_matches(store, sql, &binds).await?;
    Ok((!bound).then_some(BINDING_MISSING))
}

/// Who opens a credential, for the list of who did.
pub(crate) struct Opener {
    pub(crate) kind: &'static str,
    pub(crate) id: String,
    pub(crate) run: Option<Uuid>,
}

pub(crate) fn opener_of(actor: &Actor, person: &str) -> Opener {
    let (kind, id, _, run) = audit_actor(actor, person);
    Opener { kind, id, run }
}

/// Open the account's credential. Once its secret is known, success,
/// refusal and decrypt failure each leave an audit event; a failed
/// audit write does not fail the read (as in TS).
pub(crate) async fn open_credential(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    person: &str,
    row: &AiConnectionRow,
) -> Result<String, ApiError> {
    let who = opener_of(actor, person);
    let provider = global_provider(&state.config);
    let opened = open_for(&state.store, provider, &who, company_id, person, row);
    Ok(opened.await?.0)
}

/// The same for a run. Tells also which secret it is, and its version.
pub(crate) async fn open_for(
    store: &Store,
    provider: SecretResult<Arc<dyn SecretProvider>>,
    who: &Opener,
    company_id: Uuid,
    person: &str,
    row: &AiConnectionRow,
) -> Result<(String, (Uuid, i64)), ApiError> {
    let secret = account_secret(store, company_id, row).await?;
    let which = (secret.id, secret.version);
    let personal = secret.scope == "user";
    let refusal = credential_refusal(store, company_id, &secret, &row.connection_id).await?;
    let opened = match refusal {
        Some(BINDING_MISSING) => Err((BINDING_MISSING, reconnect_error(BINDING_MISSING))),
        Some(code) => Err((code, reconnect_error(CREDENTIAL_MISSING))),
        None => provider
            .and_then(|provider| provider.decrypt(&company_id.to_string(), &secret.ciphertext))
            .map_err(|err| ("provider_error", ApiError::internal(err.to_string()))),
    };
    let event = NewSecretAccessEvent {
        company_id,
        secret_id: Some(secret.id),
        user_secret_definition_id: secret.user_secret_definition_id,
        secret_scope: secret.scope,
        version: Some(secret.version),
        provider: secret.provider,
        responsible_user_id: Some(person.to_owned()),
        credential_subject_type: personal.then(|| "user".to_owned()),
        credential_subject_id: secret.owner_user_id.clone(),
        credential_owner_user_id: secret.owner_user_id,
        actor_type: who.kind.to_owned(),
        actor_id: Some(who.id.clone()),
        consumer_type: "tool_connection".to_owned(),
        consumer_id: row.connection_id.clone(),
        config_path: Some(AI_CREDENTIAL_PATH.to_owned()),
        issue_id: None,
        heartbeat_run_id: who.run,
        plugin_id: None,
        outcome: if opened.is_ok() { "success" } else { "failure" }.to_owned(),
        error_code: opened.as_ref().err().map(|(code, _)| (*code).to_owned()),
    };
    record_secret_access_event(store, event).await;
    opened.map(|value| (value, which)).map_err(|(_, err)| err)
}

/// Shared front half of both checks: guard, ids, account.
async fn checked_account(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    connection_id: &str,
    query: &HashMap<String, String>,
) -> Result<(String, ReadableAccount), ApiError> {
    let principal = ai_guard(&state.store, actor, company_id, false).await?;
    let invalid = || ApiError::validation("Invalid connection or grant ID");
    let connection_id = canonical_uuid(connection_id).ok_or_else(invalid)?;
    let grant_id = query
        .get("grantId")
        .map(|raw| canonical_uuid(raw).ok_or_else(invalid))
        .transpose()?;
    let account = readable_account(
        &state.store,
        company_id,
        &principal.person,
        connection_id,
        grant_id,
    )
    .await?;
    Ok((principal.person, account))
}

fn stamp_account(mut body: Value, account: &ReadableAccount) -> Value {
    body["connectionId"] = json!(account.row.connection_id);
    body["grantId"] = json!(account.row.grant_id);
    body
}

/// GET …/ai-connections/:connectionId/usage: the provider's own
/// usage limits. Provider failures are a status in the body.
async fn ai_connection_usage(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id, connection_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let company_id = company_path_uuid(&company_id)?;
    let (person, account) =
        checked_account(&state, &actor, company_id, &connection_id, &query).await?;
    let seen = if !account.connected() {
        probe::usage_disconnected()
    } else if !supports_usage(&account.provider, &account.method) {
        probe::usage_unsupported()
    } else {
        let credential = open_credential(&state, &actor, company_id, &person, &account.row).await?;
        probe::probe_usage(&state.ai_account_reader, &account.provider, &credential).await
    };
    let mut body = stamp_account(seen, &account);
    body["provider"] = json!(account.provider);
    body["method"] = json!(account.method);
    if let Some(routing) = account.routing {
        body["routing"] = routing;
    }
    Ok(no_store_json(StatusCode::OK, body))
}

/// GET …/ai-connections/:connectionId/identity: which account or
/// workspace the sign-in belongs to.
async fn ai_connection_identity(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id, connection_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let company_id = company_path_uuid(&company_id)?;
    let (person, account) =
        checked_account(&state, &actor, company_id, &connection_id, &query).await?;
    let supported = matches!(account.provider.as_str(), "anthropic" | "openai")
        && account.method == "subscription"
        && account.routing.is_none();
    let seen = if !account.connected() {
        probe::identity_disconnected()
    } else if !supported {
        // Never open a credential just to report this limit.
        probe::identity_unsupported()
    } else {
        let credential = open_credential(&state, &actor, company_id, &person, &account.row).await?;
        probe::probe_identity(&state.ai_account_reader, &account.provider, &credential).await
    };
    Ok(no_store_json(StatusCode::OK, stamp_account(seen, &account)))
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{companyId}/ai-connections",
            get(list_ai_connections).post(create_ai_connection),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/{connectionId}/active-runs",
            get(list_ai_active_runs),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/default",
            put(set_default_ai_connection),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/{connectionId}/usage",
            get(ai_connection_usage),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/{connectionId}/identity",
            get(ai_connection_identity),
        )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    const AT: &str = "2026-06-01T12:00:00.000Z";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-ai-connections-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    fn assert_forbidden(err: &ApiError, expected: &str) {
        assert!(
            matches!(err, ApiError::Forbidden(message) if message == expected),
            "{err}"
        );
    }

    async fn local_router() -> (Router, AppState) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    fn board_request(method: Method, uri: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        if status == StatusCode::OK {
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn seed_member(state: &AppState, company_id: Uuid, user_id: &str, role: &str) {
        sqlx::query(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, 'active', ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company_id.to_string())
        .bind(user_id)
        .bind(role)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("membership");
    }

    async fn seed_ai_connection(
        state: &AppState,
        company_id: Uuid,
        grant_kind: &str,
        subject: Option<&str>,
        grant_status: &str,
    ) -> (Uuid, Uuid) {
        let app_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_applications (id, company_id, application_key, name, type, status, metadata, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'mcp_http', 'active', '{}', ?, ?)",
        )
        .bind(app_id.to_string())
        .bind(company_id.to_string())
        .bind(format!("app-gallery:x-{}", Uuid::now_v7()))
        .bind(format!("AI App {app_id}"))
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("application");
        let connection_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, connection_purpose, transport, auth_kind, credential_policy, status, enabled, health_status, config, created_at, updated_at) \
             VALUES (?, ?, ?, 'Acct', ?, 'ai', 'runtime_auth', 'api_key', 'per_user', 'active', 1, 'ok', ?, ?, ?)",
        )
        .bind(connection_id.to_string())
        .bind(company_id.to_string())
        .bind(app_id.to_string())
        .bind(format!("ai-{connection_id}"))
        .bind(json!({ "ai": { "provider": "openai", "method": "api_key" } }).to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("connection");
        let grant_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, subject_user_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(grant_id.to_string())
        .bind(company_id.to_string())
        .bind(connection_id.to_string())
        .bind(grant_kind)
        .bind(subject)
        .bind(grant_status)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("grant");
        (connection_id, grant_id)
    }

    pub(crate) fn session_board(user_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    #[tokio::test]
    async fn ai_guard_matrix_board_and_agent() {
        let store = paperclip_db::Store::connect_memory().await.expect("memory");
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let viewer = store
            .create_user("Vera", "vera@example.com", None)
            .await
            .expect("viewer user");
        let owner = store
            .create_user("Omar", "omar@example.com", None)
            .await
            .expect("owner user");
        let outsider = store
            .create_user("Ola", "ola@example.com", None)
            .await
            .expect("outsider user");
        seed_member(
            &AppState::new(store.clone(), local_config()),
            company.id,
            &viewer.id.to_string(),
            "viewer",
        )
        .await;
        seed_member(
            &AppState::new(store.clone(), local_config()),
            company.id,
            &owner.id.to_string(),
            "owner",
        )
        .await;

        // Board actor whose snapshot claims membership but the DB
        // row is absent/stale: guard membership deny (read+configure).
        let stale = session_board(outsider.id, company.id);
        let err = ai_guard(&store, &stale, company.id, false)
            .await
            .expect_err("stale board denied");
        assert_forbidden(&err, MEMBERSHIP_MSG);

        // Viewer: read allowed (not manager), configure denied.
        let viewer_actor = session_board(viewer.id, company.id);
        let read = ai_guard(&store, &viewer_actor, company.id, false)
            .await
            .expect("viewer read");
        assert!(read.viewer && !read.manager);
        let err = ai_guard(&store, &viewer_actor, company.id, true)
            .await
            .expect_err("viewer configure denied");
        assert_forbidden(&err, MEMBERSHIP_MSG);

        // Owner role is a manager (role-default grant, D53).
        let owner_actor = session_board(owner.id, company.id);
        let principal = ai_guard(&store, &owner_actor, company.id, true)
            .await
            .expect("owner configure");
        assert!(principal.manager && !principal.viewer);

        // Agent actor: D1 responsible, dual membership, then ok.
        let agent = store
            .create_agent(
                company.id,
                "Worker",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        let mk_agent = |responsible: &str| Actor::Agent {
            agent_id: agent.id,
            company_id: company.id,
            responsible_user_id: responsible.to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let err = ai_guard(&store, &mk_agent("unknown"), company.id, false)
            .await
            .expect_err("D1 responsible denied");
        assert_forbidden(&err, "Connection management requires a responsible user");
        let err = ai_guard(&store, &mk_agent(&owner.id.to_string()), company.id, false)
            .await
            .expect_err("dual membership required");
        assert_forbidden(
            &err,
            "Connection management requires active agent and responsible-user memberships",
        );
        sqlx::query(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'agent', ?, 'active', 'member', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company.id.to_string())
        .bind(agent.id.to_string())
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("agent membership");
        // Membership is not enough: the agent needs its own grant,
        // for reads too, and a scoped one does not count.
        let owned = mk_agent(&owner.id.to_string());
        let agent_id = agent.id.to_string();
        for scope in [None, Some(json!({ "connectionId": "x" }))] {
            if let Some(scope) = scope {
                grant(&store, company.id, "agent", &agent_id, Some(scope)).await;
            }
            let err = ai_guard(&store, &owned, company.id, false)
                .await
                .expect_err("agent grant required");
            assert_forbidden(&err, "Missing permission: tools:manage_connections.");
        }
        grant(&store, company.id, "agent", &agent_id, None).await;
        // The agent's grant never lifts its person: a viewer's
        // agent reads but does not manage.
        let read = ai_guard(&store, &mk_agent(&viewer.id.to_string()), company.id, false)
            .await
            .expect("viewer agent read");
        assert!(read.viewer && !read.manager);
        // Nor does a plain member's agent manage.
        let member = store
            .create_user("Mo", "mo@example.com", None)
            .await
            .expect("member user");
        seed_member(
            &AppState::new(store.clone(), local_config()),
            company.id,
            &member.id.to_string(),
            "operator",
        )
        .await;
        let read = ai_guard(&store, &mk_agent(&member.id.to_string()), company.id, false)
            .await
            .expect("member agent read");
        assert!(!read.viewer && !read.manager);
        let principal = ai_guard(&store, &owned, company.id, true)
            .await
            .expect("agent dual ok");
        assert!(principal.manager);
        assert_eq!(principal.person, owner.id.to_string());
    }

    #[tokio::test]
    async fn ai_list_shapes_and_active_runs() {
        let (router, state) = local_router().await;
        let company = state
            .store
            .create_company("Acme", "ACM")
            .await
            .expect("company");
        let (own_conn, own_grant) =
            seed_ai_connection(&state, company.id, "user", Some("local-board"), "active").await;
        seed_ai_connection(&state, company.id, "user", Some("someone-else"), "active").await;
        let (org_conn, _org_grant) =
            seed_ai_connection(&state, company.id, "organization", None, "active").await;
        let (rev_conn, _rev_grant) =
            seed_ai_connection(&state, company.id, "user", Some("local-board"), "revoked").await;

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/ai-connections", company.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["currentUserId"], json!("local-board"));
        assert_eq!(body["pools"], json!([]));
        assert_eq!(body["canManageConnections"], json!(true));
        let connections = body["connections"].as_array().expect("connections");
        assert_eq!(connections.len(), 3, "{connections:?}");
        let by_id: std::collections::HashMap<&str, &Value> = connections
            .iter()
            .map(|c| (c["id"].as_str().expect("id"), c))
            .collect();
        let own = by_id[own_conn.to_string().as_str()];
        assert_eq!(own["provider"], json!("openai"));
        assert_eq!(own["ownership"], json!("personal"));
        assert_eq!(own["status"], json!("connected"));
        assert_eq!(own["isDefault"], json!(false));
        assert_eq!(own["canSetDefault"], json!(true));
        assert_eq!(own["grantId"], json!(own_grant.to_string()));
        assert_eq!(own["ownerName"], json!("You"));
        let org = by_id[org_conn.to_string().as_str()];
        assert_eq!(org["ownership"], json!("shared"));
        assert_eq!(org["canSetDefault"], json!(false));
        assert_eq!(
            by_id[rev_conn.to_string().as_str()]["status"],
            json!("revoked")
        );

        // Bad agentId -> 422 exact wording.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/ai-connections?agentId=nope", company.id),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Active runs: snapshot-linked queued run listed; the
        // revoked connection still lists its runs (visibility is
        // credential-based, not status-based) — use own_conn.
        let agent = state
            .store
            .create_agent(
                company.id,
                "Runner",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        let run_id = Uuid::now_v7();
        // Only the first matches: the others are finished, or on
        // another connection.
        for (id, status, connection) in [
            (run_id, "queued", own_conn),
            (Uuid::now_v7(), "succeeded", own_conn),
            (Uuid::now_v7(), "running", org_conn),
        ] {
            sqlx::query(
                "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, status, context_snapshot, created_at, updated_at) \
                 VALUES (?, ?, ?, 'company', ?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company.id.to_string())
            .bind(agent.id.to_string())
            .bind(status)
            .bind(json!({ "aiConnection": { "connectionId": connection.to_string() } }).to_string())
            .bind(AT)
            .bind(AT)
            .execute(state.store.pool())
            .await
            .expect("run row");
        }
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!(
                    "/api/companies/{}/ai-connections/{}/active-runs",
                    company.id, own_conn
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("runs").len(), 1);
        assert_eq!(body[0]["id"], json!(run_id.to_string()));
        assert_eq!(body[0]["agentName"], json!("Runner"));
        assert_eq!(body[0]["status"], json!("queued"));

        // Invisible connection -> 404; bad uuid -> 422.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!(
                    "/api/companies/{}/ai-connections/{}/active-runs",
                    company.id,
                    Uuid::now_v7()
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!(
                    "/api/companies/{}/ai-connections/nope/active-runs",
                    company.id
                ),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    async fn limit_audience(state: &AppState, company_id: Uuid, grant_id: Uuid, user_id: &str) {
        sqlx::query(
            "INSERT INTO connection_grant_members \
             (id, company_id, grant_id, subject_type, subject_id, created_at) \
             VALUES (?, ?, ?, 'user', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company_id.to_string())
        .bind(grant_id.to_string())
        .bind(user_id)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("grant member");
    }

    async fn set_config(state: &AppState, connection_id: Uuid, config: Value) {
        sqlx::query("UPDATE tool_connections SET config = ? WHERE id = ?")
            .bind(config.to_string())
            .bind(connection_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("config");
    }

    async fn grant(
        store: &Store,
        company_id: Uuid,
        principal_type: &str,
        principal_id: &str,
        scope: Option<Value>,
    ) {
        store
            .set_principal_grants(
                company_id,
                principal_type,
                principal_id,
                &[(MANAGER_PERMISSION.to_owned(), scope)],
                None,
            )
            .await
            .expect("grant");
    }

    #[tokio::test]
    async fn ai_guard_manager_authority() {
        let (_router, state) = local_router().await;
        let store = &state.store;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let scoped = json!({ "connectionId": "x" });
        // (role, grant, instance admin) -> manager
        let cases: [(&str, Option<Option<Value>>, bool, bool); 9] = [
            ("operator", None, false, false),
            ("operator", Some(None), false, true),
            ("operator", Some(Some(json!({}))), false, true),
            ("operator", Some(Some(scoped.clone())), false, false),
            ("admin", None, false, true),
            ("admin", Some(Some(scoped)), false, false),
            ("viewer", Some(None), false, false),
            ("viewer", None, true, false),
            ("operator", None, true, true),
        ];
        for (n, (role, scope, instance_admin, expected)) in cases.into_iter().enumerate() {
            let user = store
                .create_user("U", &format!("u{n}@example.com"), None)
                .await
                .expect("user");
            let user_id = user.id.to_string();
            seed_member(&state, company.id, &user_id, role).await;
            if let Some(scope) = scope {
                grant(store, company.id, "user", &user_id, scope).await;
            }
            let mut actor = session_board(user.id, company.id);
            if let Actor::Board {
                instance_admin: flag,
                ..
            } = &mut actor
            {
                *flag = instance_admin;
            }
            let principal = ai_guard(store, &actor, company.id, false)
                .await
                .expect("member read");
            assert_eq!(principal.manager, expected, "case {n} ({role})");
        }
    }

    /// Losing membership, being paused, or running at low trust
    /// each close the agent path; agents never get `canSetDefault`.
    #[tokio::test]
    async fn ai_agent_authority_is_revocable() {
        let (_router, state) = local_router().await;
        let store = &state.store;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let owner = store
            .create_user("Omar", "omar@example.com", None)
            .await
            .expect("owner");
        let owner_id = owner.id.to_string();
        seed_member(&state, company.id, &owner_id, "owner").await;
        seed_ai_connection(&state, company.id, "user", Some(&owner_id), "active").await;
        let agent = store
            .create_agent(
                company.id,
                "Worker",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        let agent_id = agent.id.to_string();
        sqlx::query(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'agent', ?, 'active', 'member', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company.id.to_string())
        .bind(&agent_id)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("agent membership");
        grant(store, company.id, "agent", &agent_id, None).await;
        let actor = || Actor::Agent {
            agent_id: agent.id,
            company_id: company.id,
            responsible_user_id: owner_id.clone(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let response = list_ai_connections(
            State(state.clone()),
            actor(),
            Path(company.id.to_string()),
            Query(HashMap::new()),
        )
        .await
        .expect("agent list");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["currentUserId"], json!(owner_id));
        assert_eq!(body["connections"].as_array().map(Vec::len), Some(1));
        assert!(body["connections"][0].get("canSetDefault").is_none());

        const AGENT: &str = "UPDATE agents SET status = ?, permissions = ? WHERE id = ?";
        const MEMBER: &str = "UPDATE company_memberships SET status = ? WHERE principal_id = ?";
        let low = json!({ "trustPreset": "low_trust_review" }).to_string();
        for (status, permissions, expected) in [
            ("paused", "{}", "Agent is not active"),
            (
                "idle",
                low.as_str(),
                "low_trust_review agents cannot use company-wide or privileged connections:read APIs by default.",
            ),
        ] {
            sqlx::query(AGENT)
                .bind(status)
                .bind(permissions)
                .bind(&agent_id)
                .execute(store.pool())
                .await
                .expect("agent update");
            let err = ai_guard(store, &actor(), company.id, false)
                .await
                .expect_err("agent refused");
            assert_forbidden(&err, expected);
        }
        sqlx::query(AGENT)
            .bind("idle")
            .bind("{}")
            .bind(&agent_id)
            .execute(store.pool())
            .await
            .expect("agent restore");
        ai_guard(store, &actor(), company.id, false)
            .await
            .expect("restored agent reads");
        for principal in [&agent_id, &owner_id] {
            for (status, allowed) in [("suspended", false), ("active", true)] {
                sqlx::query(MEMBER)
                    .bind(status)
                    .bind(principal)
                    .execute(store.pool())
                    .await
                    .expect("membership update");
                let outcome = ai_guard(store, &actor(), company.id, false).await;
                assert_eq!(outcome.is_ok(), allowed, "{principal} {status}");
            }
        }
    }

    /// A shared account limited to named people must stay hidden
    /// from everyone else on BOTH routes, and so must an account
    /// whose stored metadata does not parse.
    #[tokio::test]
    async fn ai_active_runs_visibility_matches_list() {
        let (router, state) = local_router().await;
        let company = state
            .store
            .create_company("Acme", "ACM")
            .await
            .expect("company");
        let (hidden, hidden_grant) =
            seed_ai_connection(&state, company.id, "organization", None, "active").await;
        limit_audience(&state, company.id, hidden_grant, "someone-else").await;
        let (shared, shared_grant) =
            seed_ai_connection(&state, company.id, "organization", None, "active").await;
        limit_audience(&state, company.id, shared_grant, LOCAL_BOARD).await;
        let (broken, _) =
            seed_ai_connection(&state, company.id, "user", Some(LOCAL_BOARD), "active").await;
        set_config(
            &state,
            broken,
            json!({ "ai": { "provider": "openai", "method": "api_key", "extra": 1 } }),
        )
        .await;

        let base = format!("/api/companies/{}/ai-connections", company.id);
        let (status, body) = send(router.clone(), board_request(Method::GET, &base)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<&str> = body["connections"]
            .as_array()
            .expect("connections")
            .iter()
            .map(|c| c["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, [shared.to_string()]);

        for (id, expected) in [
            (shared, StatusCode::OK),
            (hidden, StatusCode::NOT_FOUND),
            (broken, StatusCode::NOT_FOUND),
        ] {
            let uri = format!("{base}/{id}/active-runs");
            let (status, body) = send(router.clone(), board_request(Method::GET, &uri)).await;
            assert_eq!(status, expected, "{body}");
        }
    }

    #[tokio::test]
    async fn ai_list_owner_names_defaults_and_routing() {
        let (_router, state) = local_router().await;
        let store = &state.store;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let member = store
            .create_user("Mia", "mia@example.com", None)
            .await
            .expect("member");
        let outsider = store
            .create_user("Ola", "ola@example.com", None)
            .await
            .expect("outsider");
        let member_id = member.id.to_string();
        let outsider_id = outsider.id.to_string();
        seed_member(&state, company.id, &member_id, "member").await;
        let (conn, grant) =
            seed_ai_connection(&state, company.id, "user", Some(&member_id), "active").await;
        seed_ai_connection(&state, company.id, "user", Some(&outsider_id), "active").await;
        store
            .set_ai_provider_default(company.id, &member_id, "openai", &grant.to_string())
            .await
            .expect("default");
        set_config(
            &state,
            conn,
            json!({ "ai": { "provider": "openai", "method": "api_key", "routing": {
                "kind": "gateway", "protocol": "chat", "baseUrl": " https://ai.example.com/v1 "
            } } }),
        )
        .await;

        let mine = visible_accounts(store, company.id, &member_id)
            .await
            .expect("member accounts");
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0]["ownerName"], "Mia");
        assert_eq!(mine[0]["companyId"], json!(company.id.to_string()));
        assert_eq!(mine[0]["isDefault"], true);
        // Defaults and trimming applied by the schema.
        assert_eq!(
            mine[0]["routing"],
            json!({ "kind": "gateway", "protocol": "chat", "auth": "bearer",
                    "baseUrl": "https://ai.example.com/v1", "models": [] })
        );
        // The stored name of a person outside the company stays private.
        let theirs = visible_accounts(store, company.id, &outsider_id)
            .await
            .expect("outsider accounts");
        assert_eq!(theirs[0]["ownerName"], "You");
    }

    #[test]
    fn ai_routing_rules() {
        let ok = [
            json!({ "kind": "openrouter", "protocol": "chat" }),
            json!({ "kind": "bedrock", "protocol": "bedrock", "region": "us-gov-west-1" }),
            json!({ "kind": "local", "protocol": "responses", "baseUrl": "http://[::1]:11434", "auth": "none" }),
            json!({ "kind": "gateway", "protocol": "messages", "baseUrl": "https://a.example", "auth": "api_key",
                    "models": [{ "id": "m", "label": "M" }] }),
        ];
        for route in ok {
            assert!(ai_routing(&route).is_some(), "{route}");
        }
        let bad = [
            json!(null),
            json!({ "kind": "openrouter", "protocol": "chat", "extra": 1 }),
            json!({ "kind": "openrouter", "protocol": "chat", "baseUrl": "https://a.example" }),
            json!({ "kind": "openrouter", "protocol": "chat", "region": "us-east-1" }),
            json!({ "kind": "bedrock", "protocol": "bedrock" }),
            json!({ "kind": "bedrock", "protocol": "bedrock", "region": "US-east-1" }),
            json!({ "kind": "gateway", "protocol": "chat" }),
            json!({ "kind": "gateway", "protocol": "chat", "baseUrl": "http://a.example" }),
            json!({ "kind": "gateway", "protocol": "chat", "baseUrl": "https://u:p@a.example" }),
            json!({ "kind": "gateway", "protocol": "chat", "baseUrl": "https://a.example?k=1" }),
            json!({ "kind": "gateway", "protocol": "chat", "baseUrl": "https://a.example", "auth": "api_key" }),
            json!({ "kind": "local", "protocol": "chat", "baseUrl": "https://a.example" }),
            json!({ "kind": "openrouter", "protocol": "chat", "models": [{ "id": " " }] }),
        ];
        for route in bad {
            assert!(ai_routing(&route).is_none(), "{route}");
        }
    }

    // -- POST create (S3) -----------------------------------------

    use crate::services::ai_api_key::{AiKeyFailure, AiKeyVerifier, VerifyFuture};
    use std::sync::{Arc, Mutex};

    /// Records every (provider, key) it is asked about.
    pub(crate) struct FakeVerifier {
        pub(crate) outcome: Result<(), AiKeyFailure>,
        pub(crate) seen: Mutex<Vec<(String, String)>>,
    }

    impl AiKeyVerifier for FakeVerifier {
        fn verify(self: Arc<Self>, provider: String, key: String) -> VerifyFuture {
            self.seen.lock().expect("seen").push((provider, key));
            let outcome = self.outcome;
            Box::pin(async move { outcome })
        }
    }

    pub(crate) async fn create_state(
        outcome: Result<(), AiKeyFailure>,
    ) -> (AppState, Arc<FakeVerifier>, Uuid) {
        let (_router, mut state) = local_router().await;
        let fake = Arc::new(FakeVerifier {
            outcome,
            seen: Mutex::default(),
        });
        state.ai_key_verifier = fake.clone();
        let company = state
            .store
            .create_company("Acme", "ACM")
            .await
            .expect("company");
        (state, fake, company.id)
    }

    /// Have every key be a good one.
    pub(crate) fn accept_all(state: &mut AppState) {
        state.ai_key_verifier = Arc::new(FakeVerifier {
            outcome: Ok(()),
            seen: Mutex::default(),
        });
    }

    pub(crate) async fn person(
        state: &AppState,
        company_id: Uuid,
        email: &str,
        role: &str,
    ) -> Uuid {
        let user = state
            .store
            .create_user("P", email, None)
            .await
            .expect("user");
        seed_member(state, company_id, &user.id.to_string(), role).await;
        user.id
    }

    pub(crate) async fn post(
        state: &AppState,
        actor: Actor,
        company_id: Uuid,
        body: Value,
    ) -> Result<Value, ApiError> {
        let response = create_ai_connection(
            State(state.clone()),
            actor,
            Path(company_id.to_string()),
            Json(body),
        )
        .await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        Ok(serde_json::from_slice(&bytes).expect("json"))
    }

    /// An account for the whole company.
    pub(crate) fn shared(key: &str) -> Value {
        with(personal(key), "ownership", json!("shared"))
    }

    fn personal(key: &str) -> Value {
        json!({ "provider": "openai", "method": "api_key", "name": " Mine ",
                "ownership": "personal", "apiKey": key })
    }

    fn with(mut body: Value, field: &str, value: Value) -> Value {
        body[field] = value;
        body
    }

    async fn count(state: &AppState, table: &'static str) -> i64 {
        let sql = match table {
            "secrets" => "SELECT COUNT(*) FROM company_secrets",
            "connections" => "SELECT COUNT(*) FROM tool_connections",
            "definitions" => "SELECT COUNT(*) FROM user_secret_definitions",
            "applications" => "SELECT COUNT(*) FROM tool_applications",
            "installs" => "SELECT COUNT(*) FROM tool_connection_installs",
            other => panic!("unknown table {other}"),
        };
        sqlx::query_scalar(sql)
            .fetch_one(state.store.pool())
            .await
            .expect("count")
    }

    pub(crate) async fn stored_key(
        state: &AppState,
        company_id: Uuid,
        grant_id: &str,
    ) -> (String, String) {
        let refs: String =
            sqlx::query_scalar("SELECT credential_secret_refs FROM connection_grants WHERE id = ?")
                .bind(grant_id)
                .fetch_one(state.store.pool())
                .await
                .expect("refs");
        let refs: Value = serde_json::from_str(&refs).expect("refs json");
        let secret_id = refs[0]["secretId"].as_str().expect("secret id").to_owned();
        let secret = state
            .store
            .get_secret(Uuid::parse_str(&secret_id).expect("uuid"))
            .await
            .expect("secret")
            .expect("secret row");
        let plain = global_provider(&state.config)
            .expect("provider")
            .decrypt(&company_id.to_string(), &secret.ciphertext)
            .expect("decrypt");
        (secret_id, plain)
    }

    #[tokio::test]
    async fn ai_create_personal_then_reconnect_rotates_its_own_slot() {
        let (state, fake, company_id) = create_state(Ok(())).await;
        let user = person(&state, company_id, "a@example.com", "operator").await;
        let actor = || session_board(user, company_id);
        let saved = post(&state, actor(), company_id, personal(" key-one "))
            .await
            .expect("created");
        let connection_id = saved["connectionId"].as_str().expect("id").to_owned();
        let grant_id = saved["grantId"].as_str().expect("grant").to_owned();
        assert_eq!(
            *fake.seen.lock().expect("seen"),
            [("openai".to_owned(), "key-one".to_owned())]
        );
        let (secret_id, plain) = stored_key(&state, company_id, &grant_id).await;
        assert_eq!(plain, "key-one");

        let accounts = visible_accounts(&state.store, company_id, &user.to_string())
            .await
            .expect("accounts");
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["id"], json!(connection_id));
        assert_eq!(accounts[0]["name"], "Mine");
        assert_eq!(accounts[0]["status"], "connected");
        assert_eq!(accounts[0]["ownership"], "personal");
        assert_eq!(accounts[0]["isDefault"], true);

        // A second account keeps the first default.
        post(&state, actor(), company_id, personal("key-two"))
            .await
            .expect("second");
        let defaults = state
            .store
            .list_ai_provider_defaults(company_id, &user.to_string())
            .await
            .expect("defaults");
        assert_eq!(defaults, [("openai".to_owned(), grant_id.clone())]);
        assert_eq!(count(&state, "applications").await, 1);

        // Reconnect: same connection, grant and secret, new value.
        let secrets = count(&state, "secrets").await;
        let again = with(personal("key-three"), "connectionId", json!(connection_id));
        let reconnected = post(&state, actor(), company_id, again.clone())
            .await
            .expect("reconnected");
        assert_eq!(reconnected, saved);
        assert_eq!(count(&state, "secrets").await, secrets);
        assert_eq!(
            stored_key(&state, company_id, &grant_id).await,
            (secret_id, "key-three".to_owned())
        );

        // Neither another person nor a manager may take it over.
        let owner = person(&state, company_id, "o@example.com", "owner").await;
        let err = post(
            &state,
            session_board(owner, company_id),
            company_id,
            again.clone(),
        )
        .await
        .expect_err("not the owner");
        assert_forbidden(
            &err,
            "Only the account owner can reconnect this AI connection",
        );
        // Provider, routing and ownership are fixed.
        for body in [
            with(again.clone(), "provider", json!("xai")),
            with(again.clone(), "ownership", json!("shared")),
            with(
                again.clone(),
                "routing",
                json!({ "kind": "gateway", "protocol": "chat", "baseUrl": "https://a.example" }),
            ),
        ] {
            let err = post(&state, actor(), company_id, body)
                .await
                .expect_err("immutable");
            assert!(matches!(err, ApiError::Validation(_)), "{err}");
        }
        let actions: Vec<String> = state
            .store
            .list_activity(
                company_id,
                &paperclip_db::resource_visibility::ReadScope::System,
                50,
            )
            .await
            .expect("activity")
            .iter()
            .filter_map(|row| row["action"].as_str().map(str::to_owned))
            .filter(|action| action.starts_with("ai_connection."))
            .collect();
        assert_eq!(actions.len(), 3, "{actions:?}");
    }

    /// A credential the grant only adopted (its slot belongs to
    /// something else) keeps its value; a reconnect gets a private
    /// slot, and a slot changed behind our back is refused.
    #[tokio::test]
    async fn ai_reconnect_never_overwrites_an_adopted_secret() {
        let (state, _fake, company_id) = create_state(Ok(())).await;
        let user = person(&state, company_id, "a@example.com", "owner").await;
        let actor = || session_board(user, company_id);
        let saved = post(&state, actor(), company_id, personal("legacy"))
            .await
            .expect("saved");
        let grant_id = saved["grantId"].as_str().expect("grant");
        let (adopted, _) = stored_key(&state, company_id, grant_id).await;
        let old_refs: String =
            sqlx::query_scalar("SELECT credential_secret_refs FROM connection_grants WHERE id = ?")
                .bind(grant_id)
                .fetch_one(state.store.pool())
                .await
                .expect("refs");
        sqlx::query("UPDATE user_secret_definitions SET key = 'legacy_slot'")
            .execute(state.store.pool())
            .await
            .expect("adopt");
        let again = with(
            personal("fresh"),
            "connectionId",
            saved["connectionId"].clone(),
        );
        post(&state, actor(), company_id, again.clone())
            .await
            .expect("reconnected");
        let (private, plain) = stored_key(&state, company_id, grant_id).await;
        assert_ne!(private, adopted);
        assert_eq!(plain, "fresh");
        sqlx::query("UPDATE connection_grants SET credential_secret_refs = ? WHERE id = ?")
            .bind(&old_refs)
            .bind(grant_id)
            .execute(state.store.pool())
            .await
            .expect("point back");
        assert_eq!(
            stored_key(&state, company_id, grant_id).await,
            (adopted, "legacy".to_owned())
        );
        sqlx::query(
            "UPDATE user_secret_definitions SET created_by_user_id = 'other' \
             WHERE key <> 'legacy_slot'",
        )
        .execute(state.store.pool())
        .await
        .expect("tamper");
        let err = post(&state, actor(), company_id, again)
            .await
            .expect_err("tampered slot");
        assert!(matches!(err, ApiError::Conflict(_)), "{err}");
    }

    #[tokio::test]
    async fn ai_create_shared_and_targets_follow_authority() {
        let (state, _fake, company_id) = create_state(Ok(())).await;
        let owner = person(&state, company_id, "o@example.com", "owner").await;
        let member = person(&state, company_id, "m@example.com", "member").await;
        let viewer = person(&state, company_id, "v@example.com", "viewer").await;
        let shared = with(personal("k"), "ownership", json!("shared"));
        let all = with(personal("k"), "allAgents", json!(true));
        let manager_only = "A connection manager must authorize company-shared access";
        for body in [&shared, &all] {
            let err = post(
                &state,
                session_board(member, company_id),
                company_id,
                body.clone(),
            )
            .await
            .expect_err("member refused");
            assert_forbidden(&err, manager_only);
        }
        let err = post(
            &state,
            session_board(viewer, company_id),
            company_id,
            personal("k"),
        )
        .await
        .expect_err("viewer refused");
        assert_forbidden(&err, MEMBERSHIP_MSG);
        // Members may target agents (house role default); the save
        // itself refuses a foreign agent.
        let foreign = with(personal("k"), "agentIds", json!([Uuid::now_v7()]));
        let err = post(
            &state,
            session_board(member, company_id),
            company_id,
            foreign,
        )
        .await
        .expect_err("foreign agent");
        assert_forbidden(&err, "Agent does not belong to this company");
        for table in ["secrets", "connections", "definitions", "applications"] {
            assert_eq!(count(&state, table).await, 0, "{table}");
        }

        let saved = post(
            &state,
            session_board(owner, company_id),
            company_id,
            with(shared, "allAgents", json!(true)),
        )
        .await
        .expect("shared");
        assert_eq!(count(&state, "installs").await, 1);
        let bound: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM company_secret_bindings \
             WHERE target_type = 'tool_connection' AND target_id = ?",
        )
        .bind(saved["connectionId"].as_str())
        .fetch_one(state.store.pool())
        .await
        .expect("bindings");
        assert_eq!(bound, 1);
        // Shared accounts never become someone's personal default.
        let seen = visible_accounts(&state.store, company_id, &member.to_string())
            .await
            .expect("accounts");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["isDefault"], false);
    }

    /// A scoped board key reaches none of these routes; above all it
    /// cannot replace the key of an account its owner created.
    #[tokio::test]
    async fn ai_restricted_board_key_is_refused() {
        let (state, fake, company_id) = create_state(Ok(())).await;
        let owner = person(&state, company_id, "o@example.com", "owner").await;
        let shared = with(personal("good"), "ownership", json!("shared"));
        let saved = post(
            &state,
            session_board(owner, company_id),
            company_id,
            shared.clone(),
        )
        .await
        .expect("shared");
        let mut key = session_board(owner, company_id);
        if let Actor::Board { restricted_key, .. } = &mut key {
            *restricted_key = true;
        }
        let takeover = with(shared, "connectionId", saved["connectionId"].clone());
        for body in [personal("evil"), takeover] {
            let err = post(&state, key.clone(), company_id, body)
                .await
                .expect_err("scoped key");
            assert_forbidden(&err, SCOPED_KEY_MSG);
        }
        let err = ai_guard(&state.store, &key, company_id, false)
            .await
            .expect_err("reads too");
        assert_forbidden(&err, SCOPED_KEY_MSG);
        let grant_id = saved["grantId"].as_str().expect("grant");
        assert_eq!(stored_key(&state, company_id, grant_id).await.1, "good");
        assert_eq!(fake.seen.lock().expect("seen").len(), 1);
    }

    /// Accepts the key, but changes the database while "waiting".
    struct SqlVerifier(Store, &'static str);

    impl AiKeyVerifier for SqlVerifier {
        fn verify(self: Arc<Self>, _provider: String, _key: String) -> VerifyFuture {
            Box::pin(async move {
                sqlx::query(self.1)
                    .execute(self.0.pool())
                    .await
                    .expect("change");
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn ai_create_rechecks_after_the_provider_answers() {
        let (mut state, _fake, company_id) = create_state(Ok(())).await;
        let user = person(&state, company_id, "a@example.com", "owner").await;
        let actor = || session_board(user, company_id);
        let saved = post(&state, actor(), company_id, personal("old"))
            .await
            .expect("saved");
        let again = with(
            personal("new"),
            "connectionId",
            saved["connectionId"].clone(),
        );
        let grant_id = saved["grantId"].as_str().expect("grant");
        // Changed by someone else since this attempt started.
        state.ai_key_verifier = Arc::new(SqlVerifier(
            state.store.clone(),
            "UPDATE connection_grants SET updated_at = '2999-01-01T00:00:00.000Z'",
        ));
        let err = post(&state, actor(), company_id, again.clone())
            .await
            .expect_err("changed");
        assert!(err.to_string().contains("Start reconnect again"), "{err}");
        // Made a viewer meanwhile.
        state.ai_key_verifier = Arc::new(SqlVerifier(
            state.store.clone(),
            "UPDATE company_memberships SET membership_role = 'viewer'",
        ));
        let err = post(&state, actor(), company_id, again)
            .await
            .expect_err("demoted");
        assert_forbidden(&err, MEMBERSHIP_MSG);
        assert_eq!(stored_key(&state, company_id, grant_id).await.1, "old");
    }

    /// The installs are written last, so failing them proves that
    /// everything before them is rolled back.
    #[tokio::test]
    async fn ai_create_is_all_or_nothing() {
        let (state, _fake, company_id) = create_state(Ok(())).await;
        let owner = person(&state, company_id, "o@example.com", "owner").await;
        sqlx::query(
            "CREATE TRIGGER no_installs BEFORE INSERT ON tool_connection_installs \
             BEGIN SELECT RAISE(ABORT, 'refused by test'); END",
        )
        .execute(state.store.pool())
        .await
        .expect("trigger");
        post(
            &state,
            session_board(owner, company_id),
            company_id,
            with(personal("k"), "allAgents", json!(true)),
        )
        .await
        .expect_err("install fails");
        for table in ["secrets", "connections", "definitions", "applications"] {
            assert_eq!(count(&state, table).await, 0, "{table}");
        }
        let defaults = state
            .store
            .list_ai_provider_defaults(company_id, &owner.to_string())
            .await
            .expect("defaults");
        assert!(defaults.is_empty());
    }

    #[tokio::test]
    async fn ai_create_saves_nothing_the_provider_did_not_accept() {
        let (state, fake, company_id) = create_state(Err(AiKeyFailure::Rejected)).await;
        let user = person(&state, company_id, "a@example.com", "owner").await;
        let actor = || session_board(user, company_id);
        let code = |err: ApiError| match err {
            ApiError::Detailed { code, .. } => code,
            other => panic!("expected a coded error, got {other}"),
        };
        let err = post(&state, actor(), company_id, personal("bad"))
            .await
            .expect_err("rejected");
        assert_eq!(code(err), "ai_connection_api_key_rejected");
        for (key, expected) in [
            ("ghp_x", "COPILOT_AUTH_REQUIRED"),
            ("github_pat_x", "copilot_environment_required"),
        ] {
            let body = with(personal(key), "provider", json!("github"));
            let err = post(&state, actor(), company_id, body)
                .await
                .expect_err("copilot");
            assert_eq!(code(err), expected);
        }
        assert_eq!(count(&state, "secrets").await, 0);
        assert_eq!(fake.seen.lock().expect("seen").len(), 1);

        // A custom endpoint is saved without contacting anyone.
        let gateway = with(
            personal("gateway-key"),
            "routing",
            json!({ "kind": "gateway", "protocol": "chat", "baseUrl": "https://a.example/v1" }),
        );
        let saved = post(&state, actor(), company_id, gateway)
            .await
            .expect("gateway");
        assert_eq!(fake.seen.lock().expect("seen").len(), 1);
        let grant_id = saved["grantId"].as_str().expect("grant");
        assert_eq!(
            stored_key(&state, company_id, grant_id).await.1,
            "gateway-key"
        );
        let accounts = visible_accounts(&state.store, company_id, &user.to_string())
            .await
            .expect("accounts");
        assert_eq!(accounts[0]["routing"]["baseUrl"], "https://a.example/v1");
        assert_eq!(accounts[0]["isDefault"], false);
        // No authentication: no secret at all.
        let secrets = count(&state, "secrets").await;
        let open = json!({ "provider": "openai", "method": "api_key", "name": "Local",
            "ownership": "personal", "routing": { "kind": "local", "protocol": "chat",
            "baseUrl": "http://localhost:11434/v1", "auth": "none" } });
        post(&state, actor(), company_id, open)
            .await
            .expect("local");
        assert_eq!(count(&state, "secrets").await, secrets);
    }

    #[test]
    fn ai_create_body_rules() {
        assert!(parse_create(&personal("k")).is_ok());
        let base = || personal("k");
        for bad in [
            json!([]),
            with(base(), "extra", json!(1)),
            with(base(), "provider", json!("mistral")),
            with(base(), "name", json!("  ")),
            with(base(), "name", json!("x".repeat(161))),
            with(base(), "apiKey", json!(null)),
            with(base(), "apiKey", json!(" ")),
            with(base(), "loginSessionId", json!("s")),
            with(base(), "connectionId", json!("nope")),
            with(base(), "agentIds", json!(["nope"])),
            with(base(), "allAgents", json!("yes")),
            with(base(), "method", json!("subscription")),
            with(
                base(),
                "routing",
                json!({ "kind": "bedrock", "protocol": "bedrock", "region": "us-east-1" }),
            ),
            with(
                base(),
                "routing",
                json!({ "kind": "gateway", "protocol": "messages", "baseUrl": "https://a.example" }),
            ),
            with(
                base(),
                "routing",
                json!({ "kind": "local", "protocol": "chat", "baseUrl": "http://localhost", "auth": "none" }),
            ),
        ] {
            assert!(parse_create(&bad).is_err(), "{bad}");
        }
    }

    /// Agents connect only their person's own account, with their
    /// own profile permission, from a run that owns open work.
    #[tokio::test]
    async fn ai_agent_create_is_bounded() {
        let (state, fake, company_id) = create_state(Ok(())).await;
        let store = &state.store;
        let owner = person(&state, company_id, "o@example.com", "owner").await;
        let owner_id = owner.to_string();
        let agent = store
            .create_agent(
                company_id,
                "Worker",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        let agent_id = agent.id.to_string();
        sqlx::query(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'agent', ?, 'active', 'member', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company_id.to_string())
        .bind(&agent_id)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("agent membership");
        let issue = store
            .create_issue(
                company_id,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Connect".to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: Some(agent.id),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        let run_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, responsible_user_id, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, '{}', ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(company_id.to_string())
        .bind(&agent_id)
        .bind(issue.id.to_string())
        .bind(&owner_id)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("run");
        let actor = || Actor::Agent {
            agent_id: agent.id,
            company_id,
            responsible_user_id: owner_id.clone(),
            run_id: Some(run_id),
            relayed_human_user_id: None,
        };
        grant(store, company_id, "agent", &agent_id, None).await;
        let err = post(&state, actor(), company_id, personal("k"))
            .await
            .expect_err("profile permission");
        assert_forbidden(&err, "Missing permission: tools:manage_profiles.");
        store
            .set_principal_grants(
                company_id,
                "agent",
                &agent_id,
                &[
                    (MANAGER_PERMISSION.to_owned(), None),
                    (PROFILE_PERMISSION.to_owned(), None),
                ],
                None,
            )
            .await
            .expect("grants");
        for body in [
            with(personal("k"), "ownership", json!("shared")),
            with(personal("k"), "allAgents", json!(true)),
            with(personal("k"), "agentIds", json!([agent.id])),
        ] {
            let err = post(&state, actor(), company_id, body)
                .await
                .expect_err("agent sharing");
            assert_forbidden(
                &err,
                "Agents can only connect a personal account for their responsible user",
            );
        }
        let err = post(
            &state,
            actor(),
            company_id,
            with(personal("k"), "createdByUserId", json!("someone")),
        )
        .await
        .expect_err("claimed identity");
        assert_forbidden(&err, "Management identity is derived from authentication");

        const MODE: &str = "UPDATE issues SET work_mode = ? WHERE id = ?";
        const POLICY: &str = "UPDATE issues SET execution_policy = ? WHERE id = ?";
        const STATUS: &str = "UPDATE issues SET status = ? WHERE id = ?";
        let low =
            json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } }).to_string();
        for (sql, bad, good, expected) in [
            (
                MODE,
                "planning",
                Some("standard"),
                "Connection changes are unavailable in Ask and Plan modes",
            ),
            (
                STATUS,
                "done",
                Some("todo"),
                "Run no longer owns an eligible task",
            ),
            (
                POLICY,
                low.as_str(),
                None,
                "low_trust_review agents cannot use company-wide or privileged connections:configure APIs by default.",
            ),
        ] {
            sqlx::query(sql)
                .bind(bad)
                .bind(issue.id.to_string())
                .execute(store.pool())
                .await
                .expect("issue change");
            let err = post(&state, actor(), company_id, personal("k"))
                .await
                .expect_err(expected);
            assert_forbidden(&err, expected);
            sqlx::query(sql)
                .bind(good)
                .bind(issue.id.to_string())
                .execute(store.pool())
                .await
                .expect("issue restore");
        }
        const SNAPSHOT: &str = "UPDATE heartbeat_runs SET context_snapshot = ? WHERE id = ?";
        const PERSON: &str = "UPDATE heartbeat_runs SET responsible_user_id = ? WHERE id = ?";
        const RUN_STATUS: &str = "UPDATE heartbeat_runs SET status = ? WHERE id = ?";
        // The run's own issue wins over a stale snapshot, so the last
        // restore below leaves one naming an issue that is gone.
        let stale = json!({ "issueId": Uuid::now_v7() }).to_string();
        for (sql, bad, good, expected) in [
            (
                RUN_STATUS,
                "succeeded",
                "running",
                "Run no longer owns an eligible task",
            ),
            (
                PERSON,
                "someone",
                owner_id.as_str(),
                "Run responsible-user authority has changed",
            ),
            (
                SNAPSHOT,
                r#"{"paperclipSkillTest":true}"#,
                stale.as_str(),
                "Skill tests cannot administer connections",
            ),
        ] {
            for (value, refused) in [(bad, true), (good, false)] {
                sqlx::query(sql)
                    .bind(value)
                    .bind(run_id.to_string())
                    .execute(store.pool())
                    .await
                    .expect("run change");
                if refused {
                    let err = post(&state, actor(), company_id, personal("k"))
                        .await
                        .expect_err(expected);
                    assert_forbidden(&err, expected);
                    let err = choose(&state, actor(), company_id, &json!("x"))
                        .await
                        .expect_err(expected);
                    assert_forbidden(&err, expected);
                }
            }
        }
        assert!(fake.seen.lock().expect("seen").is_empty());
        let saved = post(&state, actor(), company_id, personal("k"))
            .await
            .expect("agent connects its person's account");
        // It may reconnect that account until an agent runs on it.
        let again = with(
            personal("k2"),
            "connectionId",
            saved["connectionId"].clone(),
        );
        post(&state, actor(), company_id, again.clone())
            .await
            .expect("unused account");
        choose(&state, actor(), company_id, &saved["grantId"])
            .await
            .expect("unused default");
        sqlx::query(
            "INSERT INTO tool_connection_installs \
             (id, company_id, connection_id, target_type, target_id, created_at) \
             VALUES (?, ?, ?, 'company', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company_id.to_string())
        .bind(saved["connectionId"].as_str())
        .bind(company_id.to_string())
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("install");
        let err = post(&state, actor(), company_id, again)
            .await
            .expect_err("account in use");
        assert_forbidden(
            &err,
            "Agents cannot reconnect an account that agents already use",
        );
        let err = choose(&state, actor(), company_id, &saved["grantId"])
            .await
            .expect_err("default in use");
        assert_forbidden(
            &err,
            "Agents cannot choose an account that agents already use",
        );
        choose(
            &state,
            session_board(owner, company_id),
            company_id,
            &saved["grantId"],
        )
        .await
        .expect("its person may");
        let accounts = visible_accounts(store, company_id, &owner_id)
            .await
            .expect("accounts");
        assert_eq!(accounts[0]["ownerUserId"], json!(owner_id));
    }

    // -- PUT default, GET usage/identity (S4) ---------------------

    use crate::services::ai_account_probe::{AiAccountReader, ProbeFuture, ProbeRequest};

    /// Answers every read with one body and records the requests.
    struct FakeReader {
        body: Value,
        seen: Mutex<Vec<(String, String)>>,
    }

    impl AiAccountReader for FakeReader {
        fn read(self: Arc<Self>, request: ProbeRequest) -> ProbeFuture {
            self.seen
                .lock()
                .expect("seen")
                .push((request.url.to_owned(), request.headers[0].1.clone()));
            let body = self.body.as_object().cloned().expect("object");
            Box::pin(async move { Ok(body) })
        }
    }

    async fn check(
        state: &AppState,
        actor: Actor,
        company_id: Uuid,
        connection_id: &str,
        what: &str,
    ) -> Result<Value, ApiError> {
        let path = Path((company_id.to_string(), connection_id.to_owned()));
        let query = Query(HashMap::new());
        let state = State(state.clone());
        let response = if what == "usage" {
            ai_connection_usage(state, actor, path, query).await?
        } else {
            ai_connection_identity(state, actor, path, query).await?
        };
        assert_eq!(response.headers()["cache-control"], "no-store");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        Ok(serde_json::from_slice(&bytes).expect("json"))
    }

    async fn choose(
        state: &AppState,
        actor: Actor,
        company_id: Uuid,
        grant_id: &Value,
    ) -> Result<Response, ApiError> {
        set_default_ai_connection(
            State(state.clone()),
            actor,
            Path(company_id.to_string()),
            Json(json!({ "grantId": grant_id })),
        )
        .await
    }

    #[tokio::test]
    async fn ai_default_is_the_owners_choice() {
        let (state, _fake, company_id) = create_state(Ok(())).await;
        let user = person(&state, company_id, "a@example.com", "member").await;
        let owner = person(&state, company_id, "o@example.com", "owner").await;
        let actor = || session_board(user, company_id);
        post(&state, actor(), company_id, personal("one"))
            .await
            .expect("first");
        let second = post(&state, actor(), company_id, personal("two"))
            .await
            .expect("second");
        let grant = &second["grantId"];
        choose(&state, actor(), company_id, grant)
            .await
            .expect("changed");
        let defaults = state
            .store
            .list_ai_provider_defaults(company_id, &user.to_string())
            .await
            .expect("defaults");
        assert_eq!(
            defaults,
            [("openai".to_owned(), grant.as_str().expect("id").to_owned())]
        );
        let not_owner = "Only the owner can choose their personal default";
        let err = choose(&state, session_board(owner, company_id), company_id, grant)
            .await
            .expect_err("someone else");
        assert_forbidden(&err, not_owner);
        let shared = post(
            &state,
            session_board(owner, company_id),
            company_id,
            with(personal("s"), "ownership", json!("shared")),
        )
        .await
        .expect("shared");
        let err = choose(
            &state,
            session_board(owner, company_id),
            company_id,
            &shared["grantId"],
        )
        .await
        .expect_err("shared account");
        assert_forbidden(&err, not_owner);
        let routed = with(
            personal("g"),
            "routing",
            json!({ "kind": "gateway", "protocol": "chat", "baseUrl": "https://a.example" }),
        );
        let routed = post(&state, actor(), company_id, routed)
            .await
            .expect("routed");
        for grant_id in [&routed["grantId"], &json!("nope")] {
            let err = choose(&state, actor(), company_id, grant_id)
                .await
                .expect_err("not eligible");
            assert!(matches!(err, ApiError::Validation(_)), "{err}");
        }
        sqlx::query("UPDATE tool_connections SET health_status = 'error'")
            .execute(state.store.pool())
            .await
            .expect("break");
        let err = choose(&state, actor(), company_id, grant)
            .await
            .expect_err("broken account");
        assert!(matches!(err, ApiError::Validation(_)), "{err}");
        let changes = state
            .store
            .list_activity(
                company_id,
                &paperclip_db::resource_visibility::ReadScope::System,
                50,
            )
            .await
            .expect("activity")
            .iter()
            .filter(|row| row["action"] == "ai_connection.default_changed")
            .count();
        assert_eq!(changes, 1);
    }

    #[tokio::test]
    async fn ai_checks_open_only_the_right_credential() {
        let (mut state, _fake, company_id) = create_state(Ok(())).await;
        let reader = Arc::new(FakeReader {
            body: json!({ "data": { "limit": 10, "limit_remaining": 4 } }),
            seen: Mutex::default(),
        });
        state.ai_account_reader = reader.clone();
        let user = person(&state, company_id, "a@example.com", "member").await;
        let other = person(&state, company_id, "b@example.com", "owner").await;
        let actor = || session_board(user, company_id);
        let saved = post(
            &state,
            actor(),
            company_id,
            with(personal("router-key"), "provider", json!("openrouter")),
        )
        .await
        .expect("saved");
        let id = saved["connectionId"].as_str().expect("id").to_owned();
        let seen = check(&state, actor(), company_id, &id, "usage")
            .await
            .expect("usage");
        assert_eq!(seen["status"], "ok");
        assert_eq!(seen["connectionId"], saved["connectionId"]);
        assert_eq!(seen["grantId"], saved["grantId"]);
        assert_eq!(seen["provider"], "openrouter");
        assert_eq!(seen["limits"][0]["used"], 6);
        assert!(!seen.to_string().contains("router-key"));
        assert_eq!(
            *reader.seen.lock().expect("seen"),
            [(
                "https://openrouter.ai/api/v1/key".to_owned(),
                "Bearer router-key".to_owned()
            )]
        );
        let audits = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM secret_access_events WHERE consumer_id = ? \
                 AND outcome = 'success' AND responsible_user_id = ?",
            )
            .bind(&id)
            .bind(user.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("audits")
        };
        assert_eq!(audits().await, 1);

        // Unsupported here: answered without opening the credential.
        let seen = check(&state, actor(), company_id, &id, "identity")
            .await
            .expect("identity");
        assert_eq!(seen["errorCode"], "unsupported");
        assert_eq!(audits().await, 1);
        // Another person's account does not exist for them, an
        // owner included.
        for what in ["usage", "identity"] {
            let err = check(
                &state,
                session_board(other, company_id),
                company_id,
                &id,
                what,
            )
            .await
            .expect_err("hidden");
            assert!(matches!(err, ApiError::NotFound(_)), "{err}");
            let err = check(&state, actor(), company_id, "nope", what)
                .await
                .expect_err("bad id");
            assert!(matches!(err, ApiError::Validation(_)), "{err}");
        }
        // A grant pointing at someone else's secret is refused.
        sqlx::query("UPDATE company_secrets SET owner_user_id = ?")
            .bind(other.to_string())
            .execute(state.store.pool())
            .await
            .expect("steal");
        let err = check(&state, actor(), company_id, &id, "usage")
            .await
            .expect_err("mismatch");
        assert_forbidden(&err, "Credential ownership mismatch");
        sqlx::query("UPDATE tool_connections SET enabled = 0")
            .execute(state.store.pool())
            .await
            .expect("disable");
        let seen = check(&state, actor(), company_id, &id, "usage")
            .await
            .expect("disabled");
        assert_eq!(seen["errorCode"], "connection_unavailable");
        assert_eq!(reader.seen.lock().expect("seen").len(), 1);
    }

    fn usage_reader() -> Arc<FakeReader> {
        Arc::new(FakeReader {
            body: json!({ "data": { "limit": 10, "limit_remaining": 4 },
                          "account": { "email": "a@b.co" } }),
            seen: Mutex::default(),
        })
    }

    async fn run_sql(state: &AppState, sql: &'static str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for value in binds {
            query = query.bind((*value).to_owned());
        }
        query.execute(state.store.pool()).await.expect(sql);
    }

    async fn failed_audits(state: &AppState) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT error_code FROM secret_access_events WHERE outcome = 'failure' \
             ORDER BY error_code",
        )
        .fetch_all(state.store.pool())
        .await
        .expect("audits")
    }

    fn refused_code(err: ApiError) -> String {
        match err {
            ApiError::Detailed { status, code, .. } => {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                code
            }
            other => panic!("expected a coded error, got {other}"),
        }
    }

    /// Another route can store any secret id of the company in a
    /// grant. Only the binding the save wrote opens a credential.
    #[tokio::test]
    async fn ai_checks_never_open_an_unbound_secret() {
        let (mut state, _fake, company_id) = create_state(Ok(())).await;
        let reader = usage_reader();
        state.ai_account_reader = reader.clone();
        let owner = person(&state, company_id, "o@example.com", "owner").await;
        let member = person(&state, company_id, "m@example.com", "member").await;
        let router = |key| with(personal(key), "provider", json!("openrouter"));
        let shared = |key| with(router(key), "ownership", json!("shared"));
        let post_as = |user, body| post(&state, session_board(user, company_id), company_id, body);
        let theirs = post_as(owner, shared("their-key")).await.expect("theirs");
        let mine = post_as(member, router("my-key")).await.expect("mine");
        let own = post_as(owner, shared("own-key")).await.expect("own");
        // The member's account now also claims the other account's key.
        run_sql(
            &state,
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, provider_tenant, \
               credential_secret_refs, status, is_default, created_at, updated_at) \
             SELECT ?, company_id, ?, 'organization', provider_tenant, credential_secret_refs, \
               'active', 0, created_at, updated_at FROM connection_grants WHERE id = ?",
            &[
                &Uuid::now_v7().to_string(),
                mine["connectionId"].as_str().expect("id"),
                theirs["grantId"].as_str().expect("id"),
            ],
        )
        .await;
        let id = |saved: &Value| saved["connectionId"].as_str().expect("id").to_owned();
        let usage = |user, id: String| {
            let state = state.clone();
            async move {
                check(
                    &state,
                    session_board(user, company_id),
                    company_id,
                    &id,
                    "usage",
                )
                .await
            }
        };
        // Two usable grants: the caller has to say which one.
        let err = usage(member, id(&mine)).await.expect_err("ambiguous");
        assert!(matches!(err, ApiError::Validation(_)), "{err}");
        let err = usage(owner, id(&mine)).await.expect_err("unbound");
        assert_eq!(refused_code(err), "binding_missing");
        assert!(reader.seen.lock().expect("seen").is_empty());
        // The account the key belongs to still opens it, for members too.
        usage(member, id(&theirs)).await.expect("bound");
        assert_eq!(reader.seen.lock().expect("seen")[0].1, "Bearer their-key");

        // A personal credential needs its declaration the same way.
        run_sql(
            &state,
            "DELETE FROM connection_grants WHERE connection_id = ? AND kind = 'organization'",
            &[&id(&mine)],
        )
        .await;
        usage(member, id(&mine)).await.expect("declared");
        run_sql(
            &state,
            "DELETE FROM user_secret_declarations WHERE target_id = ?",
            &[&id(&mine)],
        )
        .await;
        let err = usage(member, id(&mine)).await.expect_err("undeclared");
        assert_eq!(refused_code(err), "binding_missing");

        // Limited to named people, the account is gone for the rest.
        run_sql(
            &state,
            "INSERT INTO connection_grant_members \
               (id, company_id, grant_id, subject_type, subject_id, created_at) \
             VALUES (?, ?, ?, 'user', ?, ?)",
            &[
                &Uuid::now_v7().to_string(),
                &company_id.to_string(),
                own["grantId"].as_str().expect("id"),
                &owner.to_string(),
                AT,
            ],
        )
        .await;
        let err = usage(member, id(&own)).await.expect_err("not in audience");
        assert!(matches!(err, ApiError::NotFound(_)), "{err}");
        usage(owner, id(&own)).await.expect("in audience");

        run_sql(
            &state,
            "UPDATE company_secrets SET status = 'disabled'",
            &[],
        )
        .await;
        let err = usage(owner, id(&own)).await.expect_err("inactive");
        assert_eq!(refused_code(err), "ai_connection_credential_missing");
        run_sql(
            &state,
            "UPDATE company_secrets SET status = 'active', ciphertext = 'broken'",
            &[],
        )
        .await;
        let err = usage(owner, id(&own)).await.expect_err("unreadable");
        assert!(matches!(err, ApiError::Internal(_)), "{err}");
        assert_eq!(reader.seen.lock().expect("seen").len(), 3);
        assert_eq!(
            failed_audits(&state).await,
            [
                "binding_missing",
                "binding_missing",
                "provider_error",
                "secret_inactive"
            ]
        );
    }

    #[tokio::test]
    async fn ai_identity_and_default_check_the_caller() {
        let (mut state, _fake, company_id) = create_state(Ok(())).await;
        let reader = usage_reader();
        state.ai_account_reader = reader.clone();
        let user = person(&state, company_id, "a@example.com", "member").await;
        let actor = || session_board(user, company_id);
        let saved = post(
            &state,
            actor(),
            company_id,
            with(personal("tok"), "provider", json!("anthropic")),
        )
        .await
        .expect("saved");
        run_sql(
            &state,
            "UPDATE tool_connections SET config = json_set(config, '$.ai.method', 'subscription')",
            &[],
        )
        .await;
        let id = saved["connectionId"].as_str().expect("id");
        let seen = check(&state, actor(), company_id, id, "identity")
            .await
            .expect("identity");
        assert_eq!(seen["accountLabel"], "a@b.co");
        assert_eq!(seen["grantId"], saved["grantId"]);
        assert_eq!(
            *reader.seen.lock().expect("seen"),
            [(
                "https://api.anthropic.com/api/oauth/profile".to_owned(),
                "Bearer tok".to_owned()
            )]
        );

        let mut key = actor();
        if let Actor::Board { restricted_key, .. } = &mut key {
            *restricted_key = true;
        }
        let err = choose(&state, key, company_id, &saved["grantId"])
            .await
            .expect_err("scoped key");
        assert_forbidden(&err, SCOPED_KEY_MSG);
        run_sql(
            &state,
            "UPDATE company_memberships SET membership_role = 'viewer'",
            &[],
        )
        .await;
        let err = choose(&state, actor(), company_id, &saved["grantId"])
            .await
            .expect_err("viewer");
        assert_forbidden(&err, MEMBERSHIP_MSG);
    }

    /// The generic connection routes must not become a way around the
    /// account's own reconnect.
    #[tokio::test]
    async fn ai_account_settings_change_only_through_reconnect() {
        use crate::routes_github_oauth::create_installation_handler;
        use crate::routes_tool_connections::{AI_RECONNECT_ONLY, update_tool_connection};
        use crate::routes_tool_gallery::connect_handler;
        use crate::routes_tool_onboarding::reconnect_handler;

        let (state, _fake, company_id) = create_state(Ok(())).await;
        let user = person(&state, company_id, "a@example.com", "owner").await;
        let actor = || session_board(user, company_id);
        let saved = post(&state, actor(), company_id, personal("k"))
            .await
            .expect("saved");
        let id = saved["connectionId"].as_str().expect("id").to_owned();
        let row = || async {
            sqlx::query_as::<_, (String, String, String, String)>(
                "SELECT name, config, credential_secret_refs, credential_policy \
                 FROM tool_connections WHERE id = ?",
            )
            .bind(&id)
            .fetch_one(state.store.pool())
            .await
            .expect("row")
        };
        let before = row().await;
        let patch = |body: Value| {
            update_tool_connection(State(state.clone()), actor(), Path(id.clone()), Json(body))
        };
        let other_policy = if before.3 == "shared" {
            "per_user"
        } else {
            "shared"
        };
        for body in [
            json!({ "config": { "ai": { "provider": "openrouter", "method": "api_key" } } }),
            json!({ "transportConfig": {} }),
            json!({ "credentialRefs": [] }),
            json!({ "credentialSecretRefs": [] }),
            json!({ "credentialPolicy": other_policy }),
        ] {
            let err = patch(body.clone()).await.expect_err("guarded");
            assert!(
                matches!(&err, ApiError::BadRequest(text) if text == AI_RECONNECT_ONLY),
                "{body}: {err}"
            );
        }
        let err = create_installation_handler(
            State(state.clone()),
            actor(),
            Path(id.clone()),
            Some(Json(json!({}))),
        )
        .await
        .expect_err("installation");
        assert!(matches!(err, ApiError::BadRequest(_)), "{err}");
        let takeover = json!({
            "link": "https://mcp.example/mcp",
            "reconnectConnectionId": id,
            "saveDraft": true,
            "configValues": { "ai": { "provider": "openrouter", "method": "api_key" } },
        });
        let err = connect_handler(
            State(state.clone()),
            actor(),
            axum::http::HeaderMap::new(),
            Path(company_id.to_string()),
            Some(Json(takeover)),
        )
        .await
        .expect_err("app connect");
        assert!(
            matches!(&err, ApiError::BadRequest(text) if text == AI_RECONNECT_ONLY),
            "{err}"
        );
        let err = reconnect_handler(
            State(state.clone()),
            actor(),
            Path(id.clone()),
            Some(Json(
                json!({ "credentialValues": { "credentials.api_key": "x" } }),
            )),
        )
        .await
        .expect_err("app reconnect");
        assert!(
            matches!(&err, ApiError::BadRequest(text) if text == AI_RECONNECT_ONLY),
            "{err}"
        );

        // Whatever a route forgets, the store still refuses.
        let store = &state.store;
        let connection = Uuid::parse_str(&id).expect("uuid");
        let grant_id = saved["grantId"].as_str().expect("grant");
        let config = paperclip_db::ToolConnectionPatch {
            config: Some("{}".to_owned()),
            ..Default::default()
        };
        let refused = [
            store
                .update_tool_connection(company_id, connection, &config)
                .await
                .err(),
            store
                .apply_connection_credential_bindings(company_id, connection, &[])
                .await
                .err(),
            store
                .set_connection_grant_credential_refs(company_id, grant_id, "[]", AT)
                .await
                .err(),
            store
                .complete_connection_grant(company_id, grant_id, "{}", "[]", None, AT)
                .await
                .err(),
            store
                .update_connection_grant_fields(
                    company_id,
                    grant_id,
                    Some("[]"),
                    None,
                    false,
                    None,
                    AT,
                )
                .await
                .err(),
            store
                .insert_connection_grant(
                    company_id,
                    connection,
                    "organization",
                    None,
                    None,
                    "{}",
                    "[]",
                    false,
                    None,
                    None,
                    AT,
                )
                .await
                .err(),
            store
                .stamp_connection_oauth_config(company_id, connection, "{}", "{}", AT)
                .await
                .err(),
            store
                .sync_secret_refs_for_target(company_id, "tool_connection", &id, &[], true)
                .await
                .err(),
            store
                .sync_user_secret_declarations_for_target(
                    company_id,
                    "tool_connection",
                    &id,
                    &[],
                    true,
                    None,
                )
                .await
                .err(),
        ];
        for (index, err) in refused.into_iter().enumerate() {
            assert!(
                matches!(err, Some(paperclip_db::StoreError::Conflict(_))),
                "{index}: {err:?}"
            );
        }
        assert_eq!(row().await, before);
        // Its name stays an ordinary setting.
        let _renamed = patch(json!({ "name": "Renamed", "credentialPolicy": before.3 }))
            .await
            .expect("rename");
        let after = row().await;
        assert_eq!(after.0, "Renamed");
        assert_eq!((after.1, after.2, after.3), (before.1, before.2, before.3));
    }
}
