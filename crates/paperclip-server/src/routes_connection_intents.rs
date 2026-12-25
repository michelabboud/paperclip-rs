//! Connection intents + runtime tools (W3-27; plan
//! `docs/plans/parity/w3-27-connection-intents.md`): run-bound
//! runtime-tools surface (mounted outside the auth layer,
//! TS app.ts:642-645) plus the addressed-user board surface.
//!
//! Deferred loudly (plan D6/D7): aggregator provider-consent
//! machinery (via: routes, provider questions, yielded native
//! services) — aggregator targetService inputs receive the
//! verbatim TS denial errors without the consent flow;
//! `run_identity_contexts` persistence (identityContextId is
//! the run id); lazy OAuth refresh inside GitHub resolution
//! (D15 precedent); background delivery sweep (route-authored
//! tryDeliver only); channel/agentSetup card creators. The ai
//! ones are in `services/account_requests.rs` (P76).
//! S2 board deferrals: savedSetup chat-endpoint handoff, agentSetup
//! lifecycle recheck (settle-without-wake), satisfied-intent
//! expired-retirement sweep, policy decide() leg of
//! grantConnectionAgentTools, touchIssue stamp on phase
//! updates. S3: run-preparation mint wiring deferred — Rust
//! heartbeat has no AdapterRuntimeToolAccess channel to carry
//! the minted token/guidance to adapters (run_token env only);
//! `create_runtime_tools_token` stays ready for that substrate.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::agent_settings::SettingsChange;
use paperclip_db::{ToolApplicationRow, ToolConnectionRow};
use paperclip_domain::{Issue, IssueStatus};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_adapters::concrete;
use crate::routes_agent_instructions::{owner_of, require_host_right};
use crate::routes_agent_settings::settings_as_read;
use crate::routes_ai_connections::{catalog_entry, opener_of, visible_accounts};
use crate::routes_core::save_settings;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_privacy::note_change;
use crate::services::account_requests::{self, Managed};
use crate::services::agent_accounts::{Chosen, Named, SETTING};
use crate::services::authorization::issue_creator;
use crate::services::runtime_tools_token::{
    CONNECTION_INTENTS_SCOPE, GITHUB_CREDENTIALS_SCOPE, RuntimeToolsClaims,
    verify_runtime_tools_token,
};
use crate::services::setup_test::{self, Trial};

/// Runtime surface (R1-R5, S1b fills R1): unprefixed paths,
/// mounted outside `require_auth` (lib.rs app()).
pub fn runtime_routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/runtime-tools/github/credentials",
            post(github_credentials_handler),
        )
        .route("/mcp/runtime-tools", get(mcp_runtime_tools_get))
        .route("/mcp/runtime-tools", post(mcp_runtime_tools_post))
        .route(
            "/runtime-tools/connections/search",
            post(runtime_search_handler),
        )
        .route(
            "/runtime-tools/connections/request",
            post(runtime_request_handler),
        )
}

/// Board surface (R6-R9, S2): addressed-user card actions.
pub fn board_routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/connection-intents/{interactionId}/setup-options",
            get(setup_options_handler),
        )
        .route(
            "/api/connection-intents/{interactionId}/phase",
            post(phase_handler),
        )
        .route(
            "/api/agents/{id}/connection-intents/{interactionId}/adopt",
            post(adopt_handler),
        )
        .route(
            "/api/connection-intents/{interactionId}/complete",
            post(complete_handler),
        )
        .route(
            "/api/connection-intents/{interactionId}/decline",
            post(decline_handler),
        )
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn validation_error() -> ApiError {
    ApiError::bad_request("Validation error")
}

fn unprocessable(message: &str) -> ApiError {
    ApiError::validation(message.to_owned())
}

// ----------------------------------------------------------------
// Runtime-token guard (TS runtimeClaims, routes:22-31)
// ----------------------------------------------------------------

fn bearer_token(headers: &HeaderMap) -> String {
    let Some(raw) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return String::new();
    };
    bearer_token_from(raw.to_owned())
}

fn bearer_token_from(raw: String) -> String {
    // TS: raw.replace(/^Bearer\s+/i, "") — no match keeps raw.
    if raw.len() >= 6 && raw[..6].eq_ignore_ascii_case("bearer") {
        let rest = &raw[6..];
        if rest.starts_with(|c: char| c.is_whitespace()) {
            return rest.trim_start().to_owned();
        }
    }
    raw
}

fn runtime_claims(
    state: &AppState,
    headers: &HeaderMap,
    expected_scope: &str,
    missing_message: &str,
) -> Result<RuntimeToolsClaims, ApiError> {
    let token = bearer_token(headers);
    verify_runtime_tools_token(
        &token,
        state.runtime_tools_secret.as_deref(),
        &state.config.instance_id,
        expected_scope,
    )
    .ok_or_else(|| ApiError::unauthorized(missing_message.to_owned()))
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

// ----------------------------------------------------------------
// loadRunContext (TS services/connection-intents.ts:238-314,
// 'active' mode only)
// ----------------------------------------------------------------

/// The task that a run works on, and for whom.
pub(crate) struct RunContext {
    pub company_id: Uuid,
    pub run_id: Uuid,
    pub agent_id: Uuid,
    pub responsible_user_id: String,
    pub issue: Issue,
}

fn snapshot_issue_id(snapshot: Option<&str>) -> Option<String> {
    let value: Value = serde_json::from_str(snapshot?).ok()?;
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    text("issueId").or_else(|| text("taskId"))
}

async fn load_run_context(
    state: &AppState,
    claims: &RuntimeToolsClaims,
) -> Result<RunContext, ApiError> {
    let mismatch = || ApiError::forbidden("Runtime tool token does not match its heartbeat run");
    let company_id = Uuid::parse_str(&claims.company_id).map_err(|_| mismatch())?;
    let run_id = Uuid::parse_str(&claims.run_id).map_err(|_| mismatch())?;
    let run = state
        .store
        .get_run_context(company_id, run_id)
        .await?
        .ok_or_else(mismatch)?;
    if run.agent_id.to_string() != claims.sub
        || run.responsible_user_id.as_deref() != Some(claims.responsible_user_id.as_str())
    {
        return Err(mismatch());
    }
    if run.status != "running" {
        return Err(ApiError::forbidden(
            "Runtime tool token is no longer active",
        ));
    }
    let responsible_user_id = run.responsible_user_id.clone().ok_or_else(|| {
        ApiError::forbidden("This task needs a responsible user to connect a service")
    })?;
    task_of_run(&state.store, run_id, &run, responsible_user_id, false).await
}

/// The rest of it, which holds for any run. `is_local` says that the server has
/// one user, who does not sign in.
pub(crate) async fn task_of_run(
    store: &paperclip_db::Store,
    run_id: Uuid,
    run: &paperclip_db::RunContextRow,
    responsible_user_id: String,
    is_local: bool,
) -> Result<RunContext, ApiError> {
    let (company_id, agent_id) = (run.company_id, run.agent_id);
    let issue_raw = snapshot_issue_id(run.context_snapshot.as_deref())
        .or_else(|| run.issue_id.map(|id| id.to_string()))
        .ok_or_else(|| unprocessable("Connection requests require a task-bound heartbeat run"))?;
    let issue_id = Uuid::parse_str(&issue_raw)
        .map_err(|_| unprocessable("Connection requests require a task-bound heartbeat run"))?;
    let issue = store
        .get_issue(issue_id)
        .await
        .map_err(|_| ApiError::not_found("Runtime task or agent was not found"))?;
    let agent_ok = store
        .get_agent(agent_id)
        .await
        .is_ok_and(|agent| agent.company_id == company_id);
    if !agent_ok {
        return Err(ApiError::not_found("Runtime task or agent was not found"));
    }
    let membership = store
        .find_membership(company_id, "user", &responsible_user_id)
        .await?;
    let is_owner_here = is_local && responsible_user_id == "local-board";
    let authorized = is_owner_here
        || membership.is_some_and(|value| {
            value.get("status").and_then(Value::as_str) == Some("active")
                && value
                    .get("membershipRole")
                    .and_then(Value::as_str)
                    .is_some_and(|role| {
                        let normalized = crate::routes_access::normalize_human_role(role);
                        normalized != "viewer"
                    })
        });
    if !authorized {
        return Err(ApiError::forbidden(
            "Responsible user is no longer authorized for company write access",
        ));
    }
    if issue.assignee_agent_id != Some(agent_id) {
        return Err(ApiError::conflict(
            "The requesting agent no longer owns this task",
        ));
    }
    if matches!(issue.status, IssueStatus::Done | IssueStatus::Cancelled) {
        return Err(ApiError::conflict(
            "Connection requests cannot be created on a closed task",
        ));
    }
    Ok(RunContext {
        company_id,
        run_id,
        agent_id,
        responsible_user_id,
        issue,
    })
}

// ----------------------------------------------------------------
// Input validators (TS validators/connection-intent.ts strict)
// ----------------------------------------------------------------

fn strict_object(body: &Value) -> Result<&Map<String, Value>, ApiError> {
    body.as_object().ok_or_else(validation_error)
}

fn reject_unknown_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), ApiError> {
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(validation_error());
    }
    Ok(())
}

struct SearchInput {
    query: String,
    retry_provider_choice: bool,
}

fn parse_search_body(body: &Value) -> Result<SearchInput, ApiError> {
    let map = strict_object(body)?;
    reject_unknown_keys(map, &["query", "retryProviderChoice"])?;
    let query = match map.get("query") {
        None => String::new(),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > 4000 {
                return Err(validation_error());
            }
            trimmed.to_owned()
        }
        Some(_) => return Err(validation_error()),
    };
    let retry_provider_choice = match map.get("retryProviderChoice") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(validation_error()),
    };
    Ok(SearchInput {
        query,
        retry_provider_choice,
    })
}

struct RequestInput {
    service: String,
    connection_id: Option<Uuid>,
    tool_names: Option<Vec<String>>,
    selection_interaction_id: Option<Uuid>,
    target_service: Option<String>,
}

fn parse_request_body(body: &Value) -> Result<RequestInput, ApiError> {
    let map = strict_object(body)?;
    reject_unknown_keys(
        map,
        &[
            "service",
            "connectionId",
            "toolNames",
            "selectionInteractionId",
            "targetService",
        ],
    )?;
    let service = match map.get("service") {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 120 {
                return Err(validation_error());
            }
            trimmed.to_owned()
        }
        _ => return Err(validation_error()),
    };
    let opt_uuid = |key: &str| -> Result<Option<Uuid>, ApiError> {
        match map.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Uuid::parse_str(text)
                .map(Some)
                .map_err(|_| validation_error()),
            Some(_) => Err(validation_error()),
        }
    };
    let tool_names = match map.get("toolNames") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            if items.is_empty() || items.len() > 20 {
                return Err(validation_error());
            }
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                let Value::String(text) = item else {
                    return Err(validation_error());
                };
                let trimmed = text.trim();
                if trimmed.is_empty() || trimmed.chars().count() > 160 {
                    return Err(validation_error());
                }
                names.push(trimmed.to_owned());
            }
            if names.iter().collect::<HashSet<_>>().len() != names.len() {
                return Err(validation_error());
            }
            Some(names)
        }
        Some(_) => return Err(validation_error()),
    };
    let target_service = match map.get("targetService") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            let valid = !trimmed.is_empty()
                && trimmed.chars().count() <= 80
                && trimmed
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && trimmed
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
            if !valid {
                return Err(validation_error());
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err(validation_error()),
    };
    Ok(RequestInput {
        service,
        connection_id: opt_uuid("connectionId")?,
        tool_names,
        selection_interaction_id: opt_uuid("selectionInteractionId")?,
        target_service,
    })
}

// ----------------------------------------------------------------
// Connection search scoring (TS connection-search.ts port;
// NFKD mark-stripping approximated — no unicode-normalization
// dependency in the server crate, plan-documented)
// ----------------------------------------------------------------

const STOP_WORDS: &[&str] = &[
    "a",
    "an",
    "and",
    "are",
    "as",
    "at",
    "be",
    "by",
    "can",
    "connect",
    "connection",
    "connections",
    "do",
    "find",
    "for",
    "from",
    "get",
    "help",
    "i",
    "in",
    "is",
    "it",
    "me",
    "my",
    "need",
    "not",
    "of",
    "on",
    "or",
    "our",
    "please",
    "real",
    "service",
    "services",
    "so",
    "some",
    "that",
    "the",
    "their",
    "them",
    "there",
    "this",
    "to",
    "tool",
    "tools",
    "use",
    "want",
    "we",
    "with",
    "would",
    "you",
    "your",
];

fn normalize_search_text(value: &str) -> String {
    let without_possessive = value.replace("’s", "").replace("'s", "");
    let mut out = String::with_capacity(value.len());
    let mut last_was_space = true;
    for ch in without_possessive.chars() {
        for lowered in ch.to_lowercase() {
            if lowered.is_alphanumeric() {
                out.push(lowered);
                last_was_space = false;
            } else if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        }
    }
    out.trim().to_owned()
}

struct PreparedSearch {
    normalized: String,
    compact: String,
    phrases: HashSet<String>,
    phrases_by_char_len: HashMap<usize, HashSet<String>>,
    terms: Vec<String>,
}

fn prepare_connection_search(query: &str) -> PreparedSearch {
    let normalized = normalize_search_text(query);
    let words: Vec<&str> = if normalized.is_empty() {
        Vec::new()
    } else {
        normalized.split(' ').collect()
    };
    let mut phrases: HashSet<String> = HashSet::new();
    let mut by_len: HashMap<usize, HashSet<String>> = HashMap::new();
    for start in 0..words.len() {
        let mut phrase = String::new();
        for size in 1..=6usize {
            if start + size > words.len() {
                break;
            }
            phrase.push_str(words[start + size - 1]);
            phrases.insert(phrase.clone());
            by_len
                .entry(phrase.chars().count())
                .or_default()
                .insert(phrase.clone());
        }
    }
    let mut terms: Vec<String> = Vec::new();
    for word in &words {
        if word.chars().count() > 1
            && !STOP_WORDS.contains(word)
            && !terms.iter().any(|term| term == word)
        {
            terms.push((*word).to_owned());
        }
    }
    PreparedSearch {
        compact: words.concat(),
        normalized,
        phrases,
        phrases_by_char_len: by_len,
        terms,
    }
}

fn one_edit_apart(a: &[char], b: &[char]) -> bool {
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let mut i = 0;
    while i < a.len().min(b.len()) && a[i] == b[i] {
        i += 1;
    }
    if a.len() == b.len() {
        i >= a.len()
            || a[i + 1..] == b[i + 1..]
            || (i + 1 < a.len() && a[i] == b[i + 1] && a[i + 1] == b[i] && a[i + 2..] == b[i + 2..])
    } else if a.len() > b.len() {
        a[i + 1..] == b[i..]
    } else {
        a[i..] == b[i + 1..]
    }
}

fn score_connection_search(
    prepared: &PreparedSearch,
    names: &[String],
    description: &str,
) -> (i64, i64) {
    if prepared.normalized.is_empty() {
        return (1, 0);
    }
    let mut name_score: i64 = 0;
    for name in names {
        let normalized_name = normalize_search_text(name);
        let compact: String = normalized_name.chars().filter(|c| *c != ' ').collect();
        if compact.is_empty() {
            continue;
        }
        if compact == prepared.compact {
            name_score = 1000;
            break;
        }
        if normalized_name
            .split(' ')
            .all(|word| STOP_WORDS.contains(&word) || word == "contacts" || word == "email")
        {
            continue;
        }
        if prepared.phrases.contains(&compact) {
            name_score = name_score.max(500 + compact.chars().count() as i64);
            continue;
        }
        let compact_len = compact.chars().count();
        if compact_len >= 5 && name_score < 500 {
            let compact_chars: Vec<char> = compact.chars().collect();
            let fuzzy = [compact_len - 1, compact_len, compact_len + 1]
                .iter()
                .filter(|length| **length >= 5)
                .any(|length| {
                    prepared
                        .phrases_by_char_len
                        .get(length)
                        .is_some_and(|phrases| {
                            phrases.iter().any(|phrase| {
                                let phrase_chars: Vec<char> = phrase.chars().collect();
                                one_edit_apart(&phrase_chars, &compact_chars)
                            })
                        })
                });
            if fuzzy {
                name_score = name_score.max(200 + compact_len as i64);
            }
        }
        if prepared.compact.chars().count() >= 4 && compact.starts_with(&prepared.compact) {
            name_score = name_score.max(100 + prepared.compact.chars().count() as i64);
        }
    }
    let normalized_description = normalize_search_text(description);
    let haystack: HashSet<&str> = normalized_description.split(' ').collect();
    let matched = prepared
        .terms
        .iter()
        .filter(|term| {
            haystack.contains(term.as_str())
                || (term.chars().count() >= 4
                    && haystack.iter().any(|word| {
                        word.starts_with(term.as_str())
                            || (word.chars().count() >= 4 && term.starts_with(word))
                    }))
        })
        .count() as i64;
    (name_score + (matched * 5).min(80), name_score)
}

// ----------------------------------------------------------------
// App definitions + inventory (TS resolveService substrate)
// ----------------------------------------------------------------

#[derive(Debug, Clone)]
struct MethodDef {
    key: String,
    label: String,
    auth: String,
    purpose: String,
    provider: Option<String>,
    transport: String,
    when_to_use: String,
    capability_text: String,
}

/// TS getAvailableConnectionMethods: ownershipModes ∩ availability.
fn available_methods(app: &Value) -> Vec<MethodDef> {
    let raw = app.get("methods").and_then(Value::as_array);
    let availability = app.get("ownershipAvailability");
    raw.map(|methods| {
        methods
            .iter()
            .filter(|method| {
                let modes = method
                    .get("ownershipModes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if modes.is_empty() {
                    return true;
                }
                modes.iter().any(|mode| {
                    let name = mode.as_str().unwrap_or_default();
                    availability
                        .and_then(|a| a.get(name))
                        .and_then(Value::as_bool)
                        != Some(false)
                })
            })
            .map(|method| {
                let capability = method.get("capabilityProfile");
                MethodDef {
                    key: method
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    label: method
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    auth: method
                        .get("auth")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    purpose: method
                        .get("purpose")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned(),
                    provider: method
                        .get("provider")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    transport: method
                        .get("transport")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    when_to_use: method
                        .get("whenToUse")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    capability_text: format!(
                        "{} {}",
                        capability
                            .and_then(|c| c.get("label"))
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                        capability
                            .and_then(|c| c.get("description"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    )
                    .trim()
                    .to_owned(),
                }
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Pinned: experimentalFeatureKey apps are disabled (TS requires
/// the instance setting; Rust reads no experimental settings here).
fn feature_enabled(app: &Value) -> bool {
    app.get("experimentalFeatureKey").is_none()
}

fn app_available(app: &Value) -> bool {
    app.get("availability")
        .and_then(|a| a.get("available"))
        .and_then(Value::as_bool)
        != Some(false)
}

/// TS discoveryMethods with enableChatConnectors pinned false.
fn discovery_methods(app: &Value) -> Vec<MethodDef> {
    let slug = app.get("slug").and_then(Value::as_str).unwrap_or_default();
    available_methods(app)
        .into_iter()
        .filter(|method| {
            method.purpose != "channel"
                || slug == "agentmail"
                || method.provider.as_deref() == Some("github")
        })
        .collect()
}

fn tool_methods(app: &Value) -> Vec<MethodDef> {
    available_methods(app)
        .into_iter()
        .filter(|method| method.purpose == "tool" && method.transport != "runtime_auth")
        .collect()
}

fn definition_for_application_key(key: &str) -> Option<Value> {
    // TS getAppDefinitionForApplicationKey: app-gallery:{slug}:{uuid}
    // or the raw key as slug.
    let slug = if let Some(rest) = key.strip_prefix("app-gallery:") {
        rest.split(':').next().unwrap_or_default().to_lowercase()
    } else {
        key.to_owned()
    };
    crate::routes_tool_gallery::find_gallery_app(&slug)
}

fn config_slug(connection: &ToolConnectionRow, key: &str) -> Option<String> {
    let value: Value = serde_json::from_str(&connection.config).ok()?;
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn transport_config_slug(connection: &ToolConnectionRow, key: &str) -> Option<String> {
    let value: Value = serde_json::from_str(&connection.transport_config).ok()?;
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// TS sourceSlugForConnection (ai-slug arm approximated by the
/// raw ai provider name; ai-purpose search is deferred, D6 note).
fn source_slug_for_connection(
    connection: &ToolConnectionRow,
    applications_by_id: &HashMap<Uuid, ToolApplicationRow>,
) -> String {
    let application_slug = applications_by_id
        .get(&connection.application_id)
        .and_then(|application| application.application_key.as_deref())
        .and_then(definition_for_application_key)
        .and_then(|definition| {
            definition
                .get("slug")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let source = if connection.connection_purpose == "ai" {
        let config: Value = serde_json::from_str(&connection.config).unwrap_or(Value::Null);
        config
            .get("ai")
            .and_then(|ai| ai.get("provider"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        None
    }
    .or_else(|| config_slug(connection, "sourceTemplateKey"))
    .or_else(|| transport_config_slug(connection, "sourceTemplateKey"))
    .or(application_slug);
    match source {
        Some(slug) if crate::routes_tool_gallery::find_gallery_app(&slug).is_some() => slug,
        _ => format!("connection:{}", connection.id),
    }
}

struct Inventory {
    applications_by_id: HashMap<Uuid, ToolApplicationRow>,
    connections: Vec<ToolConnectionRow>,
}

async fn connection_inventory(state: &AppState, company_id: Uuid) -> Result<Inventory, ApiError> {
    let applications = state.store.list_tool_applications(company_id).await?;
    let connections = state.store.list_tool_connections(company_id).await?;
    Ok(Inventory {
        applications_by_id: applications.into_iter().map(|app| (app.id, app)).collect(),
        connections,
    })
}

fn grant_matches_audience(
    grant: &paperclip_db::ConnectionGrantRow,
    user_id: &str,
    agent_id: Uuid,
) -> bool {
    match grant.kind.as_str() {
        "organization" => true,
        "user" => grant.subject_user_id.as_deref() == Some(user_id),
        "agent" => grant
            .subject_agent_id
            .as_deref()
            .is_some_and(|subject| Uuid::parse_str(subject) == Ok(agent_id)),
        _ => false,
    }
}

struct DiscoveryIndex {
    grants_by_connection: HashMap<Uuid, Vec<paperclip_db::ConnectionGrantRow>>,
    catalogs_by_connection: HashMap<Uuid, Vec<paperclip_db::ToolCatalogEntryRow>>,
}

async fn load_discovery_index(
    state: &AppState,
    company_id: Uuid,
    user_id: &str,
    agent_id: Uuid,
    connection_ids: &[Uuid],
) -> Result<DiscoveryIndex, ApiError> {
    let mut index = DiscoveryIndex {
        grants_by_connection: HashMap::new(),
        catalogs_by_connection: HashMap::new(),
    };
    if connection_ids.is_empty() {
        return Ok(index);
    }
    for connection_id in connection_ids {
        let grants = state
            .store
            .list_connection_grants(company_id, *connection_id)
            .await?
            .into_iter()
            .filter(|grant| grant_matches_audience(grant, user_id, agent_id))
            .collect::<Vec<_>>();
        index.grants_by_connection.insert(*connection_id, grants);
    }
    let authorized: Vec<Uuid> = index
        .grants_by_connection
        .iter()
        .filter(|(_, grants)| grants.iter().any(|grant| grant.status == "active"))
        .map(|(id, _)| *id)
        .collect();
    for connection_id in authorized {
        let entries = state
            .store
            .list_tool_catalog_entries(company_id, connection_id)
            .await?
            .into_iter()
            .filter(|entry| entry.status == "active")
            .collect();
        index.catalogs_by_connection.insert(connection_id, entries);
    }
    Ok(index)
}

#[derive(Clone)]
pub(crate) struct ResolvedApp {
    slug: String,
    name: String,
    description: Option<String>,
    logo_url: Option<String>,
    dark_logo_url: Option<String>,
    available: bool,
    source: String,
    search_capabilities: String,
    methods: Vec<MethodDef>,
}

fn branding_text(app: &Value, key: &str) -> Option<String> {
    app.get("branding")
        .and_then(|branding| branding.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(crate) async fn resolve_service(
    store: &paperclip_db::Store,
    service: &str,
    company_id: Uuid,
    user_id: &str,
    agent_id: Uuid,
    purpose: Option<&str>,
    configured: Option<(
        ToolConnectionRow,
        Option<ToolApplicationRow>,
        Vec<paperclip_db::ConnectionGrantRow>,
    )>,
) -> Result<ResolvedApp, ApiError> {
    if !service.starts_with("connection:") {
        let app = crate::routes_tool_gallery::find_gallery_app(service)
            .ok_or_else(|| ApiError::not_found("Connection service was not found"))?;
        if !feature_enabled(&app) {
            return Err(ApiError::not_found("Connection service was not found"));
        }
        if purpose == Some("channel")
            && !available_methods(&app)
                .iter()
                .any(|method| method.purpose == "channel")
        {
            return Err(unprocessable("This channel connection is not available"));
        }
        let methods = match purpose {
            Some("ai") => available_methods(&app)
                .into_iter()
                .filter(|method| method.transport == "runtime_auth")
                .collect(),
            Some("channel") => available_methods(&app)
                .into_iter()
                .filter(|method| method.purpose == "channel")
                .collect(),
            _ => tool_methods(&app),
        };
        let search_capabilities = methods
            .iter()
            .map(|method| {
                format!("{} {}", method.when_to_use, method.capability_text.trim())
                    .trim()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join(" ");
        return Ok(ResolvedApp {
            slug: service.to_owned(),
            name: app
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            description: app
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            logo_url: branding_text(&app, "logoUrl"),
            dark_logo_url: branding_text(&app, "darkLogoUrl"),
            available: app_available(&app),
            source: "catalog".to_owned(),
            search_capabilities,
            methods,
        });
    }
    let raw_id = &service["connection:".len()..];
    let connection_id = Uuid::parse_str(raw_id)
        .map_err(|_| ApiError::not_found("Configured connection was not found"))?;
    let (preloaded_connection, preloaded_application, preloaded_grants) = match configured {
        Some((connection, application, grants))
            if connection.id == connection_id && connection.company_id == company_id =>
        {
            (Some(connection), application, Some(grants))
        }
        _ => (None, None, None),
    };
    let connection = match preloaded_connection {
        Some(connection) => connection,
        None => store
            .get_tool_connection_in_company(company_id, connection_id)
            .await?
            .ok_or_else(|| ApiError::not_found("Configured connection was not found"))?,
    };
    if connection.connection_purpose == "ai" && purpose != Some("ai") {
        return Err(ApiError::not_found(
            "AI authentication is not a tool connection",
        ));
    }
    let grants = match preloaded_grants {
        Some(grants) => grants,
        None => {
            store
                .list_connection_grants(company_id, connection_id)
                .await?
        }
    };
    if connection.status == "archived"
        || !grants.iter().any(|grant| {
            grant.status == "active" && grant_matches_audience(grant, user_id, agent_id)
        })
    {
        return Err(ApiError::not_found("Configured connection was not found"));
    }
    let application = match preloaded_application {
        Some(application) => Some(application),
        None => {
            store
                .get_tool_application(company_id, connection.application_id)
                .await?
        }
    };
    let definition = application
        .as_ref()
        .and_then(|app| app.application_key.as_deref())
        .and_then(definition_for_application_key)
        .or_else(|| {
            config_slug(&connection, "sourceTemplateKey")
                .and_then(|slug| crate::routes_tool_gallery::find_gallery_app(&slug))
        });
    if let Some(definition) = &definition
        && !feature_enabled(definition)
    {
        return Err(ApiError::not_found("Configured connection was not found"));
    }
    let auth = match connection.auth_kind.as_str() {
        "oauth" => "oauth",
        "none" => "none",
        _ => "api_key",
    };
    Ok(ResolvedApp {
        slug: service.to_owned(),
        name: connection.name.clone(),
        description: application.and_then(|app| app.description),
        logo_url: None,
        dark_logo_url: None,
        available: connection.enabled,
        source: "configured".to_owned(),
        search_capabilities: String::new(),
        methods: vec![MethodDef {
            key: "configured".to_owned(),
            label: "Use configured connection".to_owned(),
            auth: auth.to_owned(),
            purpose: "tool".to_owned(),
            provider: None,
            transport: String::new(),
            when_to_use: String::new(),
            capability_text: String::new(),
        }],
    })
}

fn is_attention_health(status: &str) -> bool {
    matches!(status, "degraded" | "failed" | "error" | "missing_secret")
}

fn usable_predicate(
    connection: &ToolConnectionRow,
    installed_ids: &HashSet<Uuid>,
    allowed_ids: &HashSet<Uuid>,
    service_slug: &str,
) -> bool {
    installed_ids.contains(&connection.id)
        && allowed_ids.contains(&connection.id)
        && connection.status == "active"
        && connection.enabled
        && (matches!(connection.transport.as_str(), "mcp_remote" | "local_stdio")
            || matches!(service_slug, "composio" | "arcade"))
        && !is_attention_health(&connection.health_status)
}

/// TS usableConnectionForAgent generic arm (dedicated >
/// personal > organization, exactly-one-active fail-closed).
/// ai/channel/github arms live in their own branches below.
async fn usable_generic(
    state: &AppState,
    ctx: &RunContext,
    matching: &[ToolConnectionRow],
    grants_index: Option<&HashMap<Uuid, Vec<paperclip_db::ConnectionGrantRow>>>,
    service_slug: &str,
) -> Result<Option<ToolConnectionRow>, ApiError> {
    if matching.is_empty() {
        return Ok(None);
    }
    let candidate_ids: Vec<Uuid> = matching.iter().map(|c| c.id).collect();
    let (installed_ids, allowed_ids, _, _) =
        crate::routes_tool_profiles::connection_assignments_for_agent(
            state,
            ctx.company_id,
            ctx.agent_id,
            &candidate_ids,
        )
        .await?;
    let installed: Vec<&ToolConnectionRow> = matching
        .iter()
        .filter(|connection| installed_ids.contains(&connection.id))
        .collect();
    if installed.is_empty() {
        return Ok(None);
    }
    let mut grants_by_connection: Vec<(ToolConnectionRow, Vec<paperclip_db::ConnectionGrantRow>)> =
        Vec::new();
    for connection in &installed {
        let grants = match grants_index {
            Some(index) => index.get(&connection.id).cloned().unwrap_or_default(),
            None => {
                state
                    .store
                    .list_connection_grants(ctx.company_id, connection.id)
                    .await?
            }
        };
        grants_by_connection.push(((*connection).clone(), grants));
    }
    let pick = |kind: &str, user_subject: Option<&str>, agent_subject: bool| {
        let selected: Vec<&(ToolConnectionRow, Vec<paperclip_db::ConnectionGrantRow>)> =
            grants_by_connection
                .iter()
                .filter(|(_, grants)| {
                    grants.iter().any(|grant| {
                        grant.kind == kind
                            && (if agent_subject {
                                grant.subject_agent_id.as_deref()
                                    == Some(ctx.agent_id.to_string().as_str())
                            } else if let Some(user) = user_subject {
                                grant.subject_user_id.as_deref() == Some(user)
                            } else {
                                true
                            })
                    })
                })
                .collect();
        if selected.is_empty() {
            return None;
        }
        let active: Vec<_> = selected
            .iter()
            .filter(|(_, grants)| {
                grants
                    .iter()
                    .any(|grant| grant.kind == kind && grant.status == "active")
            })
            .collect();
        if active.len() == 1 {
            let connection = active[0].0.clone();
            usable_predicate(&connection, &installed_ids, &allowed_ids, service_slug)
                .then_some(connection)
        } else {
            None
        }
    };
    if let Some(found) = pick("agent", None, true) {
        return Ok(Some(found));
    }
    // Dedicated existed but failed closed -> null (pick returns
    // None both for absent and for ambiguous; recheck presence).
    let has_dedicated = grants_by_connection.iter().any(|(_, grants)| {
        grants.iter().any(|grant| {
            grant.kind == "agent"
                && grant.subject_agent_id.as_deref() == Some(ctx.agent_id.to_string().as_str())
        })
    });
    if has_dedicated {
        return Ok(None);
    }
    if let Some(found) = pick("user", Some(&ctx.responsible_user_id), false) {
        return Ok(Some(found));
    }
    let has_personal = grants_by_connection.iter().any(|(_, grants)| {
        grants.iter().any(|grant| {
            grant.kind == "user"
                && grant.subject_user_id.as_deref() == Some(ctx.responsible_user_id.as_str())
        })
    });
    if has_personal {
        return Ok(None);
    }
    Ok(pick("organization", None, false))
}

async fn administrative_denial(
    state: &AppState,
    ctx: &RunContext,
    service_slug: &str,
    inventory: &Inventory,
) -> Result<bool, ApiError> {
    let installed: Vec<&ToolConnectionRow> = inventory
        .connections
        .iter()
        .filter(|connection| {
            source_slug_for_connection(connection, &inventory.applications_by_id) == service_slug
        })
        .collect();
    // Installed-for-agent filter comes from assignments; reuse
    // the helper with installed candidates = all slug matches
    // (it recomputes installed from agent-scope installs).
    let candidate_ids: Vec<Uuid> = installed.iter().map(|c| c.id).collect();
    let (installed_ids, _, allowed_catalog_ids, _) =
        crate::routes_tool_profiles::connection_assignments_for_agent(
            state,
            ctx.company_id,
            ctx.agent_id,
            &candidate_ids,
        )
        .await?;
    let installed_for_agent: Vec<&&ToolConnectionRow> = installed
        .iter()
        .filter(|connection| installed_ids.contains(&connection.id))
        .collect();
    if installed_for_agent.is_empty() {
        return Ok(false);
    }
    for connection in &installed_for_agent {
        let entries = state
            .store
            .list_tool_catalog_entries(ctx.company_id, connection.id)
            .await?;
        if entries
            .iter()
            .any(|entry| entry.status == "active" && entry.entry_kind == "tool")
        {
            let has_allowed = entries
                .iter()
                .any(|entry| allowed_catalog_ids.contains(&entry.id));
            if !has_allowed {
                return Ok(true);
            }
            return Ok(false);
        }
    }
    Ok(false)
}

/// TS usableConnectionForAgent wrapper: github selection arm,
/// ai/channel arms deferred (no ai-binding/agentmail substrate
/// in this slice — named divergence, plan D6).
async fn usable_connection_for_agent(
    state: &AppState,
    ctx: &RunContext,
    service_slug: &str,
    purpose: Option<&str>,
    matching_precomputed: Option<&[ToolConnectionRow]>,
    inventory: &Inventory,
    discovery: Option<&DiscoveryIndex>,
) -> Result<Option<ToolConnectionRow>, ApiError> {
    if service_slug == "github" && purpose != Some("ai") && purpose != Some("channel") {
        let owned;
        let matching = match matching_precomputed {
            Some(matching) => matching.to_vec(),
            None => {
                owned = inventory
                    .connections
                    .iter()
                    .filter(|connection| {
                        source_slug_for_connection(connection, &inventory.applications_by_id)
                            == service_slug
                            && connection.status != "archived"
                            && connection.connection_purpose != "ai"
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                owned
            }
        };
        return select_github_usable_connection(state, ctx, &matching).await;
    }
    if purpose == Some("ai") || purpose == Some("channel") {
        return Ok(None);
    }
    let owned;
    let matching = match matching_precomputed {
        Some(matching) => matching,
        None => {
            owned = inventory
                .connections
                .iter()
                .filter(|connection| {
                    source_slug_for_connection(connection, &inventory.applications_by_id)
                        == service_slug
                        && connection.status != "archived"
                        && connection.connection_purpose != "ai"
                })
                .cloned()
                .collect::<Vec<_>>();
            &owned
        }
    };
    usable_generic(
        state,
        ctx,
        matching,
        discovery.map(|index| &index.grants_by_connection),
        service_slug,
    )
    .await
}

fn method_json(
    method: &MethodDef,
    service: &str,
    prefix: &str,
    agent_id: Uuid,
    ready: &Option<ToolConnectionRow>,
    summary: &Option<Value>,
) -> Value {
    let declared = if method.purpose == "channel" {
        "chat"
    } else if method.purpose == "ai" {
        "ai"
    } else {
        "tool"
    };
    let mut obj = json!({
        "key": method.key,
        "label": method.label,
        "auth": method.auth,
        "purpose": declared,
    });
    if let Some(provider) = &method.provider {
        obj["provider"] = json!(provider);
    }
    if declared == "chat"
        && let Some(provider) = &method.provider
    {
        obj["setupPath"] = json!(format!(
            "/{prefix}/apps/chat/connect?provider={provider}&purpose=chat&agentId={agent_id}"
        ));
    }
    if declared == "ai" {
        obj["setupPath"] = json!(format!("/{prefix}/apps/connect?source={service}"));
    }
    let can_use = if declared == "tool" {
        summary
            .as_ref()
            .and_then(|value| value.get("allowedCount"))
            .and_then(Value::as_i64)
            .map(|count| count > 0)
            .unwrap_or_else(|| ready.is_some())
    } else {
        ready.is_some()
    };
    let requires_approval = summary
        .as_ref()
        .and_then(|value| value.get("askFirstCount"))
        .and_then(Value::as_i64)
        .is_some_and(|count| count > 0);
    obj["management"] = json!({
        "canUse": can_use,
        "requiresApproval": requires_approval,
        "requiresHumanAuthentication": method.auth != "none" && ready.is_none(),
        "nextApiOperation": if declared == "chat" {
            "POST /api/companies/{companyId}/chat-endpoints"
        } else if declared == "ai" {
            "POST /api/companies/{companyId}/ai-connections"
        } else {
            "POST /api/companies/{companyId}/tools/apps/connect"
        },
    });
    obj
}

struct SearchCandidate {
    score: i64,
    name_score: i64,
    item: Value,
}

fn setup_verb_matches(clause: &str) -> bool {
    // TS SETUP_REQUEST_PATTERN (anchored, case-insensitive).
    let lower = clause.trim().to_lowercase();
    let mut rest = lower.as_str();
    if let Some(stripped) = rest.strip_prefix("please")
        && stripped.starts_with(|c: char| c.is_whitespace())
    {
        rest = stripped.trim_start();
    }
    for modal in ["can you", "could you", "would you", "will you"] {
        if let Some(stripped) = rest.strip_prefix(modal) {
            let after = stripped.trim_start();
            if let Some(stripped2) = after.strip_prefix("please")
                && stripped2.starts_with(|c: char| c.is_whitespace())
            {
                rest = stripped2.trim_start();
                break;
            }
            rest = after;
            break;
        }
    }
    [
        "connect",
        "reconnect",
        "set up",
        "configure",
        "install",
        "link",
        "hook up",
    ]
    .iter()
    .any(|verb| {
        rest.starts_with(verb)
            && rest[verb.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric())
    }) || rest.starts_with("setup")
        && rest[5..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric())
}

async fn latest_human_setup_requested(
    state: &AppState,
    ctx: &RunContext,
    service: &str,
    name: &str,
) -> Result<bool, ApiError> {
    let comments = state.store.list_comments(ctx.issue.id).await?;
    let latest = comments.iter().rev().find(|comment| {
        comment.get("authorUserId").and_then(Value::as_str)
            == Some(ctx.responsible_user_id.as_str())
            && comment.get("authorAgentId").is_none_or(Value::is_null)
            && comment.get("createdByRunId").is_none_or(Value::is_null)
    });
    let Some(comment) = latest else {
        return Ok(false);
    };
    let body = comment
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let clause = body
        .split(|c: char| ",.;:!?".contains(c) || c == '\n')
        .next()
        .unwrap_or_default();
    // Split further on then/and/but connectors (first clause).
    let lowered = clause.to_lowercase();
    let mut first = clause;
    for sep in [" then ", " and ", " but "] {
        if let Some(pos) = lowered.find(sep).filter(|pos| *pos < clause.len()) {
            let candidate = &clause[..pos];
            if candidate.len() < first.len() {
                first = candidate;
            }
        }
    }
    if !setup_verb_matches(first) {
        return Ok(false);
    }
    let words = format!(" {} ", normalize_search_text(first));
    Ok([name, service].iter().any(|target| {
        let normalized = normalize_search_text(target);
        !normalized.is_empty() && words.contains(&format!(" {normalized} "))
    }))
}

fn direct_search_result(
    query: &str,
    results: Vec<Value>,
    prefix: &str,
    setup_requested: bool,
) -> Value {
    let own_server = format!(
        "the person adds it as their own MCP server on [Connect your own MCP server](/{prefix}/apps/byo): they enter the URL and type any API key into that page's secure field themselves. \
         An agent cannot enter the key. Do not create the connection yourself, ask for the key in chat or search for another route; link that page and reply."
    );
    let instruction = if results.is_empty() {
        format!(
            "No verified connection route was found. If the person gave the service's own server URL, {own_server} Otherwise explain that support could not be verified; do not invent a provider route or request unsupported services."
        )
    } else if results.len() == 1
        && results[0].get("state").and_then(Value::as_str) == Some("unavailable")
    {
        "This connection is unavailable or administratively restricted. Explain the reason. Do not bypass it using another provider.".to_owned()
    } else if results.len() > 1 {
        format!(
            "These are ranked connection matches. Choose the relevant service and method using their descriptions and purposes; extra query words need not match. For user-requested configuration, inspect method.management and use search_api/call_api with nextApiOperation when allowed. Hand off only required authentication, consent, credentials, or decisions at the saved setupPath destination. Use connection_request when human setup or access is required for data or actions the person asked for. When the person asked how to connect an app or about its setup options, answer in plain words from these results, naming each method and any prerequisite, and, for a catalog app (a service without the connection: prefix), link its setup page as [Connect <app name>](/{prefix}/apps/connect?source=<service>) instead, because connection_request ends your turn before your answer is shown. A saved connection (service connection:<id>) has no catalog setup page: use connection_request for it. Do not create a connection or saved draft unless the person asked you to set it up. Use ready tools as installed; ready AI authentication is available for the agent's next execution and does not need reconnection. Respect unavailable states and recorded user choices. Clarify only if the intended service is still ambiguous; unrelated matches are not evidence of support. If none of these is the service the person named and they gave that service's own server URL, {own_server}"
        )
    } else {
        let first = &results[0];
        let purposes: Vec<&str> = first
            .get("methods")
            .and_then(Value::as_array)
            .map(|methods| {
                methods
                    .iter()
                    .filter_map(|m| m.get("purpose").and_then(Value::as_str))
                    .collect()
            })
            .unwrap_or_default();
        let service = first
            .get("service")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = first
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if first.get("state").and_then(Value::as_str) == Some("ready")
            && !purposes.is_empty()
            && purposes.iter().all(|p| *p == "ai")
        {
            "AI authentication is available for this agent's next execution. Do not create another connection request or ask the user to reconnect.".to_owned()
        } else if service == "agentmail" {
            if first.get("state").and_then(Value::as_str) == Some("ready") {
                "An active AgentMail inbox is assigned to you. Use agentmail_inboxes to read its address. Do not request another connection.".to_owned()
            } else {
                "Call connection_request with service agentmail to show the inline API-key card. Do not send a setup link or ask for the key in chat. The card creates an inbox for this agent; wait for completion before claiming an email address.".to_owned()
            }
        } else if !purposes.is_empty() && purposes.iter().all(|p| *p != "tool") {
            "Choose the method relevant to the task using its purpose and label. If method.management.allowed, configure through search_api/call_api using nextApiOperation. Hand off only required human authentication or consent at the saved setupPath. These methods do not use the tool connection_request card. Do not claim tools or an inbox are ready before setup finishes.".to_owned()
        } else if first.get("state").and_then(Value::as_str) == Some("ready") {
            "Use the installed connection. Do not create another connection request.".to_owned()
        } else if setup_requested {
            "The person asked you to set up this connection. If method.management.allowed, use search_api/call_api with nextApiOperation to configure it. Reuse a saved draft. Use connection_request only for required human input or access. Do not ask a generic confirmation or silently change policy to bypass a failed tool call.".to_owned()
        } else if service.starts_with("connection:") {
            format!(
                "The person has not asked you to set up this connection. Do not create a connection or a saved draft yourself. Call connection_request with service {service} to show the inline setup card, and until the connection is ready, do not claim access to {name} or report its data."
            )
        } else {
            format!(
                "The person has not asked you to set up this connection. Do not create a connection or a saved draft yourself. If they asked how to connect {name} or about its setup options, answer in plain words from these results, naming each method and any prerequisite, and link its setup page as [Connect {name}](/{prefix}/apps/connect?source={service}); do not call connection_request for that, because its card ends your turn before your answer is shown. If they need {name} data for their request, call connection_request with service {service} to show the inline setup card, which lets them connect or decline. Until the connection is ready, do not claim access to {name} or report its data."
            )
        }
    };
    json!({
        "version": 1,
        "query": query,
        "results": results,
        "instruction": instruction,
    })
}

async fn connections_search(
    state: &AppState,
    claims: &RuntimeToolsClaims,
    query: &str,
    // Aggregator provider-choice retry is deferred (plan D6);
    // the flag is validated and threaded but not yet acted on.
    _retry_provider_choice: bool,
) -> Result<Value, ApiError> {
    let ctx = load_run_context(state, claims).await?;
    let company = state
        .store
        .get_company(ctx.company_id)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Company was not found"),
            other => ApiError::from(other),
        })?;
    let prefix = company.issue_prefix.clone();
    let inventory = connection_inventory(state, ctx.company_id).await?;
    let mut by_service: HashMap<String, Vec<ToolConnectionRow>> = HashMap::new();
    for connection in &inventory.connections {
        by_service
            .entry(source_slug_for_connection(
                connection,
                &inventory.applications_by_id,
            ))
            .or_default()
            .push(connection.clone());
    }
    let all_ids: Vec<Uuid> = inventory.connections.iter().map(|c| c.id).collect();
    let discovery = load_discovery_index(
        state,
        ctx.company_id,
        &ctx.responsible_user_id,
        ctx.agent_id,
        &all_ids,
    )
    .await?;
    let prepared = prepare_connection_search(query);
    let mut services: Vec<String> = Vec::new();
    for app in crate::routes_tool_gallery::gallery_apps() {
        let slug = app
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !slug.is_empty() && feature_enabled(&app) && !discovery_methods(&app).is_empty() {
            services.push(slug);
        }
    }
    for slug in by_service.keys() {
        if slug.starts_with("connection:") {
            services.push(slug.clone());
        }
    }
    services.sort();
    services.dedup();
    let mut candidates: Vec<SearchCandidate> = Vec::new();
    for service in &services {
        let custom = service.starts_with("connection:");
        let configured = if custom {
            by_service
                .get(service)
                .and_then(|conns| conns.first())
                .map(|connection| {
                    (
                        connection.clone(),
                        inventory
                            .applications_by_id
                            .get(&connection.application_id)
                            .cloned(),
                        discovery
                            .grants_by_connection
                            .get(&connection.id)
                            .cloned()
                            .unwrap_or_default(),
                    )
                })
        } else {
            None
        };
        let resolved = match resolve_service(
            &state.store,
            service,
            ctx.company_id,
            &ctx.responsible_user_id,
            ctx.agent_id,
            None,
            configured,
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(_) => continue,
        };
        let definition = if custom {
            None
        } else {
            crate::routes_tool_gallery::find_gallery_app(service)
        };
        let discovery_m = definition.as_ref().map(discovery_methods);
        let ai_only = !custom
            && discovery_m.as_ref().is_some_and(|methods| {
                !methods.is_empty() && methods.iter().all(|m| m.purpose == "ai")
            });
        let matching: Vec<ToolConnectionRow> = by_service
            .get(service)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|connection| {
                if ai_only {
                    connection.connection_purpose == "ai"
                } else {
                    connection.connection_purpose != "ai"
                }
            })
            .collect();
        let ready = usable_connection_for_agent(
            state,
            &ctx,
            service,
            None,
            Some(&matching),
            &inventory,
            Some(&discovery),
        )
        .await?;
        let catalog_text = matching
            .iter()
            .flat_map(|connection| {
                discovery
                    .catalogs_by_connection
                    .get(&connection.id)
                    .into_iter()
                    .flatten()
                    .map(|entry| {
                        format!(
                            "{} {}",
                            entry.tool_name,
                            entry.description.clone().unwrap_or_default()
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
            .join(" ");
        let description_text = format!(
            "{} {} {}",
            resolved.description.clone().unwrap_or_default(),
            resolved.search_capabilities,
            catalog_text
        );
        let (score, name_score) = score_connection_search(
            &prepared,
            &[service.clone(), resolved.name.clone()],
            &description_text,
        );
        if score == 0 && ready.is_none() {
            continue;
        }
        let denied = !ai_only
            && ready.is_none()
            && !matching.is_empty()
            && administrative_denial(state, &ctx, service, &inventory).await?;
        let reauth = matching
            .iter()
            .find(|connection| {
                connection.status == "active"
                    && matches!(
                        connection.health_status.as_str(),
                        "error" | "missing_secret"
                    )
            })
            .cloned();
        let summary = if let Some(ready_conn) = &ready
            && discovery_m
                .as_ref()
                .is_some_and(|methods| methods.iter().any(|m| m.purpose == "tool"))
        {
            crate::routes_tool_connection_views::summarize_connection_access_for_agent(
                state,
                ctx.company_id,
                ready_conn.id,
                ctx.agent_id,
            )
            .await
            .ok()
        } else {
            None
        };
        let mut item = json!({
            "service": service,
            "name": resolved.name,
            "description": resolved.description,
            "logoUrl": resolved.logo_url,
            "source": resolved.source,
            "connectionId": ready.as_ref().map(|c| c.id.to_string()),
        });
        if let (Some(definition_methods), Some(_)) = (&discovery_m, &definition) {
            let _ = definition_methods;
            let methods_json: Vec<Value> = discovery_m
                .as_ref()
                .expect("checked")
                .iter()
                .map(|method| method_json(method, service, &prefix, ctx.agent_id, &ready, &summary))
                .collect();
            item["methods"] = Value::Array(methods_json);
        }
        let state_str = if ready.is_some() {
            "ready"
        } else if denied || !resolved.available || resolved.methods.is_empty() {
            "unavailable"
        } else if !matching.is_empty() {
            "needs_user_action"
        } else {
            "available"
        };
        item["state"] = json!(state_str);
        let reason: Option<String> = if ready.is_some() {
            Some("Connection is installed and usable by this agent".to_owned())
        } else if denied {
            Some(
                "Ask the responsible user to grant this agent access with connection_request"
                    .to_owned(),
            )
        } else if !resolved.available {
            Some("Connection is disabled or unavailable".to_owned())
        } else if let Some(connection) = &reauth {
            Some(format!(
                "\"{}\" must be signed in again. A person who manages this connection must reconnect it on its app page",
                connection.name
            ))
        } else if matching
            .iter()
            .any(|connection| is_attention_health(&connection.health_status))
        {
            Some("Connection needs attention".to_owned())
        } else if !matching.is_empty() {
            Some("Review identity and access for this agent".to_owned())
        } else {
            Some("Connect this service to continue".to_owned())
        };
        if let Some(reason) = reason {
            item["reason"] = json!(reason);
        }
        // TS keeps explicit nulls (description ?? null, logoUrl ?? null).
        candidates.push(SearchCandidate {
            score,
            name_score,
            item,
        });
    }
    // Chat-off block (enableChatConnectors pinned false).
    for app in crate::routes_tool_gallery::gallery_apps() {
        if !feature_enabled(&app) || !discovery_methods(&app).is_empty() {
            continue;
        }
        let slug = app
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let channel_methods: Vec<MethodDef> = available_methods(&app)
            .into_iter()
            .filter(|method| {
                method.purpose == "channel" && method.provider.as_deref() != Some("github")
            })
            .collect();
        if slug.is_empty() || channel_methods.is_empty() {
            continue;
        }
        let name = app
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let description_text = format!(
            "{} {}",
            app.get("description")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            channel_methods
                .iter()
                .map(|m| format!("{} {}", m.when_to_use, m.label))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let (score, name_score) =
            score_connection_search(&prepared, &[slug.clone(), name.clone()], &description_text);
        if score == 0 {
            continue;
        }
        candidates.push(SearchCandidate {
            score,
            name_score,
            item: json!({
                "service": slug,
                "name": name,
                "description": app.get("description").cloned().unwrap_or(Value::Null),
                "logoUrl": branding_text(&app, "logoUrl"),
                "methods": [],
                "source": "catalog",
                "state": "unavailable",
                "connectionId": Value::Null,
                "reason": format!(
                    "{} chat is turned off on this instance. An instance admin turns it on with Chat connectors on [Experimental settings](/{prefix}/company/settings/instance/experimental); then a person who manages connections can set it up. Agents cannot change instance settings. Tell the person this, link that page and reply; do not create a chat endpoint, substitute another channel or search for another route.",
                    app.get("name").and_then(Value::as_str).unwrap_or_default()
                ),
            }),
        });
    }
    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| {
                let an = a
                    .item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let bn = b
                    .item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                an.to_lowercase()
                    .cmp(&bn.to_lowercase())
                    .then_with(|| an.cmp(bn))
            })
            .then_with(|| a.name_score.cmp(&b.name_score).reverse())
    });
    let results: Vec<Value> = candidates.into_iter().take(40).map(|c| c.item).collect();
    let setup_requested = results.len() == 1
        && latest_human_setup_requested(
            state,
            &ctx,
            results[0]
                .get("service")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            results[0]
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        .await?;
    Ok(direct_search_result(
        query,
        results,
        &prefix,
        setup_requested,
    ))
}

// ----------------------------------------------------------------
// Scoped access request (TS requestWithContext :1036-1080)
// ----------------------------------------------------------------

fn scoped_tool_guidance(connection_id: Uuid, catalog_names: &[String]) -> String {
    let mut names: Vec<String> = catalog_names.to_vec();
    names.sort();
    names.dedup();
    let listed = &names[..names.len().min(100)];
    format!(
        "Call connection_request again with connectionId {} and toolNames set to only the exact names this task needs. Available indexed tool names (first {} of {}): {}. No access was granted.",
        json!(connection_id.to_string()),
        listed.len(),
        names.len(),
        serde_json::to_string(listed).unwrap_or_default()
    )
}

async fn build_scoped_access_request(
    state: &AppState,
    ctx: &RunContext,
    app_slug: &str,
    inventory: &Inventory,
    input: &RequestInput,
) -> Result<Option<Value>, ApiError> {
    let (Some(connection_id), Some(requested_tools)) = (input.connection_id, &input.tool_names)
    else {
        return Ok(None);
    };
    let matching: Vec<&ToolConnectionRow> = inventory
        .connections
        .iter()
        .filter(|connection| {
            source_slug_for_connection(connection, &inventory.applications_by_id) == app_slug
                && connection.id == connection_id
                && connection.connection_purpose != "ai"
                && connection.status == "active"
                && connection.enabled
                && !is_attention_health(&connection.health_status)
        })
        .collect();
    let eligible: Vec<&ToolConnectionRow> = {
        let mut kept = Vec::new();
        for connection in matching {
            let grants = state
                .store
                .list_connection_grants(ctx.company_id, connection.id)
                .await?;
            if grants.iter().any(|grant| {
                grant.status == "active"
                    && grant_matches_audience(grant, &ctx.responsible_user_id, ctx.agent_id)
            }) {
                kept.push(connection);
            }
        }
        kept
    };
    if eligible.is_empty() {
        return Err(ApiError::not_found(
            "The saved connection is not eligible for this request",
        ));
    }
    if eligible.len() != 1 {
        return Ok(None);
    }
    let connection = eligible[0];
    let catalog: Vec<paperclip_db::ToolCatalogEntryRow> = state
        .store
        .list_tool_catalog_entries(ctx.company_id, connection.id)
        .await?
        .into_iter()
        .filter(|entry| entry.status == "active" && entry.entry_kind == "tool")
        .collect();
    let tools: Vec<Option<&paperclip_db::ToolCatalogEntryRow>> = requested_tools
        .iter()
        .map(|name| catalog.iter().find(|entry| &entry.tool_name == name))
        .collect();
    if tools.iter().any(Option::is_none) {
        let mut available: Vec<String> = catalog.iter().map(|e| e.tool_name.clone()).collect();
        available.sort();
        let first = available.len().min(20);
        return Err(unprocessable(&format!(
            "A requested tool is not in this connection's active catalog. Available indexed tool names (first {} of {}): {}. Request only the needed exact names with connection_request. No access was granted.",
            first,
            available.len(),
            serde_json::to_string(&available[..first]).unwrap_or_default()
        )));
    }
    let (_installed, _, allowed_catalog_ids, _) =
        crate::routes_tool_profiles::connection_assignments_for_agent(
            state,
            ctx.company_id,
            ctx.agent_id,
            &[connection.id],
        )
        .await?;
    let installed = {
        let rows = state
            .store
            .list_installs_for_agent_scope(ctx.company_id, ctx.agent_id)
            .await?;
        rows.iter().any(|row| row.connection_id == connection.id)
    };
    let missing = !installed
        || tools
            .iter()
            .any(|tool| tool.is_some_and(|t| !allowed_catalog_ids.contains(&t.id)));
    if !missing {
        return Ok(None);
    }
    let found: Vec<&paperclip_db::ToolCatalogEntryRow> = tools.into_iter().flatten().collect();
    if found.len() > 500 {
        let catalog_names: Vec<String> = catalog.iter().map(|e| e.tool_name.clone()).collect();
        return Err(unprocessable(&format!(
            "Specify the tools needed for this task (up to 20). {}",
            scoped_tool_guidance(connection.id, &catalog_names)
        )));
    }
    let mut tool_entries: Vec<Value> = found
        .iter()
        .map(|tool| {
            json!({
                "catalogEntryId": tool.id.to_string(),
                "toolName": tool.tool_name,
                "versionHash": tool.version_hash,
                "permission": if tool.risk_level == "read" { "allowed" } else { "ask_first" },
            })
        })
        .collect();
    tool_entries.sort_by(|a, b| {
        let ask = |v: &Value| v.get("permission").and_then(Value::as_str) == Some("ask_first");
        ask(a).cmp(&ask(b)).then_with(|| {
            a.get("toolName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .cmp(
                    b.get("toolName")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )
        })
    });
    Ok(Some(json!({
        "connectionId": connection.id.to_string(),
        "connectionName": connection.name,
        "tools": tool_entries,
    })))
}

// ----------------------------------------------------------------
// Card creation (TS createConnectionIntent semantics)
// ----------------------------------------------------------------

fn intent_payload_slug_purpose(value: &Value) -> (Option<String>, Option<String>) {
    let payload = value.get("payload");
    (
        payload
            .and_then(|p| p.get("serviceSlug"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        payload
            .and_then(|p| p.get("purpose"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    )
}

pub(crate) async fn create_intent_card(
    store: &paperclip_db::Store,
    ctx: &RunContext,
    resolved: &ResolvedApp,
    purpose: Option<&str>,
    access_request: Option<&Value>,
    idempotency_key: &str,
) -> Result<Value, ApiError> {
    if let Some(existing) = store
        .find_connection_intent_by_idempotency(ctx.company_id, ctx.issue.id, idempotency_key)
        .await?
    {
        return Ok(existing);
    }
    if matches!(ctx.issue.status, IssueStatus::Done | IssueStatus::Cancelled) {
        return Err(ApiError::conflict(
            "Cannot create an interaction on a closed issue",
        ));
    }
    let agent_name = store
        .get_agent(ctx.agent_id)
        .await
        .map(|agent| agent.name)
        .unwrap_or_default();
    let mut payload = json!({
        "version": 1,
        "serviceSlug": resolved.slug,
        "serviceName": resolved.name,
        "serviceLogoUrl": resolved.logo_url,
        "serviceDarkLogoUrl": resolved.dark_logo_url,
        "requestingAgentId": ctx.agent_id.to_string(),
        "requestingAgentName": agent_name,
        "phase": "requested",
    });
    if let Some(access) = access_request {
        payload["accessRequest"] = access.clone();
    }
    if let Some(purpose) = purpose {
        payload["purpose"] = json!(purpose);
    }
    let pending = store
        .list_pending_connection_intents(ctx.company_id, ctx.issue.id)
        .await?;
    for candidate in &pending {
        if candidate.get("createdByAgentId").and_then(Value::as_str)
            != Some(ctx.agent_id.to_string().as_str())
            || candidate.get("addresseeUserId").and_then(Value::as_str)
                != Some(ctx.responsible_user_id.as_str())
        {
            continue;
        }
        let (slug, wanted) = intent_payload_slug_purpose(candidate);
        let candidate_access = candidate
            .get("payload")
            .and_then(|p| p.get("accessRequest"))
            .cloned();
        if slug.as_deref() == Some(resolved.slug.as_str())
            && wanted.as_deref() == purpose
            && candidate_access == payload.get("accessRequest").cloned()
        {
            return Ok(candidate.clone());
        }
    }
    let title = if access_request.is_some() {
        format!(
            "Grant {} access to {}?",
            resolved.name,
            payload["requestingAgentName"].as_str().unwrap_or_default()
        )
    } else {
        format!("Connect {}", resolved.name)
    };
    let summary = format!(
        "{} needs this connection to continue.",
        payload["requestingAgentName"].as_str().unwrap_or_default()
    );
    let created = store
        .create_connection_intent(
            ctx.company_id,
            &paperclip_db::NewConnectionIntent {
                issue_id: ctx.issue.id,
                idempotency_key: Some(idempotency_key.to_owned()),
                source_run_id: Some(ctx.run_id),
                title: Some(title),
                summary: Some(summary),
                created_by_agent_id: Some(ctx.agent_id),
                addressee_user_id: Some(ctx.responsible_user_id.clone()),
                payload_json: payload.to_string(),
            },
        )
        .await?;
    let new_id = created
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let stamp = rfc3339_now();
    for candidate in &pending {
        if candidate.get("createdByAgentId").and_then(Value::as_str)
            != Some(ctx.agent_id.to_string().as_str())
        {
            continue;
        }
        let (slug, wanted) = intent_payload_slug_purpose(candidate);
        if slug.as_deref() == Some(resolved.slug.as_str()) && wanted.as_deref() == purpose {
            let superseded_id = candidate
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if superseded_id == new_id {
                continue;
            }
            if let Ok(uuid) = Uuid::parse_str(superseded_id) {
                let _ = store
                    .supersede_connection_intent(
                        ctx.company_id,
                        ctx.issue.id,
                        uuid,
                        &json!({
                            "version": 1,
                            "outcome": "superseded",
                            "supersededByInteractionId": new_id,
                        })
                        .to_string(),
                        &stamp,
                    )
                    .await;
            }
        }
    }
    Ok(created)
}

// ----------------------------------------------------------------
// connection_request service
// ----------------------------------------------------------------

async fn connections_request(
    state: &AppState,
    claims: &RuntimeToolsClaims,
    input: RequestInput,
) -> Result<Value, ApiError> {
    let ctx = load_run_context(state, claims).await?;
    // Aggregator consent machinery deferred (D6): explicit
    // target/provider inputs receive the verbatim TS denials.
    if input.target_service.is_some() {
        return Err(unprocessable(
            "An explicit target app requires a direct external-provider request",
        ));
    }
    if input.selection_interaction_id.is_some() {
        return Err(ApiError::forbidden(
            "The requested provider cannot connect this app without verified support and a recorded user choice or explicit user request",
        ));
    }
    let inventory = connection_inventory(state, ctx.company_id).await?;
    let configured = if input.service.starts_with("connection:") {
        Uuid::parse_str(&input.service["connection:".len()..])
            .ok()
            .and_then(|id| {
                inventory
                    .connections
                    .iter()
                    .find(|c| c.id == id)
                    .map(|connection| {
                        (
                            connection.clone(),
                            inventory
                                .applications_by_id
                                .get(&connection.application_id)
                                .cloned(),
                            Vec::new(),
                        )
                    })
            })
    } else {
        None
    };
    let resolved = resolve_service(
        &state.store,
        &input.service,
        ctx.company_id,
        &ctx.responsible_user_id,
        ctx.agent_id,
        None,
        configured,
    )
    .await?;
    let access_request =
        build_scoped_access_request(state, &ctx, &resolved.slug, &inventory, &input).await?;
    let ready =
        usable_connection_for_agent(state, &ctx, &resolved.slug, None, None, &inventory, None)
            .await?;
    if let Some(ready_connection) = &ready
        && access_request.is_none()
        && input
            .connection_id
            .is_none_or(|requested| requested == ready_connection.id)
    {
        return Ok(json!({
            "version": 1,
            "service": resolved.slug,
            "state": "ready",
            "connectionId": ready_connection.id.to_string(),
            "interactionId": Value::Null,
            "instruction": format!(
                "{} is connected. Use its installed tools; a native continuation will refresh tools if needed.",
                resolved.name
            ),
        }));
    }
    if access_request.is_none()
        && administrative_denial(state, &ctx, &resolved.slug, &inventory).await?
    {
        return Err(ApiError::forbidden(
            "This agent has no permitted actions for this service. Ask an administrator to review tool permissions; reconnecting will not remove a denial.",
        ));
    }
    // Declined replay via the run's continuation interaction.
    let run_row = state
        .store
        .get_run_context(ctx.company_id, ctx.run_id)
        .await?;
    let outcome_id = run_row
        .and_then(|run| run.context_snapshot)
        .and_then(|snapshot| {
            serde_json::from_str::<Value>(&snapshot)
                .ok()
                .and_then(|value| {
                    value
                        .get("interactionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
        });
    if let Some(outcome_raw) = outcome_id
        && let Ok(outcome_id) = Uuid::parse_str(&outcome_raw)
        && let Some(outcome) = state
            .store
            .get_interaction(ctx.company_id, ctx.issue.id, outcome_id)
            .await?
    {
        let (slug, purpose) = intent_payload_slug_purpose(&outcome);
        if outcome.get("kind").and_then(Value::as_str) == Some("connection_intent")
            && outcome.get("status").and_then(Value::as_str) == Some("rejected")
            && slug.as_deref() == Some(resolved.slug.as_str())
            && purpose.is_none()
        {
            return Err(ApiError::conflict(
                "The user declined this connection. Pursue alternatives; do not request it again in this continuation.",
            ));
        }
    }
    use sha2::Digest;
    let mut idempotency_key = format!(
        "connection-intent:{}:{}:{}",
        ctx.run_id, ctx.responsible_user_id, resolved.slug
    );
    if let Some(access) = &access_request {
        let access_json = serde_json::to_string(access).unwrap_or_default();
        let digest = sha2::Sha256::digest(access_json.as_bytes());
        let digest_hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        idempotency_key.push_str(&format!(":access:{digest_hex}"));
    }
    let interaction = create_intent_card(
        &state.store,
        &ctx,
        &resolved,
        None,
        access_request.as_ref(),
        &idempotency_key,
    )
    .await?;
    if interaction.get("status").and_then(Value::as_str) != Some("pending") {
        return Err(ApiError::conflict(
            "This connection request has already been resolved. Follow its recorded outcome.",
        ));
    }
    let interaction_id = interaction
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    state
        .store
        .log_activity(
            ctx.company_id,
            "agent",
            &ctx.agent_id.to_string(),
            "issue.thread_interaction_created",
            "issue",
            &ctx.issue.id.to_string(),
            Some(ctx.agent_id),
            Some(ctx.run_id),
            &json!({
                "interactionId": interaction_id,
                "interactionKind": "connection_intent",
            }),
        )
        .await?;
    Ok(json!({
        "version": 1,
        "service": resolved.slug,
        "state": "needs_user_action",
        "connectionId": Value::Null,
        "interactionId": interaction_id,
        "instruction": "A connection card was sent to the responsible user. Finish independent work, then yield and wait for continuation. Do not repeat this request.",
    }))
}

// ----------------------------------------------------------------
// Runtime handlers (R2-R5; R1 github lands in chunk E)
// ----------------------------------------------------------------

const TOOL_DEFINITIONS_JSON: &str = include_str!("connection_tool_definitions.json");

fn tool_definitions() -> Value {
    serde_json::from_str(TOOL_DEFINITIONS_JSON).unwrap_or(Value::Null)
}

fn result_content(value: &Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string(value).unwrap_or_default() }],
        "structuredContent": value,
    })
}

async fn mcp_runtime_tools_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let claims = runtime_claims(
        &state,
        &headers,
        CONNECTION_INTENTS_SCOPE,
        "Runtime tools token is missing, invalid, or expired",
    )?;
    load_run_context(&state, &claims).await?;
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    response
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static("POST"));
    Ok(response)
}

async fn mcp_runtime_tools_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let claims = runtime_claims(
        &state,
        &headers,
        CONNECTION_INTENTS_SCOPE,
        "Runtime tools token is missing, invalid, or expired",
    )?;
    load_run_context(&state, &claims).await?;
    let request = body
        .as_ref()
        .map(|Json(value)| value.clone())
        .unwrap_or_else(|| json!({}));
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match method {
        "initialize" => Ok(json_response(
            StatusCode::OK,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "paperclip-runtime-tools", "version": "1" },
                },
            }),
        )),
        "notifications/initialized" => {
            let mut response = Response::new(axum::body::Body::empty());
            *response.status_mut() = StatusCode::ACCEPTED;
            Ok(response)
        }
        "tools/list" => Ok(json_response(
            StatusCode::OK,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() },
            }),
        )),
        "tools/call" => {
            let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match name.as_str() {
                "connections_search" => {
                    let input = parse_search_body(&arguments)?;
                    let value = connections_search(
                        &state,
                        &claims,
                        &input.query,
                        input.retry_provider_choice,
                    )
                    .await?;
                    Ok(json_response(
                        StatusCode::OK,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result_content(&value),
                        }),
                    ))
                }
                "connection_request" => {
                    let input = parse_request_body(&arguments)?;
                    let value = connections_request(&state, &claims, input).await?;
                    Ok(json_response(
                        StatusCode::OK,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result_content(&value),
                        }),
                    ))
                }
                _ => Ok(json_response(
                    StatusCode::NOT_FOUND,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("Unknown tool: {name}") },
                    }),
                )),
            }
        }
        _ => Ok(json_response(
            StatusCode::NOT_FOUND,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Unknown method" },
            }),
        )),
    }
}

async fn runtime_search_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    // TS order quirk: schema parse BEFORE auth (D4).
    let raw = body
        .as_ref()
        .map(|Json(value)| value.clone())
        .unwrap_or_else(|| json!({}));
    let input = parse_search_body(&raw)?;
    let claims = runtime_claims(
        &state,
        &headers,
        CONNECTION_INTENTS_SCOPE,
        "Runtime tools token is missing, invalid, or expired",
    )?;
    let value =
        connections_search(&state, &claims, &input.query, input.retry_provider_choice).await?;
    Ok(json_response(StatusCode::OK, value))
}

async fn runtime_request_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let raw = body
        .as_ref()
        .map(|Json(value)| value.clone())
        .unwrap_or_else(|| json!({}));
    let input = parse_request_body(&raw)?;
    let claims = runtime_claims(
        &state,
        &headers,
        CONNECTION_INTENTS_SCOPE,
        "Runtime tools token is missing, invalid, or expired",
    )?;
    let value = connections_request(&state, &claims, input).await?;
    Ok(json_response(StatusCode::OK, value))
}

// ----------------------------------------------------------------
// GitHub managed identity (TS git-credentials.ts selection +
// github-operation-credentials.ts resolveCaptured; plan D15:
// lazy OAuth refresh skipped, summary persistence skipped,
// identityContextId pinned to the run id with revision 1)
// ----------------------------------------------------------------

struct GithubSelection {
    configured: bool,
    identity_source: Option<&'static str>,
    grant: Option<paperclip_db::ConnectionGrantRow>,
    error: Option<String>,
}

fn source_template_key_is_github(connection: &ToolConnectionRow) -> bool {
    let from = |text: &str| {
        serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|value| {
                value
                    .get("sourceTemplateKey")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|key| key == "github")
    };
    from(&connection.config) || from(&connection.transport_config)
}

fn grant_tenant(grant: &paperclip_db::ConnectionGrantRow) -> Value {
    serde_json::from_str(&grant.provider_tenant).unwrap_or(Value::Null)
}

fn tenant_github_user_id(grant: &paperclip_db::ConnectionGrantRow) -> Option<String> {
    grant_tenant(grant)
        .get("github")
        .and_then(|github| github.get("userId"))
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn access_ref_secret_id(grant: &paperclip_db::ConnectionGrantRow) -> Option<String> {
    let refs: Value = serde_json::from_str(&grant.credential_secret_refs).ok()?;
    refs.as_array()?.iter().find_map(|entry| {
        (entry.get("configPath").and_then(Value::as_str) == Some("oauth.access_token"))
            .then(|| entry.get("secretId").and_then(Value::as_str))
            .flatten()
            .map(str::to_owned)
    })
}

type GrantVec = Vec<paperclip_db::ConnectionGrantRow>;

async fn shared_agent_grant_ids(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
    per_agent_connections: &[Uuid],
) -> Result<(HashSet<String>, HashSet<String>), ApiError> {
    let mut grant_ids: HashSet<String> = HashSet::new();
    let mut connection_ids: HashSet<String> = HashSet::new();
    if per_agent_connections.is_empty() {
        return Ok((grant_ids, connection_ids));
    }
    let mut grants: GrantVec = Vec::new();
    for connection_id in per_agent_connections {
        grants.extend(
            state
                .store
                .list_connection_grants(company_id, *connection_id)
                .await?,
        );
    }
    let ids: Vec<String> = grants.iter().map(|grant| grant.id.clone()).collect();
    let delegations = state
        .store
        .list_connection_grant_delegations(company_id, &ids)
        .await?;
    let agent_text = agent_id.to_string();
    let by_id: HashMap<&str, &paperclip_db::ConnectionGrantRow> = grants
        .iter()
        .map(|grant| (grant.id.as_str(), grant))
        .collect();
    for delegation in delegations.iter().filter(|row| row.agent_id == agent_text) {
        if let Some(grant) = by_id.get(delegation.grant_id.as_str())
            && grant.kind == "agent"
        {
            grant_ids.insert(grant.id.clone());
            connection_ids.insert(grant.connection_id.clone());
        }
    }
    Ok((grant_ids, connection_ids))
}

/// TS `resolveManagedGitHubIdentitySelection` (git-credentials.ts:373):
/// dedicated > personal > standing-delegated, same-account ambiguity
/// collapse, availability/health/created_at pick order.
async fn resolve_github_identity_selection(
    state: &AppState,
    company_id: Uuid,
    agent_id: Option<Uuid>,
    responsible_user_id: Option<&str>,
    allow_standing_delegation: bool,
    explicit_grant_id: Option<&str>,
    exclude_grant_id: Option<&str>,
) -> Result<GithubSelection, ApiError> {
    let unconfigured = GithubSelection {
        configured: false,
        identity_source: None,
        grant: None,
        error: None,
    };
    let all_connections = state.store.list_tool_connections(company_id).await?;
    let github_connections: Vec<ToolConnectionRow> = all_connections
        .into_iter()
        .filter(source_template_key_is_github)
        .collect();
    if github_connections.is_empty() {
        return Ok(unconfigured);
    }
    let per_agent_ids: Vec<Uuid> = github_connections
        .iter()
        .filter(|connection| connection.credential_policy == "per_agent")
        .map(|connection| connection.id)
        .collect();
    let (shared_grant_ids, shared_connection_ids) = match agent_id {
        Some(agent) => shared_agent_grant_ids(state, company_id, agent, &per_agent_ids).await?,
        None => (HashSet::new(), HashSet::new()),
    };
    let mut eligible: HashSet<String> = HashSet::new();
    for connection in &github_connections {
        let id_text = connection.id.to_string();
        if shared_connection_ids.contains(&id_text) {
            eligible.insert(id_text);
            continue;
        }
        let installs = state
            .store
            .list_connection_installs(company_id, connection.id)
            .await?;
        let installed = installs.iter().any(|install| {
            (install.target_type == "company" && install.target_id == company_id.to_string())
                || (install.target_type == "agent"
                    && agent_id.is_some_and(|agent| install.target_id == agent.to_string()))
        });
        if installed {
            eligible.insert(id_text);
        }
    }
    if eligible.is_empty() {
        return Ok(unconfigured);
    }
    let mut grants: GrantVec = Vec::new();
    for connection in &github_connections {
        if !eligible.contains(&connection.id.to_string()) {
            continue;
        }
        for grant in state
            .store
            .list_connection_grants(company_id, connection.id)
            .await?
        {
            if (grant.kind == "agent" || grant.kind == "user")
                && explicit_grant_id.is_none_or(|explicit| grant.id == explicit)
            {
                grants.push(grant);
            }
        }
    }
    let agent_text = agent_id.map(|agent| agent.to_string());
    let own_dedicated: GrantVec = grants
        .iter()
        .filter(|grant| {
            grant.kind == "agent"
                && agent_text.is_some()
                && grant.subject_agent_id.as_deref() == agent_text.as_deref()
        })
        .cloned()
        .collect();
    let shared_dedicated: GrantVec = if !own_dedicated.is_empty() || agent_id.is_none() {
        Vec::new()
    } else {
        grants
            .iter()
            .filter(|grant| grant.kind == "agent" && shared_grant_ids.contains(&grant.id))
            .cloned()
            .collect()
    };
    let live_shared: GrantVec = shared_dedicated
        .iter()
        .filter(|grant| grant.status == "active")
        .cloned()
        .collect();
    let dedicated: GrantVec = if !own_dedicated.is_empty() {
        own_dedicated
    } else if !live_shared.is_empty() {
        live_shared
    } else {
        shared_dedicated
    };
    let identity_source: &'static str = if dedicated.is_empty() {
        "personal"
    } else {
        "dedicated"
    };
    let personal: GrantVec = match responsible_user_id {
        Some(user) => grants
            .iter()
            .filter(|grant| grant.kind == "user" && grant.subject_user_id.as_deref() == Some(user))
            .cloned()
            .collect(),
        None => Vec::new(),
    };
    let delegated: GrantVec =
        if allow_standing_delegation && responsible_user_id.is_none() && agent_id.is_some() {
            let ids: Vec<String> = grants.iter().map(|grant| grant.id.clone()).collect();
            let rows = state
                .store
                .list_connection_grant_delegations(company_id, &ids)
                .await?;
            let delegated_ids: HashSet<String> = rows
                .iter()
                .filter(|row| agent_text.as_deref() == Some(row.agent_id.as_str()))
                .map(|row| row.grant_id.clone())
                .collect();
            grants
                .iter()
                .filter(|grant| grant.kind == "user" && delegated_ids.contains(&grant.id))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
    let candidates: GrantVec = if !dedicated.is_empty() {
        dedicated
    } else if !personal.is_empty() {
        personal
    } else {
        delegated
    };
    let github_user_ids: Vec<Option<String>> =
        candidates.iter().map(tenant_github_user_id).collect();
    let distinct_accounts: HashSet<&String> = github_user_ids.iter().flatten().collect();
    if candidates.is_empty()
        || (candidates.len() > 1
            && (github_user_ids.iter().any(Option::is_none) || distinct_accounts.len() != 1))
    {
        return Ok(GithubSelection {
            configured: true,
            identity_source: Some(identity_source),
            grant: None,
            error: Some(
                if candidates.is_empty() {
                    "No managed GitHub identity is available for this run"
                } else {
                    "More than one managed GitHub identity matches this run"
                }
                .to_owned(),
            ),
        });
    }
    // TS hasCredentialRecord: only consulted for multi-candidate pools.
    let mut secrets_by_id: HashMap<String, Option<paperclip_db::SecretRow>> = HashMap::new();
    if candidates.len() > 1 {
        for grant in &candidates {
            if let Some(secret_id) = access_ref_secret_id(grant)
                && !secrets_by_id.contains_key(&secret_id)
            {
                let row = match Uuid::parse_str(&secret_id) {
                    Ok(uuid) => state.store.get_secret(uuid).await?,
                    Err(_) => None,
                };
                secrets_by_id.insert(secret_id, row);
            }
        }
    }
    // Pre-resolve user-secret definitions for multi-candidate pools
    // so the availability predicate stays synchronous.
    let mut definitions_by_id: HashMap<String, Option<paperclip_db::UserSecretDefinitionRow>> =
        HashMap::new();
    if candidates.len() > 1 {
        for grant in &candidates {
            if grant.kind == "user"
                && let Some(secret_id) = access_ref_secret_id(grant)
                && let Some(Some(secret)) = secrets_by_id.get(&secret_id)
                && let Some(definition_id) = secret.user_secret_definition_id.as_deref()
                && !definitions_by_id.contains_key(definition_id)
            {
                let row = match Uuid::parse_str(definition_id) {
                    Ok(uuid) => {
                        state
                            .store
                            .get_user_secret_definition(company_id, uuid)
                            .await?
                    }
                    Err(_) => None,
                };
                definitions_by_id.insert(definition_id.to_owned(), row);
            }
        }
    }
    let has_credential_record =
        |grant: &paperclip_db::ConnectionGrantRow,
         secrets_by_id: &HashMap<String, Option<paperclip_db::SecretRow>>,
         definitions_by_id: &HashMap<String, Option<paperclip_db::UserSecretDefinitionRow>>|
         -> bool {
            if candidates.len() == 1 {
                return true;
            }
            let tenant = grant_tenant(grant);
            let Some(github) = tenant.get("github") else {
                return false;
            };
            let installs_ok = github
                .get("installationCount")
                .and_then(Value::as_i64)
                .is_some_and(|count| count > 0)
                && github
                    .get("repositoryCount")
                    .and_then(Value::as_i64)
                    .is_some_and(|count| count > 0);
            if !installs_ok {
                return false;
            }
            let Some(secret_id) = access_ref_secret_id(grant) else {
                return false;
            };
            let Some(Some(secret)) = secrets_by_id.get(&secret_id) else {
                return false;
            };
            if secret.status != "active" || secret.deleted_at.is_some() {
                return false;
            }
            if grant.kind == "user" {
                if secret.scope != "user"
                    || secret.owner_user_id.as_deref() != grant.subject_user_id.as_deref()
                {
                    return false;
                }
                let Some(definition_id) = secret.user_secret_definition_id.as_deref() else {
                    return false;
                };
                definitions_by_id
                    .get(definition_id)
                    .is_some_and(|row| row.as_ref().is_some_and(|def| def.status == "active"))
            } else {
                secret.scope == "company"
            }
        };
    let connection_for = |grant: &paperclip_db::ConnectionGrantRow| {
        github_connections
            .iter()
            .find(|connection| connection.id.to_string() == grant.connection_id)
    };
    let is_available = |grant: &paperclip_db::ConnectionGrantRow,
                        secrets_by_id: &HashMap<String, Option<paperclip_db::SecretRow>>,
                        definitions_by_id: &HashMap<
        String,
        Option<paperclip_db::UserSecretDefinitionRow>,
    >| {
        grant.status == "active"
            && has_credential_record(grant, secrets_by_id, definitions_by_id)
            && connection_for(grant)
                .is_some_and(|connection| connection.enabled && connection.status == "active")
    };
    let health_rank = |grant: &paperclip_db::ConnectionGrantRow| match connection_for(grant)
        .map(|connection| connection.health_status.as_str())
    {
        Some("ok" | "healthy") => 2,
        Some("unknown") => 1,
        _ => 0,
    };
    // Rank: available, then health, then newest created_at, then id.
    // Availability marks are precomputed while `candidates` is still
    // owned (the predicate borrows its length), then the pool moves.
    let marks: HashMap<String, bool> = {
        let mut marks = HashMap::new();
        for grant in &candidates {
            if Some(grant.id.as_str()) != exclude_grant_id {
                let available = is_available(grant, &secrets_by_id, &definitions_by_id);
                marks.insert(grant.id.clone(), available);
            }
        }
        marks
    };
    let mut pool: GrantVec = candidates
        .into_iter()
        .filter(|grant| Some(grant.id.as_str()) != exclude_grant_id)
        .collect();
    pool.sort_by(|a, b| {
        marks
            .get(&b.id)
            .copied()
            .unwrap_or(false)
            .cmp(&marks.get(&a.id).copied().unwrap_or(false))
            .then_with(|| health_rank(b).cmp(&health_rank(a)))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let Some(grant) = pool.into_iter().next() else {
        return Ok(GithubSelection {
            configured: true,
            identity_source: Some(identity_source),
            grant: None,
            error: Some("No alternative managed GitHub authorization is available".to_owned()),
        });
    };
    let Some(connection) = connection_for(&grant) else {
        return Ok(GithubSelection {
            configured: true,
            identity_source: Some(identity_source),
            grant: None,
            error: Some("The managed GitHub connection is unavailable".to_owned()),
        });
    };
    if !connection.enabled || connection.status != "active" {
        return Ok(GithubSelection {
            configured: true,
            identity_source: Some(identity_source),
            grant: None,
            error: Some("The managed GitHub connection is unavailable".to_owned()),
        });
    }
    if grant.status != "active" {
        return Ok(GithubSelection {
            configured: true,
            identity_source: Some(identity_source),
            grant: None,
            error: Some("The managed GitHub identity must be reconnected".to_owned()),
        });
    }
    Ok(GithubSelection {
        configured: true,
        identity_source: Some(identity_source),
        grant: Some(grant),
        error: None,
    })
}

struct GithubCredential {
    token: String,
    identity_source: &'static str,
    login: String,
    user_id: String,
    connection_id: String,
    grant_id: String,
}

/// TS acquire() inside resolveManagedGitHubCredential (lazy OAuth
/// refresh skipped per plan D15): membership gate for personal
/// owners, tenant completeness, vault decrypt.
async fn acquire_github_credential(
    state: &AppState,
    company_id: Uuid,
    grant: &paperclip_db::ConnectionGrantRow,
) -> Result<Result<GithubCredential, String>, ApiError> {
    if grant.kind == "user"
        && let Some(subject) = grant.subject_user_id.as_deref()
    {
        let membership = state
            .store
            .find_membership(company_id, "user", subject)
            .await?;
        let authorized = membership.is_some_and(|value| {
            value.get("status").and_then(Value::as_str) == Some("active")
                && value
                    .get("membershipRole")
                    .and_then(Value::as_str)
                    .is_some_and(|role| {
                        crate::routes_access::normalize_human_role(role) != "viewer"
                    })
        });
        if !authorized {
            return Ok(Err(
                "The managed GitHub identity owner is not an authorized company member".to_owned(),
            ));
        }
    }
    let tenant = grant_tenant(grant);
    let Some(github) = tenant.get("github") else {
        return Ok(Err("The managed GitHub identity is incomplete".to_owned()));
    };
    let user_id = github
        .get("userId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let login = github
        .get("login")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if access_ref_secret_id(grant).is_none() || user_id.is_empty() || login.is_empty() {
        return Ok(Err("The managed GitHub identity is incomplete".to_owned()));
    }
    let installations = github
        .get("installationCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let repositories = github
        .get("repositoryCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if installations < 1 || repositories < 1 {
        return Ok(Err(
            "The managed GitHub identity no longer has repository access".to_owned(),
        ));
    }
    if grant.kind == "user" {
        let Some(subject) = grant.subject_user_id.as_deref() else {
            return Ok(Err(
                "The personal GitHub credential cannot be resolved".to_owned()
            ));
        };
        let secret_id = access_ref_secret_id(grant).unwrap_or_default();
        let valid = match Uuid::parse_str(&secret_id) {
            Ok(uuid) => match state.store.get_secret(uuid).await? {
                Some(secret) => {
                    secret.user_secret_definition_id.is_some()
                        && secret.owner_user_id.as_deref() == Some(subject)
                }
                None => false,
            },
            Err(_) => false,
        };
        if !valid {
            return Ok(Err("The personal GitHub credential is invalid".to_owned()));
        }
    }
    let Some(token) =
        crate::routes_github_oauth::decrypt_grant_access_token(state, company_id, grant).await
    else {
        return Ok(Err(if grant.kind == "user" {
            "The personal GitHub credential is missing".to_owned()
        } else {
            "GitHub credentials are temporarily unavailable".to_owned()
        }));
    };
    Ok(Ok(GithubCredential {
        token,
        identity_source: if grant.kind == "agent" {
            "dedicated"
        } else {
            "personal"
        },
        login,
        user_id,
        connection_id: grant.connection_id.clone(),
        grant_id: grant.id.clone(),
    }))
}

struct GithubResolution {
    configured: bool,
    identity_source: Option<&'static str>,
    credential: Option<GithubCredential>,
    error: Option<String>,
}

/// TS `resolveManagedGitHubCredential`: selection + acquire, with
/// the same-account alternate retry on acquisition failure.
async fn resolve_managed_github_credential(
    state: &AppState,
    company_id: Uuid,
    agent_id: Option<Uuid>,
    responsible_user_id: Option<&str>,
    allow_standing_delegation: bool,
    explicit_grant_id: Option<&str>,
) -> Result<GithubResolution, ApiError> {
    let selection = resolve_github_identity_selection(
        state,
        company_id,
        agent_id,
        responsible_user_id,
        allow_standing_delegation,
        explicit_grant_id,
        None,
    )
    .await?;
    if !selection.configured {
        return Ok(GithubResolution {
            configured: false,
            identity_source: None,
            credential: None,
            error: None,
        });
    }
    let Some(grant) = selection.grant.clone() else {
        return Ok(GithubResolution {
            configured: true,
            identity_source: selection.identity_source,
            credential: None,
            error: selection.error.clone(),
        });
    };
    let failure = match acquire_github_credential(state, company_id, &grant).await? {
        Ok(credential) => {
            return Ok(GithubResolution {
                configured: true,
                identity_source: selection.identity_source,
                credential: Some(credential),
                error: None,
            });
        }
        Err(error) => GithubResolution {
            configured: true,
            identity_source: selection.identity_source,
            credential: None,
            error: Some(error),
        },
    };
    if explicit_grant_id.is_some() {
        return Ok(failure);
    }
    let alternate = resolve_github_identity_selection(
        state,
        company_id,
        agent_id,
        responsible_user_id,
        allow_standing_delegation,
        None,
        Some(grant.id.as_str()),
    )
    .await?;
    let account_id = tenant_github_user_id(&grant);
    let Some(alternate_grant) = alternate.grant.clone() else {
        return Ok(failure);
    };
    if account_id.is_none()
        || alternate.identity_source != selection.identity_source
        || tenant_github_user_id(&alternate_grant) != account_id
        || alternate_grant.subject_user_id != grant.subject_user_id
        || alternate_grant.subject_agent_id != grant.subject_agent_id
    {
        return Ok(failure);
    }
    match acquire_github_credential(state, company_id, &alternate_grant).await? {
        Ok(credential) => Ok(GithubResolution {
            configured: true,
            identity_source: alternate.identity_source,
            credential: Some(credential),
            error: None,
        }),
        Err(_) => Ok(failure),
    }
}

/// TS usableConnectionForAgent github arm: identity-selected
/// connection must still pass the installed/permitted predicate.
async fn select_github_usable_connection(
    state: &AppState,
    ctx: &RunContext,
    matching: &[ToolConnectionRow],
) -> Result<Option<ToolConnectionRow>, ApiError> {
    if matching.is_empty() {
        return Ok(None);
    }
    let selection = resolve_github_identity_selection(
        state,
        ctx.company_id,
        Some(ctx.agent_id),
        Some(&ctx.responsible_user_id),
        true,
        None,
        None,
    )
    .await?;
    let Some(grant) = selection.grant else {
        return Ok(None);
    };
    let Some(connection) = matching
        .iter()
        .find(|connection| connection.id.to_string() == grant.connection_id)
        .cloned()
    else {
        return Ok(None);
    };
    let (installed_ids, permitted_ids, _, _) =
        crate::routes_tool_profiles::connection_assignments_for_agent(
            state,
            ctx.company_id,
            ctx.agent_id,
            &[connection.id],
        )
        .await?;
    Ok(
        usable_predicate(&connection, &installed_ids, &permitted_ids, "github")
            .then_some(connection),
    )
}

// ----------------------------------------------------------------
// GitHub credential export trust gate (TS loadRunTrustContext /
// allowsGitHubCredentialExport): standard-trust runs only.
// ----------------------------------------------------------------

async fn github_export_authorized(
    state: &AppState,
    company_id: Uuid,
    run: &paperclip_db::RunContextRow,
) -> Result<bool, ApiError> {
    use crate::services::trust_preset::{
        PolicySource, ResolveCoreInput, TrustPresetResolution, is_low_trust_quarantined,
        resolve_core_trust_preset,
    };
    let snapshot: Option<Value> = run
        .context_snapshot
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok());
    let snapshot_text = |key: &str| {
        snapshot
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };
    let issue_raw = snapshot_issue_id(run.context_snapshot.as_deref())
        .or_else(|| run.issue_id.map(|id| id.to_string()));
    let mut issue_policy: Option<Value> = None;
    let mut project_id: Option<Uuid> = None;
    if let Some(raw) = &issue_raw {
        let Ok(issue_id) = Uuid::parse_str(raw) else {
            return Ok(false);
        };
        let issue = match state.store.get_issue(issue_id).await {
            Ok(issue) if issue.company_id == company_id => issue,
            _ => return Ok(false),
        };
        if is_low_trust_quarantined(issue.source_trust.as_ref()) {
            return Ok(false);
        }
        project_id = issue.project_id;
        issue_policy = state
            .store
            .get_issue_execution_policy(issue_id)
            .await
            .ok()
            .flatten();
    }
    if project_id.is_none()
        && let Some(raw) = snapshot_text("projectId")
    {
        match Uuid::parse_str(&raw) {
            Ok(id) => project_id = Some(id),
            Err(_) => return Ok(false),
        }
    }
    let mut project_source: Option<PolicySource> = None;
    if let Some(pid) = project_id {
        match state.store.get_project(pid).await {
            Ok(project) if project.company_id == company_id => {
                let policy = state.store.get_project_execution_policy(pid).await?;
                project_source = Some(PolicySource {
                    company_id: Some(project.company_id),
                    policy,
                });
            }
            _ => return Ok(false),
        }
    }
    let agent = match state.store.get_agent(run.agent_id).await {
        Ok(agent) if agent.company_id == company_id => agent,
        _ => return Ok(false),
    };
    let permissions = state.store.get_agent_permissions(run.agent_id).await?;
    let run_policy = snapshot
        .as_ref()
        .and_then(|value| value.get("executionPolicy"))
        .filter(|value| value.is_object())
        .cloned();
    let resolution = resolve_core_trust_preset(&ResolveCoreInput {
        company_id,
        agent: Some(PolicySource {
            company_id: Some(agent.company_id),
            policy: Some(permissions),
        }),
        project: project_source,
        workspace_source_project: None,
        issue: issue_policy.map(|policy| PolicySource {
            company_id: Some(company_id),
            policy: Some(policy),
        }),
        run: Some(PolicySource {
            company_id: Some(company_id),
            policy: run_policy,
        }),
    });
    Ok(matches!(resolution, TrustPresetResolution::Standard { .. }))
}

const GIT_CREDENTIAL_HELPER: &str = r#"!f() { ok=; proto=; while IFS= read -r l && [ -n "$l" ]; do case "$l" in host=github.com|host=www.github.com) ok=1;; protocol=https) proto=1;; esac; done; if [ "$1" = get ] && [ -n "$ok" ] && [ -n "$proto" ]; then printf 'username=x-access-token\npassword=%s\n' "$PAPERCLIP_GIT_TOKEN"; fi; }; f"#;

/// TS buildGitAuthInvocation env (git-credentials.ts:117).
fn build_git_auth_env(token: &str, identity: Option<(&str, &str)>) -> Value {
    let mut entries: Vec<(String, String)> = vec![
        ("credential.helper".to_owned(), String::new()),
        (
            "credential.https://github.com.helper".to_owned(),
            GIT_CREDENTIAL_HELPER.to_owned(),
        ),
        (
            "credential.https://www.github.com.helper".to_owned(),
            GIT_CREDENTIAL_HELPER.to_owned(),
        ),
        (
            "url.https://github.com/.insteadOf".to_owned(),
            "git@github.com:".to_owned(),
        ),
        (
            "url.https://github.com/.insteadOf".to_owned(),
            "ssh://git@github.com/".to_owned(),
        ),
        (
            "url.https://github.com/.insteadOf".to_owned(),
            "git@www.github.com:".to_owned(),
        ),
        (
            "url.https://github.com/.insteadOf".to_owned(),
            "ssh://git@www.github.com/".to_owned(),
        ),
    ];
    if let Some((user_id, login)) = identity {
        entries.push(("user.name".to_owned(), login.to_owned()));
        entries.push((
            "user.email".to_owned(),
            format!("{user_id}+{login}@users.noreply.github.com"),
        ));
    }
    let mut env = json!({
        "PAPERCLIP_GIT_TOKEN": token,
        "GH_TOKEN": token,
        "GITHUB_TOKEN": token,
        "GIT_TERMINAL_PROMPT": "0",
    });
    if let Some((user_id, login)) = identity {
        let email = format!("{user_id}+{login}@users.noreply.github.com");
        let obj = env.as_object_mut().expect("env object");
        obj.insert("GIT_AUTHOR_NAME".to_owned(), json!(login));
        obj.insert("GIT_AUTHOR_EMAIL".to_owned(), json!(email));
        obj.insert("GIT_COMMITTER_NAME".to_owned(), json!(login));
        obj.insert("GIT_COMMITTER_EMAIL".to_owned(), json!(email));
    }
    let obj = env.as_object_mut().expect("env object");
    obj.insert(
        "GIT_CONFIG_COUNT".to_owned(),
        json!(entries.len().to_string()),
    );
    for (index, (key, value)) in entries.iter().enumerate() {
        obj.insert(format!("GIT_CONFIG_KEY_{index}"), json!(key));
        obj.insert(format!("GIT_CONFIG_VALUE_{index}"), json!(value));
    }
    env
}

/// R1: POST /runtime-tools/github/credentials (TS routes:48-59).
/// Browser-header ban (403) precedes capability verification (401);
/// identity context is pinned to the run (plan D-pinned divergence).
async fn github_credentials_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if headers.contains_key(header::ORIGIN)
        || headers.contains_key(header::COOKIE)
        || headers.contains_key("sec-fetch-site")
    {
        return Err(ApiError::forbidden(
            "GitHub credentials require runtime authentication",
        ));
    }
    let capability = header_text(&headers, "x-paperclip-github-capability")
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| bearer_token(&headers));
    let claims = verify_runtime_tools_token(
        &capability,
        state.runtime_tools_secret.as_deref(),
        &state.config.instance_id,
        GITHUB_CREDENTIALS_SCOPE,
    )
    .ok_or_else(|| ApiError::unauthorized("Invalid GitHub runtime capability"))?;
    let mismatch = || ApiError::forbidden("Runtime tool token does not match its heartbeat run");
    let company_id = Uuid::parse_str(&claims.company_id).map_err(|_| mismatch())?;
    let run_id = Uuid::parse_str(&claims.run_id).map_err(|_| mismatch())?;
    let agent_id = Uuid::parse_str(&claims.sub).map_err(|_| mismatch())?;
    let run = state
        .store
        .get_run_context(company_id, run_id)
        .await?
        .ok_or_else(mismatch)?;
    if run.agent_id != agent_id {
        return Err(mismatch());
    }
    let identity_context_id = run_id.to_string();
    let authorized = github_export_authorized(&state, company_id, &run).await?;
    let result = if !authorized {
        json!({
            "identityContextId": identity_context_id,
            "revision": 1,
            "status": "unavailable",
            "reason": "GitHub credentials are not available to low-trust or unverified executions; use authorized read-only tools.",
            "env": {},
        })
    } else {
        let resolution = resolve_managed_github_credential(
            &state,
            company_id,
            Some(agent_id),
            run.responsible_user_id.as_deref(),
            false,
            None,
        )
        .await?;
        match resolution.credential {
            Some(credential) => {
                let env = build_git_auth_env(
                    &credential.token,
                    Some((&credential.user_id, &credential.login)),
                );
                json!({
                    "identityContextId": identity_context_id,
                    "revision": 1,
                    "status": "available",
                    "source": credential.identity_source,
                    "login": credential.login,
                    "connectionId": credential.connection_id,
                    "grantId": credential.grant_id,
                    "authenticationMode": "managed",
                    "env": env,
                })
            }
            None => json!({
                "identityContextId": identity_context_id,
                "revision": 1,
                "status": if resolution.configured { "unavailable" } else { "absent" },
                "source": resolution.identity_source.unwrap_or("personal"),
                "reason": resolution.error.unwrap_or_else(|| "No GitHub identity connected".to_owned()),
                "env": {},
            }),
        }
    };
    let mut response = json_response(StatusCode::OK, result);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

// ----------------------------------------------------------------
// Board surface helpers (TS routes/connection-intents.ts board
// routes + services/connection-intents.ts loadIntent/updatePhase/
// complete/decline tool branch; plan S2. Deferred substrata:
// savedSetup chat-endpoint handoff, ai managed-agent binding,
// agentSetup lifecycle recheck, satisfied-intent sweep (expired
// retirement), policy decide() inside grantConnectionAgentTools
// (no capability-decide substrate — gallery precedent), and the
// touchIssue stamp on phase updates (no store op).
// ----------------------------------------------------------------

fn intent_not_found() -> ApiError {
    ApiError::not_found("Connection intent not found")
}

fn interaction_text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn intent_payload(interaction: &Value) -> Value {
    interaction.get("payload").cloned().unwrap_or(Value::Null)
}

fn payload_text(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_owned)
}

struct LoadedIntent {
    interaction: Value,
    issue: Issue,
}

async fn load_intent(state: &AppState, raw: &str) -> Result<LoadedIntent, ApiError> {
    let id = Uuid::parse_str(raw).map_err(|_| intent_not_found())?;
    let interaction = state
        .store
        .get_interaction_by_id_unscoped(id)
        .await?
        .ok_or_else(intent_not_found)?;
    if interaction.get("kind").and_then(Value::as_str) != Some("connection_intent") {
        return Err(intent_not_found());
    }
    let issue_raw = interaction_text(&interaction, "issueId").unwrap_or_default();
    let issue_id = Uuid::parse_str(&issue_raw).map_err(|_| intent_not_found())?;
    let issue = state
        .store
        .get_issue(issue_id)
        .await
        .map_err(|_| intent_not_found())?;
    Ok(LoadedIntent { interaction, issue })
}

fn bypass_membership(actor: &Actor) -> bool {
    matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } | Actor::Board {
            instance_admin: true,
            ..
        }
    )
}

fn addressed_user(actor: &Actor) -> String {
    actor
        .browser_user_id()
        .map(|id| id.to_string())
        .unwrap_or_else(|| "local-board".to_owned())
}

/// TS addressedIntent: board actor, load, company access, then the
/// addressee fence with the route-level message.
async fn addressed_intent(
    state: &AppState,
    actor: &Actor,
    raw: &str,
) -> Result<(LoadedIntent, String), ApiError> {
    actor.require_board()?;
    let loaded = load_intent(state, raw).await?;
    // Hidden first: refusing a viewer's write would admit it exists.
    if actor.can_access_company(loaded.issue.company_id)
        && !crate::services::authorization::issue_readable(&state.store, actor, &loaded.issue)
            .await?
    {
        return Err(intent_not_found());
    }
    actor.require_company(loaded.issue.company_id)?;
    let user_id = addressed_user(actor);
    if interaction_text(&loaded.interaction, "addresseeUserId").as_deref() != Some(user_id.as_str())
    {
        return Err(ApiError::forbidden(
            "Only the addressed user can act on this connection request",
        ));
    }
    Ok((loaded, user_id))
}

async fn can_manage_connections(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<bool, ApiError> {
    if bypass_membership(actor) {
        return Ok(true);
    }
    let membership = crate::routes_tool_gallery::board_membership(state, actor, company_id).await?;
    crate::routes_tool_gallery::is_manager_quiet(state, actor, company_id, &membership).await
}

/// TS assertCurrentUserWriteAccess (raw role compare, no
/// normalization — the service reads membershipRole verbatim).
async fn assert_write_access(
    state: &AppState,
    company_id: Uuid,
    user_id: &str,
    bypass: bool,
) -> Result<(), ApiError> {
    if bypass {
        return Ok(());
    }
    let membership = state
        .store
        .find_membership(company_id, "user", user_id)
        .await?;
    let authorized = membership.is_some_and(|value| {
        value.get("status").and_then(Value::as_str) == Some("active")
            && value
                .get("membershipRole")
                .and_then(Value::as_str)
                .is_some_and(|role| !role.is_empty() && role != "viewer")
    });
    if !authorized {
        return Err(ApiError::forbidden(
            "Addressed user is no longer authorized for company write access",
        ));
    }
    Ok(())
}

fn interaction_id_of(loaded: &LoadedIntent) -> Result<Uuid, ApiError> {
    Uuid::parse_str(&interaction_text(&loaded.interaction, "id").unwrap_or_default())
        .map_err(|_| intent_not_found())
}

/// TS issueThreadInteractionResolutionError detailed 409s
/// (getPendingInteractionForResolution terminal mapping).
fn terminal_interaction_error(loaded: &LoadedIntent) -> ApiError {
    let outcome = loaded
        .interaction
        .get("result")
        .and_then(|result| result.get("outcome"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let (code, message) = match outcome.as_str() {
        "stale_target" => ("interaction_stale_target", "Interaction target is stale"),
        "superseded_by_comment" | "superseded_by_newer_request" => {
            ("interaction_superseded", "Interaction has been superseded")
        }
        "issue_closed" => (
            "interaction_issue_closed",
            "Interaction is no longer actionable because the issue is closed",
        ),
        _ => (
            "interaction_already_resolved",
            "Interaction has already been resolved",
        ),
    };
    ApiError::detailed(StatusCode::CONFLICT, message, code, json!({}))
}

fn issue_closed_error() -> ApiError {
    ApiError::detailed(
        StatusCode::CONFLICT,
        "Interaction is no longer actionable because the issue is closed",
        "interaction_issue_closed",
        json!({}),
    )
}

/// Pending gate shared by phase/decline (TS
/// getPendingInteractionForResolution order: closed issue first).
fn require_pending(loaded: &LoadedIntent) -> Result<(), ApiError> {
    if matches!(
        loaded.issue.status,
        IssueStatus::Done | IssueStatus::Cancelled
    ) {
        return Err(issue_closed_error());
    }
    if loaded.interaction.get("status").and_then(Value::as_str) != Some("pending") {
        return Err(terminal_interaction_error(loaded));
    }
    Ok(())
}

fn codec_db_err(err: sqlx::Error) -> ApiError {
    ApiError::from(paperclip_db::StoreError::Database(err))
}

/// Atomic resolve + delivery outbox insert (TS
/// resolveConnectionIntent transaction; the lock/notify legs have
/// no counterpart in the single-writer store).
async fn resolve_intent(
    state: &AppState,
    loaded: &LoadedIntent,
    new_status: &str,
    result: &Value,
    user_id: &str,
) -> Result<Value, ApiError> {
    let interaction_id = interaction_id_of(loaded)?;
    let stamp = rfc3339_now();
    let mut tx = state.store.begin_write().await?;
    let claimed = paperclip_db::Store::claim_interaction_resolution_tx(
        &mut tx,
        loaded.issue.company_id,
        loaded.issue.id,
        interaction_id,
        new_status,
        &result.to_string(),
        None,
        None,
        Some(user_id.to_owned()),
        &stamp,
    )
    .await?;
    if claimed.is_none() {
        return Err(ApiError::conflict("Interaction has already been resolved"));
    }
    paperclip_db::Store::insert_connection_intent_delivery_tx(
        &mut tx,
        loaded.issue.company_id,
        interaction_id,
        &stamp,
    )
    .await?;
    tx.commit().await.map_err(codec_db_err)?;
    state
        .store
        .get_interaction(loaded.issue.company_id, loaded.issue.id, interaction_id)
        .await?
        .ok_or_else(|| ApiError::internal("resolved connection intent missing"))
}

fn rfc3339_plus_seconds(seconds: i64) -> String {
    (time::OffsetDateTime::now_utc() + time::Duration::seconds(seconds))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Route-authored synchronous delivery (TS tryDeliver: errors are
/// swallowed and the row stays due after its 60s lease; no sweep
/// worker in this slice).
async fn try_deliver_connection_intent(state: &AppState, interaction_id: Uuid) {
    if let Err(err) = deliver_connection_intent(state, interaction_id).await {
        tracing::error!(
            %err,
            %interaction_id,
            "connection intent delivery failed; row remains due after lease"
        );
    }
}

async fn deliver_connection_intent(state: &AppState, interaction_id: Uuid) -> Result<(), ApiError> {
    let Some(interaction) = state
        .store
        .get_interaction_by_id_unscoped(interaction_id)
        .await?
    else {
        return Ok(());
    };
    let company_id =
        Uuid::parse_str(&interaction_text(&interaction, "companyId").unwrap_or_default())
            .map_err(|_| ApiError::internal("delivery company missing"))?;
    let issue_id = Uuid::parse_str(&interaction_text(&interaction, "issueId").unwrap_or_default())
        .map_err(|_| ApiError::internal("delivery issue missing"))?;
    let now = rfc3339_now();
    let Some(_claimed) = state
        .store
        .claim_connection_intent_delivery(
            company_id,
            interaction_id,
            &now,
            &rfc3339_plus_seconds(60),
        )
        .await?
    else {
        return Ok(());
    };
    let settle = |state: &AppState| {
        let state = state.clone();
        async move {
            state
                .store
                .settle_connection_intent_delivery(company_id, interaction_id, &rfc3339_now())
                .await
                .map_err(ApiError::from)
        }
    };
    let status = interaction_text(&interaction, "status").unwrap_or_default();
    let payload = intent_payload(&interaction);
    // Expired-retirement (satisfied-intent sweep) is deferred: any
    // non-accepted/rejected status settles without a wake.
    if status != "accepted" && status != "rejected" {
        return settle(state).await;
    }
    let issue = match state.store.get_issue(issue_id).await {
        Ok(issue) => issue,
        Err(_) => return settle(state).await,
    };
    let requesting_text = payload_text(&payload, "requestingAgentId").unwrap_or_default();
    if matches!(issue.status, IssueStatus::Done | IssueStatus::Cancelled)
        || issue.assignee_agent_id.map(|id| id.to_string()) != Some(requesting_text.clone())
    {
        return settle(state).await;
    }
    let addressee = interaction_text(&interaction, "addresseeUserId");
    if addressee.as_deref() != Some("local-board") {
        let authorized = match addressee.as_deref() {
            Some(user) => {
                let membership = state
                    .store
                    .find_membership(company_id, "user", user)
                    .await?;
                membership.is_some_and(|value| {
                    value.get("status").and_then(Value::as_str) == Some("active")
                        && value
                            .get("membershipRole")
                            .and_then(Value::as_str)
                            .is_some_and(|role| !role.is_empty() && role != "viewer")
                })
            }
            None => false,
        };
        if !authorized {
            return settle(state).await;
        }
    }
    let is_for_ai = payload_text(&payload, "purpose").as_deref() == Some("ai");
    if status == "accepted" && is_for_ai {
        let person = addressee.clone().unwrap_or_default();
        let ready = match managed_by(state, &issue, &interaction, &payload).await? {
            Some(managed) => {
                let person = (person.as_str(), state.config.is_local_trusted());
                managed.usable(&state.store, person, false).await?
            }
            None => None,
        };
        // It waits for the account, as below.
        if ready.is_none() {
            return Ok(());
        }
    } else if status == "accepted" && payload.get("agentSetup") != Some(&Value::Bool(true)) {
        let Some(requesting_agent) = Uuid::parse_str(&requesting_text).ok() else {
            return settle(state).await;
        };
        let slug = payload_text(&payload, "serviceSlug").unwrap_or_default();
        let purpose = payload_text(&payload, "purpose");
        let inventory = connection_inventory(state, company_id).await?;
        let ctx = RunContext {
            company_id,
            run_id: Uuid::parse_str(
                &interaction_text(&interaction, "sourceRunId").unwrap_or_default(),
            )
            .unwrap_or_else(|_| Uuid::nil()),
            agent_id: requesting_agent,
            responsible_user_id: addressee.clone().unwrap_or_default(),
            issue: issue.clone(),
        };
        let ready = usable_connection_for_agent(
            state,
            &ctx,
            &slug,
            purpose.as_deref(),
            None,
            &inventory,
            None,
        )
        .await?;
        if ready.is_none() {
            // Not ready yet: stay leased-unsettled for a later retry
            // (TS returns without settling; no sweep worker here).
            return Ok(());
        }
    }
    if payload.get("agentSetup") == Some(&Value::Bool(true)) {
        // Lifecycle recheck substrate deferred (plan S2): settle
        // without a wake, matching TS decline/stale settlement.
        return settle(state).await;
    }
    if !matches!(
        issue.status,
        IssueStatus::InProgress | IssueStatus::InReview
    ) {
        return Ok(());
    }
    let assignee = issue
        .assignee_agent_id
        .ok_or_else(|| ApiError::internal("delivery assignee missing after readiness gate"))?;
    let actor_id = interaction_text(&interaction, "resolvedByUserId")
        .or_else(|| addressee.clone())
        .unwrap_or_default();
    let mut wake_payload = json!({
        "issueId": issue.id.to_string(),
        "interactionId": interaction_id.to_string(),
        "interactionKind": "connection_intent",
        "interactionStatus": status,
        "mutation": "interaction",
        "wakeReason": "issue_commented",
        "source": "connection_intent.resolved",
    });
    if is_for_ai {
        wake_payload["forceFreshSession"] = json!(true);
    } else {
        wake_payload["refreshTools"] = json!(true);
    }
    if let Some(resolved_at) = interaction_text(&interaction, "resolvedAt")
        && !resolved_at.is_empty()
    {
        wake_payload["interactionResolvedAt"] = json!(resolved_at);
    }
    let idempotency_key = format!("connection-intent:{interaction_id}:{status}");
    let woken = state
        .store
        .enqueue_wakeup(
            company_id,
            assignee,
            Some(issue.id),
            "automation",
            Some("system"),
            &wake_payload,
            Some(&idempotency_key),
            Some("user"),
            Some(&actor_id),
        )
        .await;
    match woken {
        // An agent that nobody starts reads the answer by itself.
        Ok(_) | Err(paperclip_db::StoreError::NotStartedByOthers) => {}
        Err(err) => return Err(err.into()),
    }
    // Enqueue is idempotent-replay safe (existing durable wake
    // returns its run), so success settles the delivery.
    settle(state).await
}

// ----------------------------------------------------------------
// Board handlers (R6-R9)
// ----------------------------------------------------------------

fn is_guid_text(text: &str) -> bool {
    Uuid::parse_str(text).is_ok()
}

/// TS setupAccess shape (strict): {connectionId guid, access:
/// "all_agents" | {agentIds: guid[] max 250}}.
fn parse_setup_access(value: Option<&Value>) -> Result<Option<Value>, ApiError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Err(validation_error());
    }
    let map = value.as_object().ok_or_else(validation_error)?;
    reject_unknown_keys(map, &["connectionId", "access"])?;
    let connection_id = map
        .get("connectionId")
        .and_then(Value::as_str)
        .filter(|text| is_guid_text(text))
        .ok_or_else(validation_error)?;
    let access = map.get("access").ok_or_else(validation_error)?;
    match access.as_str() {
        Some("all_agents") => {}
        None => {
            let access_map = access.as_object().ok_or_else(validation_error)?;
            reject_unknown_keys(access_map, &["agentIds"])?;
            let ids = access_map
                .get("agentIds")
                .and_then(Value::as_array)
                .ok_or_else(validation_error)?;
            if ids.len() > 250
                || ids
                    .iter()
                    .any(|id| id.as_str().is_none_or(|text| !is_guid_text(text)))
            {
                return Err(validation_error());
            }
        }
        Some(_) => return Err(validation_error()),
    }
    let _ = connection_id;
    Ok(Some(value.clone()))
}

fn setup_access_agent_ids(setup_access: &Value) -> Option<Vec<String>> {
    let access = setup_access.get("access")?;
    if access.as_str() == Some("all_agents") {
        return None;
    }
    access.get("agentIds")?.as_array().map(|ids| {
        ids.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

/// TS assertAgentConnectionInstallAccess existence leg (the
/// capability decide has no Rust substrate — gallery precedent).
async fn assert_agent_install_access(
    state: &AppState,
    company_id: Uuid,
    agent_ids: &[String],
) -> Result<(), ApiError> {
    let mut seen: HashSet<&str> = HashSet::new();
    for agent_text in agent_ids {
        if !seen.insert(agent_text.as_str()) {
            continue;
        }
        let agent_id = Uuid::parse_str(agent_text).map_err(|_| validation_error())?;
        let exists = state
            .store
            .get_agent(agent_id)
            .await
            .map(|agent| agent.company_id == company_id)
            .unwrap_or(false);
        if !exists {
            return Err(ApiError::forbidden(
                "The target agent is not available in this company",
            ));
        }
    }
    Ok(())
}

fn gallery_methods_for_slug(slug: &str) -> Option<Value> {
    crate::routes_tool_gallery::gallery_apps()
        .iter()
        .find(|app| app_slug_of(app) == Some(slug))
        .and_then(|app| app.get("methods").cloned())
}

fn app_slug_of(app: &Value) -> Option<&str> {
    app.get("slug").and_then(Value::as_str)
}

/// What the agent of a request works with, as long as that is what was asked
/// for.
async fn managed_by(
    state: &AppState,
    task: &Issue,
    interaction: &Value,
    payload: &Value,
) -> Result<Option<Managed>, ApiError> {
    let agent = payload_text(payload, "requestingAgentId").and_then(|id| id.parse().ok());
    let service = payload_text(payload, "serviceSlug");
    let (Some(agent), Some(service)) = (agent, service) else {
        return Ok(None);
    };
    let run = interaction_text(interaction, "sourceRunId").and_then(|id| id.parse().ok());
    let which = (task.company_id, agent, run);
    account_requests::managed(&state.store, which, Some(&service)).await
}

const AI_CHANGED: &str = "The agent’s AI configuration changed. Start a new execution.";

/// The answer for an account of an AI provider: which one would do, and what
/// is wrong with the one there is.
async fn ai_setup_options(
    state: &AppState,
    actor: &Actor,
    loaded: &LoadedIntent,
    payload: &Value,
    person: &str,
) -> Result<Value, ApiError> {
    let managed = managed_by(state, &loaded.issue, &loaded.interaction, payload).await?;
    let managed = managed.ok_or_else(|| ApiError::conflict(AI_CHANGED))?;
    let (store, company) = (&state.store, loaded.issue.company_id);
    let service = catalog_entry(managed.named.provider(), None).0;
    let agent = managed.agent.id;
    let app = resolve_service(store, service, company, person, agent, Some("ai"), None).await?;
    let is_local = state.config.is_local_trusted();
    let usable = managed
        .usable(store, (person, is_local), managed.is_new)
        .await?;
    let connections = store.list_tool_connections(company).await?;
    let usable = usable.map(|chosen| chosen.ids().0.to_owned());
    let existing: Vec<Value> = connections
        .iter()
        .filter(|one| Some(one.id.to_string()) == usable)
        .map(|one| {
            json!({
                "id": one.id.to_string(),
                "applicationId": one.application_id.to_string(),
                "name": one.name,
                "status": one.status,
                "enabled": one.enabled,
            })
        })
        .collect();
    let state_now = if existing.is_empty() {
        "available"
    } else {
        "needs_user_action"
    };
    let mut told = json!({
        "version": 1,
        "interaction": loaded.interaction,
        "service": {
            "service": app.slug,
            "name": app.name,
            "description": app.description,
            "logoUrl": app.logo_url,
            "methods": gallery_methods_for_slug(service).unwrap_or_else(|| json!([])),
            "source": app.source,
            "state": state_now,
            "connectionId": Value::Null,
        },
        "existingConnections": existing,
        "requestedAgentId": agent.to_string(),
        "aiConnection": managed.binding,
    });
    if managed.is_new {
        told["aiConnectionRequiresAdoption"] = json!(true);
    }
    let accounts = visible_accounts(store, company, person).await?;
    let is_it = |account: &&Value| match &managed.named {
        Named::OfPerson { provider } => {
            account["provider"] == provider.as_str() && account["isDefault"] == true
        }
        Named::One { grant, .. } => account["grantId"] == grant.to_string(),
    };
    if let Some(account) = accounts.iter().find(is_it) {
        let rows = store.list_ai_connection_rows(company).await?;
        let row = rows
            .iter()
            .find(|row| account["grantId"] == row.grant_id.as_str());
        // A shared one can only be signed in to again by whoever made it.
        let is_theirs =
            row.is_some_and(|row| row.grant_created_by_user_id.as_deref() == Some(person));
        let may = match account["ownership"] == "personal" {
            true => account["ownerUserId"] == person,
            false => can_manage_connections(state, actor, company).await?,
        };
        told["aiRepair"] = json!({ "connection": account, "canReconnect": is_theirs && may });
    }
    Ok(told)
}

/// Let an agent use a connection, beside those that may already.
async fn install_for(
    state: &AppState,
    company: Uuid,
    connection: Uuid,
    agent: Uuid,
    by: &str,
) -> Result<(), ApiError> {
    let installs = state.store.list_connection_installs(company, connection);
    let mut all: Vec<(String, String)> = installs
        .await?
        .into_iter()
        .map(|install| (install.target_type, install.target_id))
        .collect();
    let agent = ("agent".to_owned(), agent.to_string());
    if all.contains(&agent) || all.iter().any(|(kind, _)| kind == "company") {
        return Ok(());
    }
    all.push(agent);
    let store = &state.store;
    store
        .replace_connection_installs(company, connection, &all, None, Some(by))
        .await?;
    Ok(())
}

/// Have the agent go on with this account, which has to be the one that it
/// works with.
async fn complete_with_account(
    state: &AppState,
    loaded: &LoadedIntent,
    managed: &Managed,
    connection: Uuid,
    user_id: &str,
) -> Result<Value, ApiError> {
    let company = loaded.issue.company_id;
    let person = (user_id, state.config.is_local_trusted());
    let id = connection.to_string();
    let is_it = |chosen: &Chosen| chosen.ids().0 == id;
    if matches!(managed.named, Named::OfPerson { .. }) {
        let own = managed.usable(&state.store, person, true).await?;
        if !own.as_ref().is_some_and(is_it) {
            return Err(ApiError::conflict(
                "Choose this account as your personal default in Connections first",
            ));
        }
        install_for(state, company, connection, managed.agent.id, user_id).await?;
    }
    let now = managed.usable(&state.store, person, false).await?;
    if !now.as_ref().is_some_and(is_it) {
        return Err(ApiError::conflict(
            "This is not the account selected for the agent",
        ));
    }
    let result = json!({ "version": 1, "outcome": "connected", "connectionId": id });
    resolve_intent(state, loaded, "accepted", &result, user_id).await
}

async fn note_connected(
    state: &AppState,
    loaded: &LoadedIntent,
    interaction: &Value,
    user_id: &str,
) -> Result<(), ApiError> {
    let details = json!({
        "interactionId": interaction_id_of(loaded)?.to_string(),
        "connectionId": interaction["result"]["connectionId"],
        "requestingAgentId": interaction["payload"]["requestingAgentId"],
    });
    let (company, task) = (loaded.issue.company_id, loaded.issue.id.to_string());
    let action = "issue.connection_intent_connected";
    let store = &state.store;
    store
        .log_activity(
            company, "user", user_id, action, "issue", &task, None, None, &details,
        )
        .await?;
    Ok(())
}

/// `POST /api/agents/{id}/connection-intents/{interactionId}/adopt`: have an
/// agent that worked with the sign-in of the host work with an account of
/// whoever it works for, once it has said hello with that.
pub(crate) async fn adopt_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((agent, raw_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let connection = parse_complete_body(&body)?;
    let agent = Uuid::parse_str(&agent).map_err(|_| validation_error())?;
    let (loaded, user_id) = addressed_intent(&state, &actor, &raw_id).await?;
    let company = loaded.issue.company_id;
    let payload = intent_payload(&loaded.interaction);
    if payload_text(&payload, "requestingAgentId") != Some(agent.to_string()) {
        return Err(intent_not_found());
    }
    assert_company_permission(&state, &actor, company, "agents:configure").await?;
    let bypass = bypass_membership(&actor);
    assert_write_access(&state, company, &user_id, bypass).await?;
    let interaction_id = interaction_id_of(&loaded)?;
    let is_done = loaded.interaction["status"] == "accepted"
        && loaded.interaction["result"]["connectionId"] == connection.to_string();
    if is_done {
        try_deliver_connection_intent(&state, interaction_id).await;
        return Ok(json_response(StatusCode::OK, loaded.interaction));
    }
    require_pending(&loaded)?;
    let changed = || {
        ApiError::conflict("The agent’s AI configuration changed. Reload the task and try again.")
    };
    let managed = managed_by(&state, &loaded.issue, &loaded.interaction, &payload).await?;
    let managed = managed.filter(|managed| managed.is_new && payload["purpose"] == "ai");
    let managed = managed.ok_or_else(changed)?;
    let require_task = |loaded: &LoadedIntent| match loaded.issue.assignee_agent_id {
        Some(assignee) if assignee == agent => Ok(()),
        _ => Err(ApiError::conflict(
            "Connection request no longer belongs to an active task",
        )),
    };
    require_task(&loaded)?;
    let owner = owner_of(&state, &managed.agent);
    // Whoever may not change these settings gets none of what they hide.
    require_host_right(&actor, &owner, &managed.agent.adapter_config)?;
    let person = (user_id.as_str(), state.config.is_local_trusted());
    let own = managed.usable(&state.store, person, true).await?;
    if own.is_none_or(|own| own.ids().0 != connection.to_string()) {
        return Err(ApiError::conflict(
            "This is no longer the selected account. Reload the task and try again.",
        ));
    }
    let before = settings_as_read(&state, &managed.agent).await?;
    // Filed first, as it starts a program.
    let tested = json!({
        "adapterType": managed.agent.adapter_type.as_str(),
        "connectionIntentId": interaction_id,
    });
    let entity = ("agent", agent);
    note_change(
        &state,
        &actor,
        company,
        "agent.setup_tested",
        entity,
        &tested,
    )
    .await;
    says_hello_with(&state, &actor, &managed, &user_id).await?;
    // That takes a while, in which everything can change.
    let (loaded, _) = addressed_intent(&state, &actor, &raw_id).await?;
    require_pending(&loaded)?;
    require_task(&loaded)?;
    assert_company_permission(&state, &actor, company, "agents:configure").await?;
    assert_write_access(&state, company, &user_id, bypass).await?;
    let mut runtime = managed.agent.runtime_config.clone();
    if !runtime.is_object() {
        runtime = json!({});
    }
    runtime[SETTING] = managed.binding.clone();
    let change = SettingsChange {
        by: issue_creator(&actor),
        from: Some(before),
        ..SettingsChange::default()
    };
    // It stays so when the rest fails: asked again, the account is the one the
    // agent works with.
    let body = json!({ "runtimeConfig": runtime });
    let updated = save_settings(&state, &managed.agent, &body, change).await?;
    let details = json!({ "connectionIntentId": interaction_id, "aiConnectionAdopted": true });
    note_change(&state, &actor, company, "agent.updated", entity, &details).await;
    let managed = Managed {
        agent: updated,
        is_new: false,
        ..managed
    };
    let interaction =
        complete_with_account(&state, &loaded, &managed, connection, &user_id).await?;
    note_connected(&state, &loaded, &interaction, &user_id).await?;
    try_deliver_connection_intent(&state, interaction_id).await;
    Ok(json_response(StatusCode::OK, interaction))
}

/// Start the program of an agent with an account it does not have yet.
async fn says_hello_with(
    state: &AppState,
    actor: &Actor,
    managed: &Managed,
    person: &str,
) -> Result<(), ApiError> {
    let kind = concrete(managed.agent.adapter_type.as_str())?;
    let trial = Trial {
        company: managed.agent.company_id,
        kind,
        config: managed.agent.adapter_config.clone(),
        agent: Some(managed.agent.id),
        person: person.to_owned(),
        keys: Default::default(),
        account: Some(setup_test::Account {
            named: managed.named.clone(),
            person: person.to_owned(),
            who: opener_of(actor, person),
            is_trial: true,
        }),
    };
    let stop = state.shutdown.child_token();
    let _stops = stop.clone().drop_guard();
    let its = state.clone();
    // It has to end well, as the account may have a new sign-in to save.
    let test = tokio::spawn(async move { setup_test::run(&its, trial, stop).await });
    let told = test.await.map_err(|err| {
        tracing::error!(%err, "the test of an account broke off");
        ApiError::internal("The test broke off")
    })?;
    let checks = told["checks"].as_array().cloned().unwrap_or_default();
    // A program that is not known cannot be asked.
    let is_fine = checks.iter().any(|check| {
        let code = check["code"].as_str().unwrap_or_default();
        [
            "hello_probe_passed",
            "hello_probe_usage_limited",
            "hello_probe_skipped_custom_command",
        ]
        .iter()
        .any(|end| code.ends_with(end))
    });
    if is_fine && told["status"] != "fail" {
        return Ok(());
    }
    let worst = checks.iter().rev().find(|check| check["level"] != "info");
    let why = worst.and_then(|check| check["message"].as_str());
    Err(ApiError::validation(format!(
        "The agent does not work with this account yet. {}",
        why.unwrap_or("Test it in the settings of the agent.")
    )))
}

pub(crate) async fn setup_options_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    let (loaded, _user_id) = addressed_intent(&state, &actor, &raw_id).await?;
    let payload = intent_payload(&loaded.interaction);
    // Saved chat-setup handoff substrate is deferred (plan S2);
    // Rust never creates savedSetup cards.
    if payload.get("savedSetup").is_some() {
        return Err(ApiError::not_found("Saved chat setup not found"));
    }
    let slug = payload_text(&payload, "serviceSlug")
        .ok_or_else(|| ApiError::internal("intent slug missing"))?;
    let requesting_text = payload_text(&payload, "requestingAgentId")
        .ok_or_else(|| ApiError::internal("intent requesting agent missing"))?;
    let requesting_agent = Uuid::parse_str(&requesting_text)
        .map_err(|_| ApiError::internal("intent agent invalid"))?;
    let addressee = interaction_text(&loaded.interaction, "addresseeUserId")
        .ok_or_else(|| ApiError::internal("intent addressee missing"))?;
    let purpose = payload_text(&payload, "purpose");
    if purpose.as_deref() == Some("ai") {
        let options = ai_setup_options(&state, &actor, &loaded, &payload, &addressee);
        return Ok(json_response(StatusCode::OK, options.await?));
    }
    let can_manage = can_manage_connections(&state, &actor, loaded.issue.company_id).await?;
    let app = resolve_service(
        &state.store,
        &slug,
        loaded.issue.company_id,
        &addressee,
        requesting_agent,
        purpose.as_deref(),
        None,
    )
    .await?;
    let methods = if app.source == "gallery" {
        gallery_methods_for_slug(&app.slug).unwrap_or_else(|| json!([]))
    } else {
        let company = state.store.get_company(loaded.issue.company_id).await?;
        json!(
            app.methods
                .iter()
                .map(|method| method_json(
                    method,
                    &app.slug,
                    &company.issue_prefix.clone(),
                    requesting_agent,
                    &None,
                    &None,
                ))
                .collect::<Vec<Value>>()
        )
    };
    let mut service = json!({
        "service": app.slug,
        "name": app.name,
        "description": app.description,
        "logoUrl": app.logo_url,
        "methods": methods,
        "source": app.source,
        "state": "available",
        "connectionId": Value::Null,
    });
    if purpose.as_deref() == Some("channel") {
        // AgentMail inbox substrate deferred (plan S2): TS shape
        // with no credential/inbox resolution.
        service["state"] = json!("needs_user_action");
        return Ok(json_response(
            StatusCode::OK,
            json!({
                "version": 1,
                "interaction": loaded.interaction,
                "service": service,
                "existingConnections": [],
                "requestedAgentId": requesting_text,
                "emailSetup": {
                    "credentialConnectionId": Value::Null,
                    "readyConnectionId": Value::Null,
                },
            }),
        ));
    }
    let inventory = connection_inventory(&state, loaded.issue.company_id).await?;
    let mut existing_connections: Vec<Value> = Vec::new();
    for connection in &inventory.connections {
        if source_slug_for_connection(connection, &inventory.applications_by_id) != app.slug
            || connection.status != "active"
            || !connection.enabled
        {
            continue;
        }
        let grants = state
            .store
            .list_connection_grants(loaded.issue.company_id, connection.id)
            .await?;
        let eligible = grants.iter().any(|grant| {
            grant.status == "active"
                && (grant.kind == "organization"
                    || grant.subject_user_id.as_deref() == Some(addressee.as_str())
                    || (grant.kind == "agent"
                        && grant.subject_agent_id.as_deref() == Some(requesting_text.as_str())))
        });
        if eligible && connection.connection_purpose != "ai" {
            existing_connections.push(json!({
                "id": connection.id.to_string(),
                "applicationId": connection.application_id.to_string(),
                "name": connection.name,
                "status": connection.status,
                "enabled": connection.enabled,
            }));
        }
    }
    if !existing_connections.is_empty() {
        service["state"] = json!("needs_user_action");
    }
    let mut response = json!({
        "version": 1,
        "interaction": loaded.interaction,
        "service": service,
        "existingConnections": existing_connections,
        "requestedAgentId": requesting_text,
    });
    if payload.get("accessRequest").is_some() {
        response["canGrantAccess"] = json!(can_manage);
    }
    Ok(json_response(StatusCode::OK, response))
}

async fn phase_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let (loaded, user_id) = addressed_intent(&state, &actor, &raw_id).await?;
    let raw_body = body
        .as_ref()
        .map(|Json(value)| value.clone())
        .unwrap_or_else(|| json!({}));
    let phase = raw_body
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if !matches!(phase.as_str(), "requested" | "authorizing" | "needs_retry") {
        return Err(ApiError::validation(
            "phase must be requested, authorizing, or needs_retry".to_owned(),
        ));
    }
    // TS parses setupAccess at the route boundary before the
    // service body (including write-access) runs.
    let setup_access = parse_setup_access(raw_body.get("setupAccess"))?;
    let bypass = bypass_membership(&actor);
    assert_write_access(&state, loaded.issue.company_id, &user_id, bypass).await?;
    let payload = intent_payload(&loaded.interaction);
    if let Some(setup) = &setup_access {
        if payload.get("purpose").is_some() || payload.get("accessRequest").is_some() {
            return Err(unprocessable(
                "Only tool connection setup can select a new audience",
            ));
        }
        let connection_text = setup
            .get("connectionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let connection_id = Uuid::parse_str(connection_text).map_err(|_| validation_error())?;
        let exists = state
            .store
            .list_tool_connections(loaded.issue.company_id)
            .await?
            .iter()
            .any(|connection| connection.id == connection_id);
        if !exists {
            return Err(ApiError::not_found("Connection not found"));
        }
        let requesting_text = payload_text(&payload, "requestingAgentId").unwrap_or_default();
        let all_agents = setup
            .get("access")
            .and_then(Value::as_str)
            .is_some_and(|access| access == "all_agents");
        if phase == "authorizing"
            && !all_agents
            && setup_access_agent_ids(setup)
                .is_some_and(|ids| !ids.iter().any(|id| id == &requesting_text))
        {
            return Err(ApiError::conflict(
                "Select the requesting agent or all agents to continue this task",
            ));
        }
        if let Some(agent_ids) = setup_access_agent_ids(setup) {
            assert_agent_install_access(&state, loaded.issue.company_id, &agent_ids).await?;
            let can_manage =
                can_manage_connections(&state, &actor, loaded.issue.company_id).await?;
            if !can_manage && agent_ids.iter().any(|id| id != &requesting_text) {
                return Err(ApiError::forbidden(
                    "Sharing a connection with other agents requires connection-management authority",
                ));
            }
        } else {
            let can_manage =
                can_manage_connections(&state, &actor, loaded.issue.company_id).await?;
            if !can_manage {
                return Err(ApiError::forbidden(
                    "Sharing a connection with other agents requires connection-management authority",
                ));
            }
        }
    }
    require_pending(&loaded)?;
    let _ = user_id;
    let mut new_payload = payload;
    new_payload["phase"] = json!(phase);
    if let Some(setup) = &setup_access {
        new_payload["setupAccess"] = setup.clone();
    }
    let interaction_id = interaction_id_of(&loaded)?;
    let updated = state
        .store
        .update_connection_intent_phase(
            loaded.issue.company_id,
            loaded.issue.id,
            interaction_id,
            &new_payload.to_string(),
            &rfc3339_now(),
        )
        .await?;
    let Some(updated) = updated else {
        return Err(terminal_interaction_error(&loaded));
    };
    Ok(json_response(StatusCode::OK, updated))
}

/// TS completeConnectionIntentSchema (strict guid).
fn parse_complete_body(body: &Value) -> Result<Uuid, ApiError> {
    let map = strict_object(body)?;
    reject_unknown_keys(map, &["connectionId"])?;
    let text = map
        .get("connectionId")
        .and_then(Value::as_str)
        .filter(|text| is_guid_text(text))
        .ok_or_else(validation_error)?;
    Uuid::parse_str(text).map_err(|_| validation_error())
}

/// TS declineConnectionIntentSchema (strict, trimmed reason).
fn parse_decline_body(body: &Value) -> Result<Option<String>, ApiError> {
    let map = strict_object(body)?;
    reject_unknown_keys(map, &["reason"])?;
    match map.get("reason") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > 4000 {
                return Err(validation_error());
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(validation_error()),
    }
}

fn intent_catalog_slug(payload: &Value) -> String {
    let slug = payload_text(payload, "serviceSlug").unwrap_or_default();
    if payload_text(payload, "purpose").as_deref() == Some("ai") {
        match slug.as_str() {
            "github" => "github-copilot".to_owned(),
            "google" => "antigravity".to_owned(),
            _ => slug,
        }
    } else {
        slug
    }
}

/// TS grantConnectionAgentTools minus the policy decide() leg
/// (no capability-decide substrate in Rust — gallery precedent).
async fn grant_agent_tools(
    state: &AppState,
    connection: &ToolConnectionRow,
    agent_id: Uuid,
    user_id: &str,
    access_request: &Value,
    interaction_id: Uuid,
) -> Result<(), ApiError> {
    let changed = || {
        ApiError::conflict("The requested tools changed. Ask the agent for a new access request.")
    };
    let catalog = state
        .store
        .list_tool_catalog_entries(connection.company_id, connection.id)
        .await?;
    let tools = access_request
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(changed)?;
    for requested in tools {
        let entry_text = requested
            .get("catalogEntryId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let entry_id = Uuid::parse_str(entry_text).map_err(|_| changed())?;
        let Some(entry) = catalog.iter().find(|entry| entry.id == entry_id) else {
            return Err(changed());
        };
        let permission = requested
            .get("permission")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if entry.status != "active"
            || entry.entry_kind != "tool"
            || entry.tool_name
                != requested
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            || entry.version_hash
                != requested
                    .get("versionHash")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            || (permission == "allowed" && entry.risk_level != "read")
        {
            return Err(changed());
        }
    }
    let profile_key = format!("connection-intent:{}:{}", connection.id, agent_id);
    let profile = match state
        .store
        .find_tool_profile_by_key(connection.company_id, &profile_key)
        .await?
    {
        Some(existing) => {
            if existing.status != "active" {
                state
                    .store
                    .update_tool_profile(
                        existing.id,
                        &paperclip_db::ToolProfilePatch {
                            status: Some("active".to_owned()),
                            ..Default::default()
                        },
                    )
                    .await?;
            }
            existing
        }
        None => {
            state
                .store
                .create_tool_profile(
                    connection.company_id,
                    &paperclip_db::NewToolProfile {
                        profile_key: profile_key.clone(),
                        name: profile_key.clone(),
                        description: None,
                        status: "active".to_owned(),
                        default_action: "deny".to_owned(),
                        metadata: json!({
                            "source": "connection_intent",
                            "connectionId": connection.id.to_string(),
                            "agentId": agent_id.to_string(),
                        }),
                        entries: Vec::new(),
                    },
                )
                .await?
        }
    };
    let existing_entries = state.store.list_profile_entries(profile.id).await?;
    for requested in tools {
        let entry_text = requested
            .get("catalogEntryId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let entry_id = Uuid::parse_str(entry_text).map_err(|_| changed())?;
        let included = existing_entries
            .iter()
            .any(|entry| entry.catalog_entry_id == Some(entry_id) && entry.effect == "include");
        if !included {
            state
                .store
                .add_profile_entry(
                    profile.id,
                    &paperclip_db::NewToolProfileEntry {
                        selector_type: "catalog_entry".to_owned(),
                        effect: "include".to_owned(),
                        application_id: Some(connection.application_id),
                        connection_id: Some(connection.id),
                        catalog_entry_id: Some(entry_id),
                        tool_name: None,
                        risk_level: None,
                        conditions: None,
                    },
                )
                .await?;
        }
        if requested.get("permission").and_then(Value::as_str) == Some("ask_first") {
            let name = format!("connection-intent:{agent_id}:{entry_id}");
            let policies = state.store.list_policies(connection.company_id).await?;
            match policies.iter().find(|policy| policy.name == name) {
                Some(existing) => {
                    if !existing.enabled {
                        state
                            .store
                            .update_policy(
                                existing.id,
                                &paperclip_db::ToolPolicyPatch {
                                    enabled: Some(true),
                                    ..Default::default()
                                },
                            )
                            .await?;
                    }
                }
                None => {
                    state
                        .store
                        .create_policy(
                            connection.company_id,
                            &paperclip_db::NewToolPolicy {
                                name,
                                description: None,
                                policy_type: "require_approval".to_owned(),
                                priority: 0,
                                enabled: true,
                                selectors: json!({
                                    "connectionId": connection.id.to_string(),
                                    "catalogEntryId": entry_id.to_string(),
                                }),
                                conditions: Some(json!({
                                    "actor": { "agentId": agent_id.to_string() },
                                })),
                                config: Some(json!({
                                    "source": "connection_intent",
                                    "connectionId": connection.id.to_string(),
                                    "agentId": agent_id.to_string(),
                                })),
                                created_by_agent_id: None,
                                created_by_user_id: Some(user_id.to_owned()),
                            },
                        )
                        .await?;
                }
            }
        }
    }
    let bindings = state.store.list_profile_bindings(profile.id).await?;
    let agent_text = agent_id.to_string();
    if !bindings
        .iter()
        .any(|binding| binding.target_type == "agent" && binding.target_id == agent_text)
    {
        state
            .store
            .create_profile_binding(
                connection.company_id,
                profile.id,
                "agent",
                &agent_text,
                100,
                &json!({
                    "source": "connection_intent",
                    "connectionId": connection.id.to_string(),
                }),
                None,
                Some(user_id),
            )
            .await?;
    }
    state
        .store
        .log_activity(
            connection.company_id,
            "user",
            user_id,
            "tool_connection.agent_access_granted",
            "tool_connection",
            &connection.id.to_string(),
            None,
            None,
            &json!({
                "interactionId": interaction_id.to_string(),
                "agentId": agent_id.to_string(),
                "profileId": profile.id.to_string(),
                "tools": tools,
            }),
        )
        .await?;
    Ok(())
}

/// TS complete() tool branch (services/connection-intents.ts:1313):
/// channel/ai payloads take the deferred-substrate conflicts.
async fn complete_intent(
    state: &AppState,
    loaded: &LoadedIntent,
    user_id: &str,
    connection_id: Uuid,
    can_manage: bool,
    bypass: bool,
) -> Result<Value, ApiError> {
    let company_id = loaded.issue.company_id;
    let status = interaction_text(&loaded.interaction, "status").unwrap_or_default();
    if status != "pending" {
        let replay = status == "accepted"
            && loaded
                .interaction
                .get("result")
                .and_then(|result| result.get("connectionId"))
                .and_then(Value::as_str)
                == Some(connection_id.to_string().as_str())
            && interaction_text(&loaded.interaction, "addresseeUserId").as_deref() == Some(user_id);
        if replay {
            return Ok(loaded.interaction.clone());
        }
        return Err(ApiError::conflict("Connection intent is already resolved"));
    }
    if interaction_text(&loaded.interaction, "addresseeUserId").as_deref() != Some(user_id) {
        return Err(ApiError::forbidden(
            "Only the addressed user can connect this service",
        ));
    }
    assert_write_access(state, company_id, user_id, bypass).await?;
    let payload = intent_payload(&loaded.interaction);
    let requesting_text =
        payload_text(&payload, "requestingAgentId").ok_or_else(validation_error)?;
    let requesting_agent = Uuid::parse_str(&requesting_text).map_err(|_| validation_error())?;
    if loaded.issue.assignee_agent_id != Some(requesting_agent)
        || matches!(
            loaded.issue.status,
            IssueStatus::Done | IssueStatus::Cancelled
        )
    {
        return Err(ApiError::conflict(
            "Connection request no longer belongs to an active task",
        ));
    }
    let access_request = payload.get("accessRequest");
    if let Some(request) = access_request {
        let named = request
            .get("connectionId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if named != connection_id.to_string() {
            return Err(ApiError::conflict(
                "Use the connection named in this access request",
            ));
        }
        if !can_manage {
            return Err(ApiError::forbidden(
                "Granting agent tool access requires connection-management authority",
            ));
        }
    }
    let connections = state.store.list_tool_connections(company_id).await?;
    let Some(mut selected) = connections
        .iter()
        .find(|connection| connection.id == connection_id)
        .cloned()
    else {
        return Err(ApiError::not_found("Connection not found"));
    };
    let applications = state.store.list_tool_applications(company_id).await?;
    let applications_by_id: HashMap<Uuid, ToolApplicationRow> =
        applications.into_iter().map(|app| (app.id, app)).collect();
    let purpose = payload_text(&payload, "purpose");
    // Of those the account itself is looked at below.
    let is_for_ai = purpose.as_deref() == Some("ai") && selected.connection_purpose == "ai";
    if !is_for_ai
        && source_slug_for_connection(&selected, &applications_by_id)
            != intent_catalog_slug(&payload)
    {
        return Err(ApiError::not_found("Connection does not match this intent"));
    }
    if selected.status != "active"
        || !selected.enabled
        || is_attention_health(&selected.health_status)
    {
        return Err(ApiError::conflict(
            "Finish and test this connection before using it for the task",
        ));
    }
    let slug = payload_text(&payload, "serviceSlug").unwrap_or_default();
    if purpose.as_deref() == Some("channel") {
        if slug != "agentmail" || !can_manage {
            return Err(ApiError::forbidden(
                "AgentMail inbox setup requires connection-management authority",
            ));
        }
        return Err(ApiError::conflict(
            "Finish creating an active inbox for the requesting agent before continuing",
        ));
    }
    if selected.connection_purpose == "channel" {
        return Err(ApiError::conflict(
            "An email inbox cannot satisfy a tool connection request",
        ));
    }
    if purpose.as_deref() == Some("ai") && selected.connection_purpose != "ai" {
        return Err(ApiError::conflict(
            "Select an AI account for this authentication request",
        ));
    }
    if selected.connection_purpose == "ai" {
        if purpose.as_deref() != Some("ai") {
            return Err(ApiError::conflict(
                "AI authentication cannot satisfy a tool connection request",
            ));
        }
        let managed = managed_by(state, &loaded.issue, &loaded.interaction, &payload).await?;
        // One that works with none yet has to be changed first.
        let managed = managed.filter(|managed| !managed.is_new).ok_or_else(|| {
            ApiError::conflict("Configure the agent’s AI connection before using this account")
        })?;
        return complete_with_account(state, loaded, &managed, connection_id, user_id).await;
    }
    let mut grants = state
        .store
        .list_connection_grants(company_id, selected.id)
        .await?;
    let pending_personal = grants.iter().any(|grant| {
        grant.kind == "user"
            && grant.status == "active"
            && grant.subject_user_id.as_deref() == Some(user_id)
    });
    if access_request.is_none() && selected.auth_kind == "oauth" && pending_personal {
        crate::routes_tool_onboarding::finalize_connection(
            state,
            company_id,
            selected.clone(),
            "user",
            Some(user_id),
        )
        .await?;
        if let Some(reloaded) = state
            .store
            .list_tool_connections(company_id)
            .await?
            .into_iter()
            .find(|connection| connection.id == selected.id)
        {
            selected = reloaded;
        }
        grants = state
            .store
            .list_connection_grants(company_id, selected.id)
            .await?;
    }
    let personal = grants
        .iter()
        .find(|grant| {
            grant.kind == "user"
                && grant.status == "active"
                && grant.subject_user_id.as_deref() == Some(user_id)
        })
        .cloned();
    let organization = grants
        .iter()
        .find(|grant| grant.kind == "organization" && grant.status == "active")
        .cloned();
    let dedicated = grants
        .iter()
        .find(|grant| {
            grant.kind == "agent"
                && grant.status == "active"
                && grant.subject_agent_id.as_deref() == Some(requesting_text.as_str())
        })
        .cloned();
    if personal.is_none() && organization.is_none() && dedicated.is_none() {
        return Err(ApiError::conflict(
            "This connection has no usable identity grant",
        ));
    }
    if personal.is_none() && dedicated.is_none() && !can_manage {
        return Err(ApiError::forbidden(
            "Sharing a company connection requires connection-management authority",
        ));
    }
    if let Some(personal_grant) = &personal {
        state
            .store
            .create_connection_grant_delegation(
                company_id,
                selected.id,
                &personal_grant.id,
                requesting_agent,
                user_id,
                &rfc3339_now(),
            )
            .await?;
    }
    install_for(state, company_id, selected.id, requesting_agent, user_id).await?;
    let interaction_id = interaction_id_of(loaded)?;
    if let Some(request) = access_request {
        grant_agent_tools(
            state,
            &selected,
            requesting_agent,
            user_id,
            request,
            interaction_id,
        )
        .await?;
    }
    let (_installed, _, allowed_catalog_ids, entries) =
        crate::routes_tool_profiles::connection_assignments_for_agent(
            state,
            company_id,
            requesting_agent,
            &[selected.id],
        )
        .await?;
    let has_allowed = entries
        .iter()
        .any(|entry| entry.connection_id == selected.id && allowed_catalog_ids.contains(&entry.id));
    if !has_allowed {
        return Err(ApiError::conflict(
            "This connection has no permitted tools. Review its action permissions before continuing.",
        ));
    }
    let inventory = connection_inventory(state, company_id).await?;
    let ctx = RunContext {
        company_id,
        run_id: Uuid::parse_str(
            &interaction_text(&loaded.interaction, "sourceRunId").unwrap_or_default(),
        )
        .unwrap_or_else(|_| Uuid::nil()),
        agent_id: requesting_agent,
        responsible_user_id: user_id.to_owned(),
        issue: loaded.issue.clone(),
    };
    let ready =
        usable_connection_for_agent(state, &ctx, &slug, None, None, &inventory, None).await?;
    if ready.as_ref().map(|connection| connection.id) != Some(selected.id) {
        return Err(ApiError::conflict(
            "This identity is not the connection this agent can execute. Resolve conflicting identities before continuing.",
        ));
    }
    let result = json!({
        "version": 1,
        "outcome": "connected",
        "connectionId": selected.id.to_string(),
    });
    resolve_intent(state, loaded, "accepted", &result, user_id).await
}

pub(crate) async fn complete_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let (loaded, user_id) = addressed_intent(&state, &actor, &raw_id).await?;
    let raw_body = body
        .as_ref()
        .map(|Json(value)| value.clone())
        .unwrap_or_else(|| json!({}));
    let connection_id = parse_complete_body(&raw_body)?;
    let can_manage = can_manage_connections(&state, &actor, loaded.issue.company_id).await?;
    let bypass = bypass_membership(&actor);
    let interaction_id = interaction_id_of(&loaded)?;
    let interaction =
        complete_intent(&state, &loaded, &user_id, connection_id, can_manage, bypass).await?;
    note_connected(&state, &loaded, &interaction, &user_id).await?;
    try_deliver_connection_intent(&state, interaction_id).await;
    Ok(json_response(StatusCode::OK, interaction))
}

pub(crate) async fn decline_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let (loaded, user_id) = addressed_intent(&state, &actor, &raw_id).await?;
    let raw_body = body
        .as_ref()
        .map(|Json(value)| value.clone())
        .unwrap_or_else(|| json!({}));
    let reason = parse_decline_body(&raw_body)?;
    let bypass = bypass_membership(&actor);
    assert_write_access(&state, loaded.issue.company_id, &user_id, bypass).await?;
    require_pending(&loaded)?;
    let result_reason = match reason.as_deref() {
        Some(text) if !text.is_empty() => json!(text),
        _ => Value::Null,
    };
    let result = json!({
        "version": 1,
        "outcome": "declined",
        "reason": result_reason,
    });
    let interaction = resolve_intent(&state, &loaded, "rejected", &result, &user_id).await?;
    let interaction_id = interaction_id_of(&loaded)?;
    let log_reason = match reason {
        Some(text) => json!(text),
        None => Value::Null,
    };
    state
        .store
        .log_activity(
            loaded.issue.company_id,
            "user",
            &user_id,
            "issue.connection_intent_declined",
            "issue",
            &loaded.issue.id.to_string(),
            None,
            None,
            &json!({
                "interactionId": interaction_id.to_string(),
                "reason": log_reason,
            }),
        )
        .await?;
    try_deliver_connection_intent(&state, interaction_id).await;
    Ok(json_response(StatusCode::OK, interaction))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::Store;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};

    fn test_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w327-route-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_SIGNING_SECRET" => Some("w327-test-signing-secret".to_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, test_config())
    }

    struct Seed {
        company: Uuid,
        user: Uuid,
        agent: Uuid,
        issue: Uuid,
        run: Uuid,
    }

    async fn seed(state: &AppState) -> Seed {
        let company = state
            .store
            .create_company("Co", "CO")
            .await
            .expect("company")
            .id;
        let user = state
            .store
            .create_user("owner", &format!("owner-{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        state
            .store
            .ensure_membership(company, "user", &user.id.to_string(), Some("owner"))
            .await
            .expect("membership");
        let agent = state
            .store
            .create_agent(
                company,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some(&user.id.to_string()),
                false,
            )
            .await
            .expect("agent");
        let issue = state
            .store
            .create_issue(
                company,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Task".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: Some(agent.id),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        sqlx::query("UPDATE issues SET status = 'in_progress' WHERE id = ?")
            .bind(issue.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("issue status");
        let run = Uuid::new_v4();
        let stamp = rfc3339_now();
        let snapshot = json!({ "issueId": issue.id.to_string() }).to_string();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
             status, responsible_user_id, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?, ?, ?)",
        )
        .bind(run.to_string())
        .bind(company.to_string())
        .bind(agent.id.to_string())
        .bind(issue.id.to_string())
        .bind(user.id.to_string())
        .bind(snapshot)
        .bind(&stamp)
        .bind(&stamp)
        .execute(state.store.pool())
        .await
        .expect("run row");
        Seed {
            company,
            user: user.id,
            agent: agent.id,
            issue: issue.id,
            run,
        }
    }

    fn mint(state: &AppState, seed: &Seed, scope: Option<&str>) -> String {
        crate::services::runtime_tools_token::create_runtime_tools_token(
            state.runtime_tools_secret.as_deref(),
            &state.config.instance_id,
            &seed.agent.to_string(),
            &seed.company.to_string(),
            &seed.run.to_string(),
            &seed.user.to_string(),
            scope,
        )
        .expect("mint")
        .0
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            axum::http::HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer"),
        );
        headers
    }

    async fn respond(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn first_gallery_slug() -> String {
        crate::routes_tool_gallery::gallery_apps()
            .iter()
            .find_map(|app| app.get("slug").and_then(Value::as_str).map(str::to_owned))
            .expect("gallery slug")
    }

    #[tokio::test]
    async fn runtime_search_parse_before_auth_then_token_gate() {
        let state = local_state().await;
        let seed = seed(&state).await;
        let (status, _body) = respond(
            runtime_search_handler(
                State(state.clone()),
                HeaderMap::new(),
                Some(Json(json!({ "query": 42 }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) = respond(
            runtime_search_handler(
                State(state.clone()),
                HeaderMap::new(),
                Some(Json(json!({ "query": "GitHub" }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body["error"],
            "Runtime tools token is missing, invalid, or expired"
        );
        let token = mint(&state, &seed, None);
        let (status, body) = respond(
            runtime_search_handler(
                State(state.clone()),
                bearer(&token),
                Some(Json(json!({ "query": first_gallery_slug() }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["results"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
        );
    }

    #[tokio::test]
    async fn mcp_initialize_list_and_unknown_tool() {
        let state = local_state().await;
        let seed = seed(&state).await;
        let token = mint(&state, &seed, None);
        let (status, body) = respond(
            mcp_runtime_tools_post(
                State(state.clone()),
                bearer(&token),
                Some(Json(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
                )),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["result"]["serverInfo"]["name"],
            "paperclip-runtime-tools"
        );
        let (status, body) = respond(
            mcp_runtime_tools_post(
                State(state.clone()),
                bearer(&token),
                Some(Json(
                    json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
                )),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = body["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(names, ["connections_search", "connection_request"]);
        let (status, body) = respond(
            mcp_runtime_tools_post(
                State(state.clone()),
                bearer(&token),
                Some(Json(json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": { "name": "nope", "arguments": {} },
                }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn github_credentials_browser_ban_and_capability_gate() {
        let state = local_state().await;
        let seed = seed(&state).await;
        let mut browser = bearer("whatever");
        browser.insert(
            header::ORIGIN,
            axum::http::HeaderValue::from_static("https://example.com"),
        );
        let (status, body) =
            respond(github_credentials_handler(State(state.clone()), browser).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["error"],
            "GitHub credentials require runtime authentication"
        );
        let (status, body) =
            respond(github_credentials_handler(State(state.clone()), HeaderMap::new()).await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "Invalid GitHub runtime capability");
        let token = mint(&state, &seed, Some(GITHUB_CREDENTIALS_SCOPE));
        let response = github_credentials_handler(State(state.clone()), bearer(&token))
            .await
            .expect("handler ok");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["identityContextId"], seed.run.to_string());
        assert_eq!(body["revision"], 1);
        assert!(matches!(
            body["status"].as_str(),
            Some("absent" | "unavailable")
        ));
        assert_eq!(body["env"], json!({}));
    }

    async fn request_card(state: &AppState, seed: &Seed) -> (String, String) {
        let token = mint(state, seed, None);
        for app in crate::routes_tool_gallery::gallery_apps() {
            let Some(slug) = app.get("slug").and_then(Value::as_str) else {
                continue;
            };
            let (status, body) = respond(
                runtime_request_handler(
                    State(state.clone()),
                    bearer(&token),
                    Some(Json(json!({ "service": slug }))),
                )
                .await,
            )
            .await;
            if status == StatusCode::OK
                && body["state"] == "needs_user_action"
                && body["interactionId"].as_str().is_some()
            {
                return (
                    slug.to_owned(),
                    body["interactionId"].as_str().expect("id").to_owned(),
                );
            }
        }
        panic!("no gallery slug produced a card");
    }

    #[tokio::test]
    async fn runtime_request_replay_then_board_decline_delivers() {
        let state = local_state().await;
        let seed = seed(&state).await;
        let (slug, interaction_id) = request_card(&state, &seed).await;
        let token = mint(&state, &seed, None);
        let (status, body) = respond(
            runtime_request_handler(
                State(state.clone()),
                bearer(&token),
                Some(Json(json!({ "service": slug }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["interactionId"], interaction_id);
        let actor = session_board(seed.user, vec![seed.company]);
        let (status, body) = respond(
            decline_handler(
                State(state.clone()),
                actor,
                Path(interaction_id.clone()),
                Some(Json(json!({ "reason": "  not now  " }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "rejected");
        assert_eq!(body["result"]["outcome"], "declined");
        assert_eq!(body["result"]["reason"], "not now");
        let parsed = Uuid::parse_str(&interaction_id).expect("interaction uuid");
        let delivery = state
            .store
            .get_connection_intent_delivery(seed.company, parsed)
            .await
            .expect("delivery")
            .expect("delivery row");
        assert!(delivery.delivered_at.is_some());
        let wakes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_wakeup_requests \
             WHERE company_id = ? AND idempotency_key = ?",
        )
        .bind(seed.company.to_string())
        .bind(format!("connection-intent:{parsed}:rejected"))
        .fetch_one(state.store.pool())
        .await
        .expect("wake count");
        assert_eq!(wakes, 1);
    }

    #[tokio::test]
    async fn board_guards_phase_and_terminal_errors() {
        let state = local_state().await;
        let seed = seed(&state).await;
        let (_slug, interaction_id) = request_card(&state, &seed).await;
        let (status, _body) = respond(
            setup_options_handler(
                State(state.clone()),
                Actor::None,
                Path(interaction_id.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let other = state
            .store
            .create_user("other", &format!("other-{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("other user");
        state
            .store
            .ensure_membership(seed.company, "user", &other.id.to_string(), Some("member"))
            .await
            .expect("other membership");
        let (status, body) = respond(
            setup_options_handler(
                State(state.clone()),
                session_board(other.id, vec![seed.company]),
                Path(interaction_id.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["error"],
            "Only the addressed user can act on this connection request"
        );
        let (status, _body) = respond(
            setup_options_handler(
                State(state.clone()),
                session_board(seed.user, vec![seed.company]),
                Path(Uuid::new_v4().to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let actor = session_board(seed.user, vec![seed.company]);
        let (status, body) = respond(
            phase_handler(
                State(state.clone()),
                actor.clone(),
                Path(interaction_id.clone()),
                Some(Json(json!({ "phase": "bogus" }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body["error"],
            "phase must be requested, authorizing, or needs_retry"
        );
        let (status, body) = respond(
            phase_handler(
                State(state.clone()),
                actor.clone(),
                Path(interaction_id.clone()),
                Some(Json(json!({ "phase": "authorizing" }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["payload"]["phase"], "authorizing");
        let (status, body) = respond(
            setup_options_handler(
                State(state.clone()),
                actor.clone(),
                Path(interaction_id.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["version"], 1);
        assert!(body["service"]["service"].as_str().is_some());
        let (status, _body) = respond(
            decline_handler(
                State(state.clone()),
                actor.clone(),
                Path(interaction_id.clone()),
                Some(Json(json!({}))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = respond(
            phase_handler(
                State(state.clone()),
                actor,
                Path(interaction_id),
                Some(Json(json!({ "phase": "requested" }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "interaction_already_resolved");
    }

    #[tokio::test]
    async fn complete_tool_branch_delegates_installs_and_resolves() {
        let state = local_state().await;
        let seed = seed(&state).await;
        let slug = first_gallery_slug();
        let stamp = rfc3339_now();
        let app = state
            .store
            .create_tool_application(
                seed.company,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some(format!("app-{}", Uuid::new_v4())),
                    name: format!("App {}", Uuid::new_v4()),
                    type_: "mcp_http".to_owned(),
                    status: "active".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("application");
        let conn_id = Uuid::new_v4();
        let config = json!({ "sourceTemplateKey": slug }).to_string();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             transport, auth_kind, credential_policy, credential_source, status, enabled, \
             health_status, config, transport_config, credential_refs, credential_secret_refs, \
             created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'api_key', 'per_user', 'paperclip_vault', \
             'active', 1, 'ok', ?, ?, '[]', '[]', ?, ?, ?)",
        )
        .bind(conn_id.to_string())
        .bind(seed.company.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{conn_id}"))
        .bind(&config)
        .bind(&config)
        .bind(seed.user.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(state.store.pool())
        .await
        .expect("seed connection");
        state
            .store
            .insert_connection_grant(
                seed.company,
                conn_id,
                "user",
                Some(&seed.user.to_string()),
                None,
                "{}",
                "[]",
                false,
                Some(&seed.user.to_string()),
                None,
                &stamp,
            )
            .await
            .expect("personal grant");
        let entry_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO tool_catalog_entries (id, company_id, application_id, connection_id, \
             entry_kind, name, tool_name, input_schema, version_hash, status, risk_level, \
             first_seen_at, last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'tool', 'read thing', 'read_thing', '{}', 'h1', 'active', 'read', \
             ?, ?, ?, ?)",
        )
        .bind(entry_id.to_string())
        .bind(seed.company.to_string())
        .bind(app.id.to_string())
        .bind(conn_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .execute(state.store.pool())
        .await
        .expect("seed catalog entry");
        let profile = state
            .store
            .create_tool_profile(
                seed.company,
                &paperclip_db::NewToolProfile {
                    profile_key: format!("test-profile-{conn_id}"),
                    name: format!("test-profile-{conn_id}"),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![paperclip_db::NewToolProfileEntry {
                        selector_type: "catalog_entry".to_owned(),
                        effect: "include".to_owned(),
                        application_id: Some(app.id),
                        connection_id: Some(conn_id),
                        catalog_entry_id: Some(entry_id),
                        tool_name: None,
                        risk_level: None,
                        conditions: None,
                    }],
                },
            )
            .await
            .expect("profile");
        state
            .store
            .create_profile_binding(
                seed.company,
                profile.id,
                "agent",
                &seed.agent.to_string(),
                100,
                &json!({}),
                None,
                Some(&seed.user.to_string()),
            )
            .await
            .expect("binding");
        let card = state
            .store
            .create_connection_intent(
                seed.company,
                &paperclip_db::NewConnectionIntent {
                    issue_id: seed.issue,
                    idempotency_key: Some(format!("test-complete-{conn_id}")),
                    source_run_id: Some(seed.run),
                    title: Some("Connect".to_owned()),
                    summary: Some("needs it".to_owned()),
                    created_by_agent_id: Some(seed.agent),
                    addressee_user_id: Some(seed.user.to_string()),
                    payload_json: json!({
                        "version": 1,
                        "serviceSlug": slug,
                        "serviceName": "Gallery App",
                        "requestingAgentId": seed.agent.to_string(),
                        "requestingAgentName": "Worker",
                        "phase": "requested",
                    })
                    .to_string(),
                },
            )
            .await
            .expect("card");
        let interaction_id = card["id"].as_str().expect("card id").to_owned();
        let actor = session_board(seed.user, vec![seed.company]);
        let (status, body) = respond(
            complete_handler(
                State(state.clone()),
                actor.clone(),
                Path(interaction_id.clone()),
                Some(Json(json!({ "connectionId": conn_id.to_string() }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "accepted");
        assert_eq!(body["result"]["outcome"], "connected");
        assert_eq!(body["result"]["connectionId"], conn_id.to_string());
        let grants = state
            .store
            .list_connection_grants(seed.company, conn_id)
            .await
            .expect("grants");
        let personal_id = grants
            .iter()
            .find(|grant| grant.kind == "user")
            .expect("personal grant")
            .id
            .clone();
        let delegations = state
            .store
            .list_connection_grant_delegations(seed.company, &[personal_id])
            .await
            .expect("delegations");
        assert_eq!(delegations.len(), 1);
        assert_eq!(delegations[0].agent_id, seed.agent.to_string());
        let installs = state
            .store
            .list_connection_installs(seed.company, conn_id)
            .await
            .expect("installs");
        assert!(
            installs.iter().any(|install| install.target_type == "agent"
                && install.target_id == seed.agent.to_string())
        );
        let (status, body) = respond(
            complete_handler(
                State(state.clone()),
                actor,
                Path(interaction_id),
                Some(Json(json!({ "connectionId": conn_id.to_string() }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "accepted");
    }
}
