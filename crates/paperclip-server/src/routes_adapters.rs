//! Adapter catalog endpoints (Phase 3 contract section 10).
//!
//! `GET /api/adapters` lists the concrete adapter types Phase 3 can
//! execute, and `GET /api/adapters/{type}/config-schema` returns the
//! static field descriptors for one type's `adapterConfig`.
//!
//! Descriptors are static literals describing config keys, JSON
//! types, required flags, and non-secret defaults only (section
//! 10.3/10.4): they never read the store, process env, files, or
//! secrets, and no array/object-shaped key (`args`, `extraArgs`,
//! `env`, `headers`, `payloadTemplate`), no `engine` field, and no
//! `meta` is ever emitted. The optional create/patch validation of
//! section 10.5 is not part of this lane.

use std::collections::BTreeMap;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_adapter_switches::require_offered;
use crate::routes_agent_instructions::{owner_of, require_host_right};
use crate::routes_ai_connections::opener_of;
use crate::routes_core::{
    fetch_agent, path_uuid, reject_credential_adapter_config, require_agent_manager,
};
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;
use crate::services::adapter_models::{self, AdapterModels, Model};
use crate::services::agent_accounts::{ForAgent, Named, SETTING, for_new, person_of, whole_key};
use crate::services::agent_config::unmasked;
use crate::services::agent_instructions::Owner;
use crate::services::setup_test;

/// Concrete adapter types the catalog advertises, in the sorted
/// order `GET /api/adapters` returns (contract section 10.1). A type
/// with no concrete implementation (`acpx_local` tombstone,
/// `paperclip_runner`) is never listed here.
pub(crate) const CONCRETE_TYPES: &[&str] = &[
    "claude_local",
    "codex_local",
    "cursor",
    "cursor_cloud",
    "gemini_local",
    "grok_local",
    "hermes_gateway",
    "hermes_local",
    "http",
    "kimi_local",
    "openclaw_gateway",
    "opencode_local",
    "pi_local",
    "process",
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/adapters", get(list_adapters))
        .route(
            "/api/adapters/{type}/config-schema",
            get(adapter_config_schema),
        )
        .route("/api/companies/{cid}/adapters/{type}/models", get(models))
        .route(
            "/api/companies/{cid}/adapters/{type}/detect-model",
            get(detect_model),
        )
        .route(
            "/api/companies/{cid}/adapters/{type}/test-environment",
            post(test_setup),
        )
}

/// More than any key of a provider has.
const LONGEST_KEY: usize = 16_384;

/// List query parameters (contract section 10.1): `companyId` is
/// accepted and ignored in Phase 3 (no runner targets to scope by);
/// `environmentId` without `companyId` is a validation error.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListAdaptersQuery {
    company_id: Option<String>,
    environment_id: Option<String>,
}

/// `GET /api/adapters`: bare JSON array of catalog entries, sorted
/// ascending by `type` (upstream `res.json(result)` parity).
/// Board actors only; anonymous callers never reach this handler
/// (the `require_auth` middleware in `lib.rs` answers 401 first).
async fn list_adapters(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<ListAdaptersQuery>,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    if query.environment_id.is_some() && query.company_id.is_none() {
        return Err(ApiError::validation("environmentId requires companyId"));
    }
    let disabled = state.store.disabled_adapters().await?;
    let entries: Vec<Value> = CONCRETE_TYPES
        .iter()
        .map(|type_id| catalog_entry(type_id, &state.adapter_models, disabled.contains(*type_id)))
        .collect();
    Ok(Json(Value::Array(entries)))
}

/// One implemented-subset catalog element (contract section 10.1):
/// external/runner fields are omitted, never faked. `supportsAcp`
/// is `true` exactly for the spawn-table vendors shipped with a
/// proven ACP branch (Phase 5 contract section 5.4); every other
/// capability boolean stays `false`.
///
/// Phase 7 contract sections 0/11 gate the `grok_local` ACP
/// claim on BOTH the section 4.3 fake spike AND the section
/// 4.4(B) coordinator real-handshake pass. Both passed at the
/// Phase 7 close-out (real `grok agent stdio` handshake through
/// the wired adapter: protocolVersion 1, session established,
/// turn settled end_turn), so the claim is `true` for grok too.
pub(crate) fn catalog_entry(type_id: &str, models: &AdapterModels, is_disabled: bool) -> Value {
    let supports_acp = matches!(
        type_id,
        "claude_local" | "codex_local" | "gemini_local" | "kimi_local" | "grok_local"
    );
    json!({
        "type": type_id,
        "label": type_id,
        "source": "builtin",
        "modelsCount": adapter_models::count(type_id),
        "modelCatalogRefreshable": models.is_refreshable(type_id),
        "loaded": true,
        "disabled": is_disabled,
        "capabilities": {
            "supportsInstructionsBundle": false,
            "supportsSkills": false,
            "supportsLocalAgentJwt": false,
            "requiresMaterializedRuntimeSkills": false,
            "supportsAcp": supports_acp,
        },
    })
}

/// The type that is meant, when an agent can have it.
pub(crate) fn concrete(type_id: &str) -> Result<&'static str, ApiError> {
    let wanted = type_id.trim();
    let known = CONCRETE_TYPES.iter().find(|&&one| one == wanted);
    known
        .copied()
        .ok_or_else(|| ApiError::validation(format!("Unknown adapter type: {wanted}")))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelsQuery {
    refresh: Option<String>,
    provider: Option<String>,
    environment_id: Option<String>,
    pool_id: Option<String>,
}

/// `GET …/adapters/{type}/models`: what an agent of this type can be set to
/// (P44).
async fn models(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, type_id)): Path<(String, String)>,
    Query(query): Query<ModelsQuery>,
) -> Result<Json<Vec<Model>>, ApiError> {
    actor.require_company(path_uuid(&cid)?)?;
    let type_id = concrete(&type_id)?;
    let given = |value: Option<String>| {
        let value = value.map(|value| value.trim().to_owned());
        value.filter(|value| !value.is_empty())
    };
    if given(query.pool_id).is_some() {
        // There are none here yet.
        return Err(ApiError::validation(
            "Enable an accessible AI connection pool",
        ));
    }
    let mut is_elsewhere = false;
    if let Some(id) = given(query.environment_id) {
        let found = match id.parse() {
            Ok(id) => state.store.get_environment(id).await?,
            Err(_) => None,
        };
        let found = found.ok_or_else(|| ApiError::not_found("Environment not found"))?;
        is_elsewhere = found.driver != "local";
    }
    if type_id == "opencode_local" {
        if given(query.provider).as_deref() == Some("openrouter") {
            // Anybody may read that list, so no credential goes with it.
            let found = state.model_http.clone().catalog().await?;
            let one = |one: &Value| Model {
                id: format!("openrouter/{}", one["id"].as_str().unwrap_or_default()),
                label: one["label"].as_str().unwrap_or_default().to_owned(),
            };
            return Ok(Json(found.iter().map(one).collect()));
        }
        // What is installed here says nothing about another machine.
        if is_elsewhere {
            return Ok(Json(adapter_models::known_of(type_id)));
        }
    }
    let refresh = query.refresh.unwrap_or_default().to_lowercase();
    let refresh = matches!(refresh.as_str(), "1" | "true" | "yes");
    let found = state.adapter_models.list(type_id, refresh, &state.shutdown);
    Ok(Json(found.await))
}

/// `GET …/adapters/{type}/detect-model`: the model that the program of this type
/// is set to on this machine, or null.
async fn detect_model(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, type_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    actor.require_company(path_uuid(&cid)?)?;
    let found = state.adapter_models.detect(concrete(&type_id)?).await;
    Ok(Json(json!(found)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetupBody {
    adapter_config: Option<Value>,
    agent_id: Option<String>,
    environment_id: Option<String>,
    ai_connection: Option<Value>,
    test_credentials: Option<BTreeMap<String, String>>,
}

/// `POST …/adapters/{type}/test-environment`: whether an agent with these
/// settings could work (P45). It starts what such an agent would, so that
/// whoever may make one can test it.
async fn test_setup(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, type_id)): Path<(String, String)>,
    Json(body): Json<SetupBody>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&cid)?;
    require_agent_manager(&state, &actor, company).await?;
    let kind = concrete(&type_id)?;
    let sent = body.adapter_config.filter(|config| !config.is_null());
    let sent = sent.unwrap_or_else(|| json!({}));
    if !sent.is_object() {
        return Err(ApiError::validation("adapterConfig must be an object"));
    }
    let agent = match &body.agent_id {
        None => None,
        Some(id) => {
            let agent = fetch_agent(&state.store, path_uuid(id)?).await?;
            if agent.company_id != company {
                return Err(ApiError::resource_not_found());
            }
            assert_company_permission(&state, &actor, company, "agents:configure").await?;
            Some(agent)
        }
    };
    let has_it = agent
        .as_ref()
        .is_some_and(|agent| agent.adapter_type.as_str() == kind);
    if !has_it {
        require_offered(&state, kind).await?;
    }
    let owner = match &agent {
        Some(agent) => owner_of(&state, agent),
        None => Owner::new(&state.config.paperclip_home, company, Uuid::new_v4()),
    };
    if let Some(agent) = &agent {
        // Whoever may not change these settings gets none of what they hide.
        require_host_right(&actor, &owner, &agent.adapter_config)?;
    }
    // What people are shown masked is put back, but not for another type.
    let saved = agent
        .as_ref()
        .filter(|agent| agent.adapter_type.as_str() == kind);
    let nothing = json!({});
    let saved = saved.map_or(&nothing, |agent| &agent.adapter_config);
    let config = unmasked(&sent, saved)?;
    if config != *saved {
        // They could not be saved so.
        reject_credential_adapter_config(&config)?;
    }
    require_host_right(&actor, &owner, &config)?;
    // What is not said is as the agent has it.
    let account = match (body.ai_connection, &agent) {
        (Some(named), _) => Named::read(&named)?,
        (None, Some(agent)) => Named::read(&agent.runtime_config[SETTING])?,
        (None, None) => None,
    };
    if let Some(id) = body.environment_id.filter(|id| !id.trim().is_empty()) {
        let found = match id.trim().parse() {
            Ok(id) => state.store.get_environment(id).await?,
            Err(_) => None,
        };
        let found = found.ok_or_else(|| ApiError::not_found("Environment not found"))?;
        if found.driver != "local" {
            return Err(ApiError::validation(
                "Agents work only on the host of the server here, so another environment cannot \
                 be tested",
            ));
        }
    }
    let keys = body.test_credentials.unwrap_or_default();
    for (name, key) in &keys {
        if !setup_test::TEST_KEYS.contains(&name.as_str()) || key.len() > LONGEST_KEY {
            return Err(ApiError::validation(
                "testCredentials holds something that is no key of a provider",
            ));
        }
    }
    let account = match account {
        None => None,
        Some(named) => {
            whole_key(&actor)?;
            Some(setup_test::Account {
                agent: match &agent {
                    Some(agent) => ForAgent::One(agent.id),
                    None => for_new(&state, &actor, company, &named).await?,
                },
                named,
                who: opener_of(&actor, &person_of(&actor)),
                person: person_of(&actor),
            })
        }
    };
    let trial = setup_test::Trial {
        company,
        kind,
        config,
        agent: agent.as_ref().map(|agent| agent.id),
        person: board_user_id(&actor),
        keys,
        account,
    };
    // Filed before anything is started, as whoever asked can go away while it
    // runs.
    let entity = match &agent {
        Some(agent) => ("agent", agent.id),
        None => ("company", company),
    };
    let details = json!({ "adapterType": kind });
    note_change(
        &state,
        &actor,
        company,
        "agent.setup_tested",
        entity,
        &details,
    )
    .await;
    let stop = state.shutdown.child_token();
    // Whoever goes away does not wait for it, so it need not go on.
    let _stops = stop.clone().drop_guard();
    // It still has to end well, as its account may have a new sign-in to save.
    let test = tokio::spawn(async move { setup_test::run(&state, trial, stop).await });
    let told = test.await.map_err(|err| {
        tracing::error!(%err, "the test of a setup broke off");
        ApiError::internal("The test broke off")
    })?;
    Ok(Json(told))
}

/// `GET /api/adapters/{type}/config-schema`: `{ "fields": [...] }`
/// for a concrete type; unknown or built-in-but-unimplemented types
/// answer the JSON 404 (contract section 10.2).
async fn adapter_config_schema(
    actor: Actor,
    Path(type_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    match config_fields(&type_id) {
        Some(fields) => Ok(Json(json!({ "fields": fields }))),
        None => Err(ApiError::not_found("adapter type not found")),
    }
}

/// Humanized field label: camelCase split into capitalized words
/// (`dangerouslySkipPermissions` -> `Dangerously Skip Permissions`,
/// `cwd` -> `Cwd`), mirroring the vendor descriptor literals.
fn humanize_key(key: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    for ch in key.chars() {
        if ch.is_ascii_uppercase() && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
        .iter()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One field descriptor object. `options` is a list of
/// `{label, value}` pairs for `select` fields.
fn field(
    key: &str,
    ty: &str,
    default: Option<Value>,
    hint: Option<&str>,
    required: bool,
    options: Option<Value>,
) -> Value {
    let mut map = Map::new();
    map.insert("key".to_owned(), json!(key));
    map.insert("label".to_owned(), json!(humanize_key(key)));
    map.insert("type".to_owned(), json!(ty));
    if let Some(options) = options {
        map.insert("options".to_owned(), options);
    }
    if let Some(default) = default {
        map.insert("default".to_owned(), default);
    }
    if let Some(hint) = hint {
        map.insert("hint".to_owned(), json!(hint));
    }
    if required {
        map.insert("required".to_owned(), json!(true));
    }
    Value::Object(map)
}

fn select_options(values: &[&str]) -> Value {
    Value::Array(
        values
            .iter()
            .map(|value| json!({ "label": value, "value": value }))
            .collect(),
    )
}

/// Common scalar fields shared by every CLI vendor adapter
/// (contract section 10.3 first row). `model_default` is only the
/// parser-owned sentinel/default for gemini (`auto`) and opencode
/// (`openai/gpt-5.2-codex`); other vendors emit no `default` key.
fn common_cli_fields(command_default: &str, model_default: Option<&str>) -> Vec<Value> {
    vec![
        field(
            "command",
            "text",
            Some(json!(command_default)),
            None,
            false,
            None,
        ),
        match model_default {
            Some(default) => field("model", "text", Some(json!(default)), None, false, None),
            None => field("model", "text", None, None, false, None),
        },
        field("cwd", "text", None, None, false, None),
        field(
            "sessionId",
            "text",
            None,
            Some("Resume session id; empty means a fresh session"),
            false,
            None,
        ),
        field(
            "timeoutSec",
            "number",
            None,
            Some("Run timeout in seconds; empty uses the server default"),
            false,
            None,
        ),
        field("graceSec", "number", Some(json!(20)), None, false, None),
        field(
            "dangerouslySkipPermissions",
            "toggle",
            Some(json!(false)),
            None,
            false,
            None,
        ),
    ]
}

/// Field descriptors for one concrete type (contract section 10.3,
/// emitted order pinned). `None` for every non-concrete type.
pub(crate) fn config_fields(type_id: &str) -> Option<Vec<Value>> {
    let fields = match type_id {
        "claude_local" => {
            let mut fields = common_cli_fields("claude", None);
            fields.push(field(
                "effort",
                "select",
                None,
                None,
                false,
                Some(select_options(&["low", "medium", "high", "xhigh", "max"])),
            ));
            fields.push(field(
                "chrome",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "maxTurnsPerRun",
                "number",
                Some(json!(0)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "managedAiConnection",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields
        }
        "codex_local" => {
            let mut fields = common_cli_fields("codex", None);
            fields.push(field(
                "modelReasoningEffort",
                "text",
                None,
                None,
                false,
                None,
            ));
            fields.push(field(
                "search",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "fastMode",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "skipGitRepoCheck",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "networkAccess",
                "toggle",
                Some(json!(true)),
                None,
                false,
                None,
            ));
            fields
        }
        "gemini_local" => {
            let mut fields = common_cli_fields("gemini", Some("auto"));
            fields.push(field(
                "sandbox",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields
        }
        "opencode_local" => {
            let mut fields = common_cli_fields("opencode", Some("openai/gpt-5.2-codex"));
            fields.push(field("variant", "text", None, None, false, None));
            // No default emitted: unset means the parser probes the
            // environment at execute time (contract section 10.3).
            fields.push(field("printLogs", "toggle", None, None, false, None));
            fields
        }
        "cursor_cloud" => vec![
            // Secret-valued key described by name only: never
            // defaulted or echoed (Phase 5 contract section 7.4).
            field("apiKey", "text", None, None, false, None),
            field(
                "baseUrl",
                "text",
                Some(json!("https://api.cursor.com")),
                None,
                false,
                None,
            ),
            field("model", "text", None, None, false, None),
            field("agentId", "text", None, None, false, None),
            field(
                "autoCreatePR",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ),
        ],
        // Legacy adapter: retained byte-identical so existing
        // `cursor` configurations keep executing; new
        // configurations should use `grok_local` (Phase 6
        // contract section 4.6). Comment only, no wire change.
        "cursor" => {
            let mut fields = common_cli_fields("agent", None);
            fields.push(field(
                "mode",
                "select",
                None,
                None,
                false,
                Some(select_options(&["plan", "ask"])),
            ));
            fields
        }
        "grok_local" => {
            let mut fields = common_cli_fields("grok", None);
            fields.push(field("reasoningEffort", "text", None, None, false, None));
            fields.push(field(
                "maxTurns",
                "number",
                Some(json!(0)),
                Some("Also accepted as maxTurnsPerRun when maxTurns is absent"),
                false,
                None,
            ));
            fields.push(field("permissionMode", "text", None, None, false, None));
            fields.push(field(
                "disableWebSearch",
                "toggle",
                Some(json!(true)),
                None,
                false,
                None,
            ));
            // Session split (Phase 6 contract section 4.2):
            // `sessionId` resumes; these configure a fresh
            // session instead. Enum/shape enforced server-side
            // in the adapter, descriptors stay scalar here.
            fields.push(field("newSessionId", "text", None, None, false, None));
            fields.push(field(
                "forkSession",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "continueSession",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields
        }
        "kimi_local" => {
            let mut fields = common_cli_fields("kimi", None);
            fields.push(field(
                "effort",
                "text",
                None,
                Some("Forwarded to the CLI as thinking effort env"),
                false,
                None,
            ));
            fields
        }
        "pi_local" => {
            let mut fields = common_cli_fields("pi", None);
            fields.push(field("provider", "text", None, None, false, None));
            fields.push(field("thinking", "text", None, None, false, None));
            fields
        }
        "process" => vec![
            field("command", "text", None, None, false, None),
            field("cwd", "text", None, None, false, None),
            field("timeoutSec", "number", None, None, false, None),
            field("graceSec", "number", Some(json!(15)), None, false, None),
        ],
        "http" => vec![
            field("url", "text", None, None, true, None),
            field(
                "method",
                "text",
                None,
                Some("HTTP method, e.g. POST"),
                false,
                None,
            ),
            field("timeoutSec", "number", None, None, false, None),
            field(
                "allowPrivate",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ),
        ],
        "hermes_gateway" => vec![
            field("apiBaseUrl", "text", None, None, true, None),
            // Key name and hint only: the value is operator config,
            // never a descriptor default (contract section 10.4).
            field(
                "apiKey",
                "text",
                None,
                Some("Bearer token for the gateway; stored in adapter config"),
                false,
                None,
            ),
            field(
                "timeoutSec",
                "number",
                None,
                Some("Run timeout in seconds; empty uses the default of 600"),
                false,
                None,
            ),
            field(
                "pollIntervalMs",
                "number",
                Some(json!(1000)),
                None,
                false,
                None,
            ),
            field(
                "sessionKeyStrategy",
                "select",
                Some(json!("issue")),
                None,
                false,
                Some(select_options(&["issue", "agent", "run", "none"])),
            ),
            field(
                "allowPrivate",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ),
            field(
                "allowInsecureHttp",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ),
        ],
        "hermes_local" => {
            let mut fields = common_cli_fields("hermes", Some("auto"));
            fields.push(field(
                "quiet",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields.push(field("provider", "text", None, None, false, None));
            fields.push(field(
                "maxTurnsPerRun",
                "number",
                Some(json!(0)),
                None,
                false,
                None,
            ));
            fields.push(field("toolsets", "text", None, None, false, None));
            fields.push(field(
                "persistSession",
                "toggle",
                Some(json!(true)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "worktreeMode",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "checkpoints",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields.push(field(
                "verbose",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ));
            fields
        }
        "openclaw_gateway" => vec![
            field("url", "text", None, None, true, None),
            // Key name only: the PEM value is operator secret config,
            // never a descriptor default (contract section 10.4).
            field("devicePrivateKeyPem", "text", None, None, false, None),
            field(
                "disableDeviceAuth",
                "toggle",
                Some(json!(false)),
                None,
                false,
                None,
            ),
            field("sessionKey", "text", None, None, false, None),
            field("timeoutSec", "number", None, None, false, None),
        ],
        _ => return None,
    };
    Some(fields)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::services::model_http::tests::Canned;
    use crate::services::model_http::{Lost, NoCatalog};

    fn query(raw: Value) -> Query<ModelsQuery> {
        Query(serde_json::from_value(raw).unwrap())
    }

    impl World {
        async fn offered(
            &self,
            by: &Actor,
            type_id: &str,
            more: Value,
        ) -> Result<Vec<Model>, ApiError> {
            let at = Path((self.company.to_string(), type_id.to_owned()));
            let answer = models(State(self.state.clone()), by.clone(), at, query(more));
            answer.await.map(|Json(all)| all)
        }
    }

    #[tokio::test]
    async fn each_type_offers_its_models() {
        let mut w = World::new().await;
        w.state.adapter_models = Arc::new(AdapterModels::new(Default::default()));
        w.state.model_http = Canned::new(Err(Lost::Failed));
        let found = w.offered(&w.ann, "codex_local", json!({})).await.unwrap();
        assert_eq!(found.len(), adapter_models::count("codex_local"));
        let of = |more: Value| w.offered(&w.ann, "opencode_local", more);
        let answers = [
            w.offered(&w.ann, "acpx_local", json!({})).await,
            w.offered(&Actor::None, "codex_local", json!({})).await,
            of(json!({ "poolId": "p" })).await,
            of(json!({ "environmentId": "gone" })).await,
            of(json!({ "provider": "openrouter" })).await,
        ];
        assert_eq!(answers.map(status_of), [422, 401, 422, 404, 503]);
    }

    #[tokio::test]
    async fn openrouter_tells_its_own() {
        let mut w = World::new().await;
        let mut canned = Canned::new(Err(Lost::Failed));
        let listed = json!([{ "id": "z/one", "label": "One" }]);
        Arc::get_mut(&mut canned).unwrap().models = Ok(listed.as_array().unwrap().clone());
        w.state.model_http = canned;
        let more = json!({ "provider": "openrouter", "refresh": "yes" });
        let found = w.offered(&w.ann, "opencode_local", more).await.unwrap();
        assert_eq!(
            json!(found),
            json!([{ "id": "openrouter/z/one", "label": "One" }])
        );
        let refused = ApiError::from(NoCatalog::Refused);
        assert_eq!(refused.status().as_u16(), 502);
    }

    #[tokio::test]
    async fn the_model_of_hermes_is_found() {
        let mut w = World::new().await;
        let home = std::env::temp_dir().join(format!("p44-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join(".hermes")).unwrap();
        let settings = home.join(".hermes/config.yaml");
        std::fs::write(settings, "model:\n  default: glm-5\n  api_key: hidden\n").unwrap();
        let env = [("HOME".to_owned(), home.to_str().unwrap().to_owned())];
        w.state.adapter_models = Arc::new(AdapterModels::new(env.into()));
        for (type_id, expected) in [
            (
                "hermes_local",
                json!({ "model": "glm-5", "provider": "", "source": "config" }),
            ),
            ("hermes_gateway", Value::Null),
        ] {
            let at = Path((w.company.to_string(), type_id.to_owned()));
            let found = detect_model(State(w.state.clone()), w.ann.clone(), at).await;
            assert_eq!(found.unwrap().0, expected);
        }
        std::fs::remove_dir_all(home).unwrap();
    }
    impl World {
        pub(crate) async fn tests(
            &self,
            by: &Actor,
            type_id: &str,
            body: Value,
        ) -> Result<Value, ApiError> {
            let at = Path((self.company.to_string(), type_id.to_owned()));
            let body = Json(serde_json::from_value(body).unwrap());
            let answer = test_setup(State(self.state.clone()), by.clone(), at, body);
            answer.await.map(|Json(told)| told)
        }

        async fn makes_managers(&self) {
            self.run(
                "UPDATE company_memberships SET membership_role = 'owner'",
                &[],
            )
            .await;
        }
    }

    fn codes(told: &Value) -> Vec<&str> {
        let checks = told["checks"].as_array().unwrap().iter();
        checks
            .map(|check| check["code"].as_str().unwrap())
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_agent_is_tested_before_it_is_made() {
        use std::os::unix::fs::PermissionsExt;
        let w = World::new().await;
        w.makes_managers().await;
        let home = std::env::temp_dir().join(format!("p45-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let claude = home.join("claude");
        let program = |does: &str| {
            std::fs::write(&claude, format!("#!/bin/sh\ncat > asked\n{does}\n")).unwrap();
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let config = json!({ "command": claude, "cwd": home });
        let test =
            |config: &Value| w.tests(&w.ann, "claude_local", json!({ "adapterConfig": config }));

        program(
            r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"Hello!"}'"#,
        );
        let told = test(&config).await.unwrap();
        assert_eq!(told["status"], "pass", "{told}");
        assert_eq!(codes(&told).last(), Some(&"claude_hello_probe_passed"));
        let asked = std::fs::read_to_string(home.join("asked")).unwrap();
        assert!(asked.contains("Respond with hello."));

        program("echo 'Invalid API key. Please run /login' >&2; exit 1");
        let told = test(&config).await.unwrap();
        assert_eq!(told["status"], "warn", "{told}");
        assert_eq!(
            codes(&told).last(),
            Some(&"claude_hello_probe_auth_required")
        );

        let gone = json!({ "command": home.join("gone/claude"), "cwd": home });
        let told = test(&gone).await.unwrap();
        assert_eq!(told["status"], "fail", "{told}");
        assert_eq!(codes(&told).last(), Some(&"claude_command_unresolvable"));
        let other = json!({ "command": "/bin/sh", "cwd": home });
        let told = test(&other).await.unwrap();
        assert_eq!(
            codes(&told).last(),
            Some(&"claude_hello_probe_skipped_custom_command")
        );
        for engine in [json!("acp"), json!(" acp ")] {
            let other = json!({
                "command": claude, "engine": engine, "acpCommand": "/bin/sh -c x", "cwd": home,
            });
            let told = test(&other).await.unwrap();
            assert_eq!(
                codes(&told).last(),
                Some(&"claude_hello_probe_skipped_custom_command")
            );
        }
        let missing = home.join("missing");
        for cwd in [json!("here"), json!(missing)] {
            let told = test(&json!({ "cwd": cwd })).await.unwrap();
            assert_eq!(codes(&told).last(), Some(&"claude_cwd_invalid"));
        }
        assert!(!missing.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_saved_agent_is_tested_with_what_it_hides() {
        use std::os::unix::fs::PermissionsExt;
        let w = World::new().await;
        w.makes_managers().await;
        let home = std::env::temp_dir().join(format!("p45-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let claude = home.join("claude");
        let program = "#!/bin/sh\ncat > /dev/null\nprintf %s \"$ANTHROPIC_API_KEY\" > key\n\
                       test -e slow && sleep 30\necho 'usage limit reached' >&2\nexit 1\n";
        std::fs::write(&claude, program).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let saves = async |config: &Value| {
            w.run(
                "UPDATE agents SET adapter_type = 'claude_local', adapter_config = ? WHERE id = ?",
                &[&config.to_string(), &w.writer.to_string()],
            )
            .await;
        };
        let key = "sk-ant-hidden-0123456789";
        let saved = json!({
            "command": claude, "cwd": home, "env": { "ANTHROPIC_API_KEY": key },
        });
        saves(&saved).await;
        let shown = crate::services::agent_config::masked(&saved);
        assert!(!shown.to_string().contains(key));
        let body = |config: &Value| json!({ "agentId": w.writer, "adapterConfig": config });
        let told = w.tests(&w.ann, "claude_local", body(&shown)).await.unwrap();
        assert_eq!(told["status"], "warn", "{told}");
        assert!(!told.to_string().contains(key));
        assert_eq!(std::fs::read_to_string(home.join("key")).unwrap(), key);
        // Not for a program of another type.
        let other = w.tests(&w.ann, "codex_local", body(&shown)).await;
        assert_eq!(status_of(other), 422);

        // Whoever goes away while it runs is on file all the same.
        let filed = async || {
            let sql = "SELECT COUNT(*) FROM activity_log WHERE action = 'agent.setup_tested'";
            let filed = sqlx::query_scalar::<_, i64>(sql).fetch_one(w.state.store.pool());
            filed.await.unwrap()
        };
        let before = filed().await;
        std::fs::write(home.join("slow"), "").unwrap();
        std::fs::remove_file(home.join("key")).unwrap();
        let begun = async {
            while !home.join("key").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            _ = w.tests(&w.ann, "claude_local", body(&shown)) => panic!("it should still run"),
            () = begun => {}
        }
        assert_eq!(filed().await, before + 1);

        // The keys of an agent for administrators are not for others, whatever
        // they leave out.
        std::fs::remove_file(home.join("key")).unwrap();
        let mut external = saved.clone();
        external["instructionsBundleMode"] = json!("external");
        external["instructionsRootPath"] = json!(home);
        external["instructionsEntryFile"] = json!("AGENTS.md");
        saves(&external).await;
        let told = w.tests(&w.ann, "claude_local", body(&shown)).await;
        assert_eq!(status_of(told), 403);
        assert!(!home.join("key").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn only_who_can_make_agents_tests_them() {
        let w = World::new().await;
        let agent = w
            .on(w
                .files_task(
                    &w.ann,
                    json!({ "title": "Fix it", "assigneeAgentId": w.writer }),
                )
                .await)
            .await;
        let nothing = json!({});
        w.run(
            "UPDATE company_memberships SET membership_role = 'viewer'",
            &[],
        )
        .await;
        assert_eq!(
            status_of(w.tests(&w.ann, "http", nothing.clone()).await),
            403
        );
        assert_eq!(
            status_of(w.tests(&agent, "http", nothing.clone()).await),
            403
        );
        w.makes_managers().await;
        let told = w.tests(&w.ann, "http", nothing).await.unwrap();
        assert_eq!(codes(&told).last(), Some(&"http_config_invalid"));
        // A key may be sent along for the test, or be a secret of the agent.
        let told = w.tests(&w.ann, "cursor_cloud", json!({})).await.unwrap();
        assert_eq!(codes(&told).last(), Some(&"cursor_cloud_config_invalid"));
        let bound = json!({ "type": "secret_ref", "secretId": Uuid::new_v4() });
        for sent in [
            json!({ "testCredentials": { "CURSOR_API_KEY": "key-of-a-test" } }),
            json!({ "adapterConfig": { "env": { "CURSOR_API_KEY": bound } } }),
        ] {
            let told = w.tests(&w.ann, "cursor_cloud", sent).await.unwrap();
            assert_eq!(told["status"], "pass", "{told}");
        }
        let url = json!({ "adapterConfig": { "url": "https://example.test/hook" } });
        let told = w.tests(&w.ann, "http", url).await.unwrap();
        assert_eq!(told["status"], "pass", "{told}");
        assert_eq!(codes(&told).last(), Some(&"http_hello_probe_skipped"));
        for wrong in [
            json!({ "agentId": Uuid::new_v4() }),
            json!({ "environmentId": "gone" }),
            json!({ "aiConnection": { "mode": "responsible_user" } }),
            json!({ "testCredentials": { "PATH": "/evil" } }),
            json!({ "adapterConfig": { "apiKey": "***REDACTED***" } }),
        ] {
            let status = status_of(w.tests(&w.ann, "http", wrong.clone()).await);
            assert!([404, 422].contains(&status), "{wrong}: {status}");
        }
    }
}
