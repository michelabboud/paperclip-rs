//! Adapter catalog endpoints (Phase 3 contract section 10).
//!
//! `GET /api/adapters` lists the concrete adapter types Phase 3 can
//! execute, and `GET /api/adapters/{type}/config-schema` returns the
//! static field descriptors for one type's `adapterConfig`.
//!
//! Descriptors are static literals describing config keys, JSON
//! types, required flags, and non-secret defaults only (section
//! 10.3/10.4): handlers never read the store, process env, files, or
//! secrets, and no array/object-shaped key (`args`, `extraArgs`,
//! `env`, `headers`, `payloadTemplate`), no `engine` field, and no
//! `meta` is ever emitted. The optional create/patch validation of
//! section 10.5 is not part of this lane.

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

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
}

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
    actor: Actor,
    Query(query): Query<ListAdaptersQuery>,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    if query.environment_id.is_some() && query.company_id.is_none() {
        return Err(ApiError::validation("environmentId requires companyId"));
    }
    let entries: Vec<Value> = CONCRETE_TYPES
        .iter()
        .map(|type_id| catalog_entry(type_id))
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
fn catalog_entry(type_id: &str) -> Value {
    let supports_acp = matches!(
        type_id,
        "claude_local" | "codex_local" | "gemini_local" | "kimi_local" | "grok_local"
    );
    json!({
        "type": type_id,
        "label": type_id,
        "source": "builtin",
        "modelsCount": 0,
        "modelCatalogRefreshable": false,
        "loaded": true,
        "disabled": false,
        "capabilities": {
            "supportsInstructionsBundle": false,
            "supportsSkills": false,
            "supportsLocalAgentJwt": false,
            "requiresMaterializedRuntimeSkills": false,
            "supportsAcp": supports_acp,
        },
    })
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
