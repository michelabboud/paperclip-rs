//! AI connections (W5-20): list, defaults, usage/identity
//! probes, active runs over purpose='ai' tool connections +
//! connection grants (migration 0108 defaults).
//!
//! S2 lands the guard subset, GET list and GET active-runs;
//! POST create (S3) and PUT default + probes (S4) follow in
//! this module. Frozen-absent (recorded in the plan):
//! connection-management per-row capability filter depth,
//! scoped-grant awareness, pools (W5-22), Copilot subprocess
//! probe, delivery notify, provider-limit release.
//!
//! Guard is the TS managementGuard + decide-leaf subset (plan
//! D53): company access -> responsible person -> active
//! membership (agents need their own AND the person's) -> for
//! agents: active, standard trust and their own unscoped
//! tools:manage_connections grant -> viewer configure deny.
//! manager = local board, or a non-viewer who is instance admin
//! or holds that permission by grant or owner/admin default.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{AiConnectionRow, Store};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::trust_preset::agent_has_standard_trust;

type HandlerResult = Result<Response, ApiError>;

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
const LOCAL_BOARD: &str = "local-board";
const MANAGER_PERMISSION: &str = "tools:manage_connections";

// aiProviderRoutingSchema limits (wire contract, not tunable).
const ROUTING_URL_MAX: usize = 2048;
const ROUTING_MODELS_MAX: usize = 200;
const ROUTING_MODEL_ID_MAX: usize = 256;
const ROUTING_MODEL_LABEL_MAX: usize = 160;

/// House path parse (routes_core precedent): bad uuid -> 404.
fn company_path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::resource_not_found())
}

/// Hyphenated UUIDs only, as zod accepts (`parse_str` alone also
/// takes simple, braced and URN forms).
fn canonical_uuid(raw: &str) -> Option<Uuid> {
    (raw.len() == uuid::fmt::Hyphenated::LENGTH)
        .then(|| Uuid::parse_str(raw).ok())
        .flatten()
}

/// Step-1 D1 no-person ids (blank / sentinels never name a person).
fn stampable(id: &str) -> bool {
    !(id.trim().is_empty() || id == "unknown" || id == LOCAL_BOARD)
}

/// Active membership role for a user principal (None = no active row).
async fn active_role(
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

/// TS decidePrincipalGrant for `tools:manage_connections`: an
/// explicit row decides alone, and the role default applies only
/// when there is none. A scoped row never grants here (house rule,
/// `assert_company_permission`), so it also cancels the default.
async fn holds_manager_permission(
    store: &Store,
    company_id: Uuid,
    principal_type: &str,
    principal_id: &str,
    role_default: bool,
) -> Result<bool, ApiError> {
    let grants = store
        .list_principal_grants(company_id, principal_type, principal_id)
        .await?;
    let mut scopes = grants
        .iter()
        .filter(|g| g["permissionKey"].as_str() == Some(MANAGER_PERMISSION))
        .map(|g| &g["scope"])
        .peekable();
    if scopes.peek().is_none() {
        return Ok(role_default);
    }
    Ok(scopes.any(|scope| scope.is_null() || scope.as_object().is_some_and(|o| o.is_empty())))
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
struct AiPrincipal {
    person: String,
    manager: bool,
    viewer: bool,
}

/// TS managementGuard subset for purpose='ai' (plan D53).
/// `configure` selects viewer denial; reads allow viewers.
async fn ai_guard(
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
fn ai_metadata(config_json: &str) -> Option<(String, String, Option<Value>)> {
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
fn can_use(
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

/// TS service.list: every AI account whose credential `person`
/// may use, sorted by (id, grantId). Both GET routes read through
/// this, so list and active-runs visibility cannot drift apart.
async fn visible_accounts(
    store: &Store,
    company_id: Uuid,
    person: &str,
) -> Result<Vec<Value>, ApiError> {
    use sqlx::Row as _;
    let rows = store.list_ai_connection_rows(company_id).await?;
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

fn no_store_json(status: StatusCode, body: Value) -> Response {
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

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{companyId}/ai-connections",
            get(list_ai_connections),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/{connectionId}/active-runs",
            get(list_ai_active_runs),
        )
}

#[cfg(test)]
mod tests {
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

    fn session_board(user_id: Uuid, company_id: Uuid) -> Actor {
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
}
