//! Phase 33 C connection READ routes + Phase 36 CW
//! connection WRITE routes (contract
//! `docs/plans/2026-12-09-phase36-contract.md`
//! E36-6..E36-14): list/get plus POST create, PATCH
//! update, DELETE soft-archive over the 0054 widened
//! `tool_connections` substrate (DB lane E36-1..E36-5).
//!
//! Gates are board-only (bounded divergence E36-6):
//! upstream allows permitted agents/creators under
//! `connections:configure`; Rust has no capability
//! substrate, so same-company agents answer 403 `board
//! access required` (house `require_company_board`
//! composition) — fail-closed, never unfiltered agent
//! writes. The single `connection_json` projection
//! carries exactly the 22 E36-11 keys on every verb;
//! credential REFS are returned parsed; secret values
//! never appear.
//!
//! Deferred loud (E36-8/E36-9/E36-10/E36-12): grant/
//! binding/runtime side-effects, the DELETE `removal`
//! summary + stored-content deletion (`deleteStoredContent`
//! is accepted and IGNORED — CW deletes less than asked;
//! no `contentDeletion` key is emitted), Google-Sheets
//! normalization, remote-endpoint/stdio-template guards,
//! and the channel service guards.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use paperclip_db::{NewToolApplication, NewToolConnection, ToolConnectionPatch, ToolConnectionRow};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_secrets::{manages_sign_ins, require_sign_in_manager};

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

const NOT_FOUND: &str = "Tool connection not found";
const SECRET_OWNERSHIP: &str = "Tool connection credential secrets must belong to the same company";
const TRANSPORTS_CREATE: &[&str] = &["mcp_remote", "rest_api", "local_stdio", "chat_sdk", "voice"];
const PURPOSES: &[&str] = &["tool", "channel"];
const AUTH_KINDS: &[&str] = &["oauth", "api_key", "none"];
const OWNERSHIPS: &[&str] = &["platform_shared", "platform_provisioned", "customer", "dcr"];
const CREDENTIAL_POLICIES: &[&str] = &["shared", "per_user", "per_user_with_fallback", "per_agent"];
const STATUSES: &[&str] = &["draft", "active", "disabled", "archived"];
const KINDS: &[&str] = &["managed"];
const PLACEMENTS: &[&str] = &["header", "env", "url"];

/// Recognized PATCH keys (E36-9): create fields minus
/// `applicationId` (an unknown key on PATCH, stripped).
const PATCH_KEYS: &[&str] = &[
    "agentInstructions",
    "applicationName",
    "name",
    "connectionPurpose",
    "transport",
    "authKind",
    "credentialPolicy",
    "ownership",
    "status",
    "connectionKind",
    "config",
    "transportConfig",
    "credentialRefs",
    "credentialSecretRefs",
    "enabled",
];

/// Anchored upstream sensitive-key pattern enumerated
/// as exact lowercase strings (E36-7; upstream
/// `validators/tool-access.ts:114-115`). Compared
/// case-insensitively by exact equality — substring
/// matching is wrong here and must not be reused.
const SENSITIVE_KEYS: &[&str] = &[
    "access-key",
    "access-key-id",
    "access-key_id",
    "access-keyid",
    "access_key",
    "access_key-id",
    "access_key_id",
    "access_keyid",
    "accesskey",
    "accesskey-id",
    "accesskey_id",
    "accesskeyid",
    "api-key",
    "api_key",
    "apikey",
    "authorization",
    "bearer",
    "client-secret",
    "client_secret",
    "clientsecret",
    "credential",
    "credentials",
    "jwt",
    "passwd",
    "password",
    "private-key",
    "private_key",
    "privatekey",
    "refresh-token",
    "refresh_token",
    "refreshtoken",
    "secret",
    "secret-access-key",
    "secret-access_key",
    "secret-accesskey",
    "secret-key",
    "secret_access-key",
    "secret_access_key",
    "secret_accesskey",
    "secret_key",
    "secretaccess-key",
    "secretaccess_key",
    "secretaccesskey",
    "secretkey",
    "session-token",
    "session_token",
    "sessiontoken",
    "token",
];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{companyId}/tools/connections",
            get(list_tool_connections).post(create_tool_connection),
        )
        .route(
            "/api/tool-connections/{connectionId}",
            get(get_tool_connection)
                .patch(update_tool_connection)
                .delete(delete_tool_connection),
        )
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message)
}

/// Malformed company segment answers 404 (no oracle
/// about the id shape; `routes_skill_sources`
/// precedent, verbatim message).
fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

/// Board after the company gate: cross-company answers
/// 404 from `require_company`; same-company agents 403.
fn require_company_board(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    actor.require_board()
}

/// Load-before-gate mask (Phase 36 MEDIUM): on the
/// single-connection surfaces the row loads before
/// gating, so a cross-company 404 must answer the same
/// body as a missing id — otherwise existence (and the
/// owning company id) leaks through the gate message.
/// 401/403 pass through unchanged.
fn require_company_board_masked(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    require_company_board(actor, company_id).map_err(|err| match err {
        ApiError::NotFound(_) => ApiError::not_found(NOT_FOUND),
        other => other,
    })
}

/// Board identity for audit stamps (`routes_skill_sources`
/// house helper): the session/board-key user id, or the
/// shared `local-board` for the nil-UUID implicit board.
pub(crate) fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

/// Stored refs TEXT parsed leniently (E36-11):
/// malformed or non-array JSON answers `[]`
/// (fail-closed — fewer refs shown, never invented).
fn refs_json(text: &str) -> Value {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(|value| value.is_array())
        .unwrap_or_else(|| json!([]))
}

/// Stored config TEXT parsed leniently (E36-11):
/// malformed or non-object JSON answers `{}`.
fn object_json(text: &str) -> Value {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}))
}

/// Stored agent-instructions TEXT (E36-11): NULL or
/// malformed/non-object answers `null`.
fn agent_instructions_json(text: Option<&str>) -> Value {
    match text {
        None => Value::Null,
        Some(text) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(|value| value.is_object())
            .unwrap_or(Value::Null),
    }
}

/// Single route-layer projection (E36-11): exactly the
/// 22 widened keys on every verb. Timestamps echo the
/// stored TEXT verbatim (E36-2).
pub(crate) fn connection_json(row: &ToolConnectionRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "applicationId": row.application_id.to_string(),
        "name": row.name,
        "uid": row.uid,
        "connectionKind": row.connection_kind,
        "connectionPurpose": row.connection_purpose,
        "ownership": row.ownership,
        "transport": row.transport,
        "authKind": row.auth_kind,
        "credentialPolicy": row.credential_policy,
        "status": row.status,
        "enabled": row.enabled,
        "agentInstructions": agent_instructions_json(row.agent_instructions.as_deref()),
        "config": object_json(&row.config),
        "transportConfig": object_json(&row.transport_config),
        "credentialRefs": refs_json(&row.credential_refs),
        "credentialSecretRefs": refs_json(&row.credential_secret_refs),
        "createdByAgentId": row.created_by_agent_id.map(|id| id.to_string()),
        "createdByUserId": row.created_by_user_id,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
        "healthStatus": row.health_status,
        "healthMessage": row.health_message,
        "healthCheckedAt": row.health_checked_at,
        "lastHealthAt": row.last_health_at,
        "lastCatalogRefreshAt": row.last_catalog_refresh_at,
        "lastError": row.last_error,
    })
}

/// Port of upstream `identifiers.ts:4-13` (E36-8):
/// trim, lowercase, each maximal run of non-
/// `[a-z0-9._:-]` chars becomes one `-`, strip edge
/// `-`, take 160 chars, empty answers `tool`.
fn normalize_key(input: &str) -> String {
    let lowered = input.trim().to_lowercase();
    let mut out = String::new();
    let mut in_bad_run = false;
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-') {
            out.push(ch);
            in_bad_run = false;
        } else if !in_bad_run {
            out.push('-');
            in_bad_run = true;
        }
    }
    let taken: String = out.trim_matches('-').chars().take(160).collect();
    if taken.is_empty() {
        "tool".to_owned()
    } else {
        taken
    }
}

/// Port of upstream `identifiers.ts:15-17` (E36-8).
fn connection_uid(namespace: &str, name: &str, id: Uuid) -> String {
    format!(
        "{}/{}-{}",
        normalize_key(namespace),
        normalize_key(name),
        &id.to_string()[..8]
    )
}

/// Auto-application type mapping (E36-8 pinned bounded
/// subset; the app-definition detectors stay deferred).
fn auto_application_type(transport: &str) -> &'static str {
    match transport {
        "mcp_remote" => "mcp_http",
        "local_stdio" => "mcp_stdio",
        _ => "rest_api",
    }
}

fn is_sensitive_key(key: &str) -> bool {
    SENSITIVE_KEYS.contains(&key.to_lowercase().as_str())
}

/// Recursive sensitive-key reject (E36-7): exact-key
/// check pre-order over objects and arrays, upstream
/// message verbatim naming the offending key.
fn reject_sensitive_keys(value: &Value) -> Result<(), ApiError> {
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                if is_sensitive_key(key) {
                    return Err(bad(format!(
                        "Tool access config cannot persist sensitive field: {key}. \
                         Use credentialSecretRefs instead."
                    )));
                }
                reject_sensitive_keys(nested)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                reject_sensitive_keys(item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn as_str<'a>(value: &'a Value, field: &str) -> Result<&'a str, ApiError> {
    value
        .as_str()
        .ok_or_else(|| bad(format!("{field} must be a string")))
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// Required trimmed string field of an object (Zod
/// `.trim().min().max()` shape, E36-7).
fn req_trimmed(
    obj: &Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<String, ApiError> {
    let raw = obj
        .get(key)
        .ok_or_else(|| bad(format!("{key} is required")))?;
    let trimmed = as_str(raw, key)?.trim();
    let len = char_len(trimmed);
    if !(min..=max).contains(&len) {
        return Err(bad(format!(
            "{key} must be between {min} and {max} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Optional trimmed string field; present-but-wrong-type
/// or out-of-length answers 400 (E36-7).
fn opt_trimmed(
    obj: &Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None => Ok(None),
        Some(raw) => {
            let trimmed = as_str(raw, key)?.trim();
            let len = char_len(trimmed);
            if !(min..=max).contains(&len) {
                return Err(bad(format!(
                    "{key} must be between {min} and {max} characters"
                )));
            }
            Ok(Some(trimmed.to_owned()))
        }
    }
}

/// Optional enum field; membership is shape (400, E36-7).
fn opt_enum(
    obj: &Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None => Ok(None),
        Some(raw) => {
            let text = as_str(raw, key)?;
            if allowed.contains(&text) {
                Ok(Some(text.to_owned()))
            } else {
                Err(bad(format!("{key} is not a supported value")))
            }
        }
    }
}

/// Positive-integer JSON number (Zod `.int().positive()`).
fn positive_int_value(value: &Value, field: &str) -> Result<Value, ApiError> {
    let positive = match value {
        Value::Number(number) => match number.as_u64() {
            Some(unsigned) if unsigned >= 1 => Some(unsigned),
            _ => match number.as_f64() {
                Some(float)
                    if float.fract() == 0.0 && (1.0..=9_007_199_254_740_991.0).contains(&float) =>
                {
                    Some(float as u64)
                }
                _ => None,
            },
        },
        _ => None,
    };
    positive
        .map(|unsigned| json!(unsigned))
        .ok_or_else(|| bad(format!("{field} must be a positive integer")))
}

/// Ref `version`/`versionSelector` union (E36-7):
/// the literal `"latest"` or a positive integer.
fn version_or_latest(value: &Value, field: &str) -> Result<Value, ApiError> {
    match value {
        Value::String(text) if text == "latest" => Ok(json!("latest")),
        other => positive_int_value(other, field),
    }
}

/// Required GUID string field (Zod `.guid()` shape).
fn req_guid(obj: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    let raw = obj
        .get(key)
        .ok_or_else(|| bad(format!("{key} is required")))?;
    let text = as_str(raw, key)?;
    let id = Uuid::parse_str(text).map_err(|_| bad(format!("{key} must be a UUID")))?;
    // One way to write it, by which it is found again.
    Ok(id.to_string())
}

/// One `credentialRefs` item (E36-7; upstream
/// `mcpConnectionCredentialRefSchema`): normalized to
/// the schema keys only (unknown keys stripped).
fn parse_credential_ref(item: &Value) -> Result<Value, ApiError> {
    let obj = item
        .as_object()
        .ok_or_else(|| bad("credentialRefs entries must be objects"))?;
    let name = req_trimmed(obj, "name", 1, 120)?;
    let secret_id = req_guid(obj, "secretId")?;
    let placement_raw = obj
        .get("placement")
        .ok_or_else(|| bad("placement is required"))?;
    let placement = as_str(placement_raw, "placement")?;
    if !PLACEMENTS.contains(&placement) {
        return Err(bad("placement is not a supported value"));
    }
    let key = req_trimmed(obj, "key", 1, 160)?;
    let mut out = Map::new();
    out.insert("name".to_owned(), json!(name));
    out.insert("secretId".to_owned(), json!(secret_id));
    if let Some(version) = obj.get("version") {
        out.insert("version".to_owned(), version_or_latest(version, "version")?);
    }
    out.insert("placement".to_owned(), json!(placement));
    out.insert("key".to_owned(), json!(key));
    if let Some(prefix) = obj.get("prefix") {
        let value = match prefix {
            Value::Null => Value::Null,
            Value::String(text) => {
                if char_len(text) > 120 {
                    return Err(bad("prefix must be at most 120 characters"));
                }
                json!(text)
            }
            _ => return Err(bad("prefix must be a string")),
        };
        out.insert("prefix".to_owned(), value);
    }
    Ok(Value::Object(out))
}

/// One `credentialSecretRefs` item (E36-7; upstream
/// `toolCredentialSecretRefSchema`): normalized to the
/// schema keys only. `projectionClass`/`expiresAt` are
/// checked as strings only (enum membership deferred
/// loud, E36-7 register).
fn parse_credential_secret_ref(item: &Value) -> Result<Value, ApiError> {
    let obj = item
        .as_object()
        .ok_or_else(|| bad("credentialSecretRefs entries must be objects"))?;
    let secret_id = req_guid(obj, "secretId")?;
    let config_path = req_trimmed(obj, "configPath", 1, 200)?;
    let mut out = Map::new();
    out.insert("secretId".to_owned(), json!(secret_id));
    if let Some(selector) = obj.get("versionSelector") {
        out.insert(
            "versionSelector".to_owned(),
            version_or_latest(selector, "versionSelector")?,
        );
    }
    out.insert("configPath".to_owned(), json!(config_path));
    if let Some(required) = obj.get("required") {
        let flag = required
            .as_bool()
            .ok_or_else(|| bad("required must be a boolean"))?;
        out.insert("required".to_owned(), json!(flag));
    }
    if let Some(label) = obj.get("label") {
        let value = match label {
            Value::Null => Value::Null,
            Value::String(text) => {
                let trimmed = text.trim();
                if char_len(trimmed) > 120 {
                    return Err(bad("label must be at most 120 characters"));
                }
                json!(trimmed)
            }
            _ => return Err(bad("label must be a string")),
        };
        out.insert("label".to_owned(), value);
    }
    if let Some(projection_class) = obj.get("projectionClass") {
        out.insert(
            "projectionClass".to_owned(),
            json!(as_str(projection_class, "projectionClass")?),
        );
    }
    if let Some(allowlist_key) = obj.get("projectionAllowlistKey") {
        let value = match allowlist_key {
            Value::Null => Value::Null,
            Value::String(text) => {
                let trimmed = text.trim();
                let len = char_len(trimmed);
                if !(1..=160).contains(&len) {
                    return Err(bad(
                        "projectionAllowlistKey must be between 1 and 160 characters",
                    ));
                }
                json!(trimmed)
            }
            _ => return Err(bad("projectionAllowlistKey must be a string")),
        };
        out.insert("projectionAllowlistKey".to_owned(), value);
    }
    if let Some(key_class) = opt_trimmed(obj, "keyScope", 1, 160)? {
        out.insert("keyScope".to_owned(), json!(key_class));
    }
    if let Some(expires_at) = obj.get("expiresAt") {
        out.insert(
            "expiresAt".to_owned(),
            json!(as_str(expires_at, "expiresAt")?),
        );
    }
    Ok(Value::Object(out))
}

/// `agentInstructions` value (E36-7; upstream
/// `connectionAgentInstructionsSchema`): outer `None`
/// is an explicit JSON null (PATCH clears); `Some`
/// carries the normalized object.
fn parse_agent_instructions(value: &Value) -> Result<Option<Value>, ApiError> {
    if value.is_null() {
        return Ok(None);
    }
    let obj = value
        .as_object()
        .ok_or_else(|| bad("agentInstructions must be an object"))?;
    let enabled = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad("agentInstructions.enabled must be a boolean"))?;
    let text = req_trimmed(obj, "text", 1, 2000)?;
    let mut out = Map::new();
    out.insert("enabled".to_owned(), json!(enabled));
    out.insert("text".to_owned(), json!(text));
    if let Some(template) = obj.get("template") {
        let template_obj = template
            .as_object()
            .ok_or_else(|| bad("agentInstructions.template must be an object"))?;
        let template_id = req_trimmed(template_obj, "id", 1, 160)?;
        let version_raw = template_obj
            .get("version")
            .ok_or_else(|| bad("agentInstructions.template.version is required"))?;
        let version = positive_int_value(version_raw, "agentInstructions.template.version")?;
        let mut template_out = Map::new();
        template_out.insert("id".to_owned(), json!(template_id));
        template_out.insert("version".to_owned(), version);
        out.insert("template".to_owned(), Value::Object(template_out));
    }
    Ok(Some(Value::Object(out)))
}

/// Optional `config`/`transportConfig` record (E36-7):
/// must be an object and carry no sensitive key anywhere.
fn opt_config(obj: &Map<String, Value>, key: &str) -> Result<Option<Value>, ApiError> {
    match obj.get(key) {
        None => Ok(None),
        Some(value) => {
            if !value.is_object() {
                return Err(bad(format!("{key} must be an object")));
            }
            reject_sensitive_keys(value)?;
            Ok(Some(value.clone()))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyMode {
    Create,
    Patch,
}

/// Shape-validated write body (E36-7/E36-9). Presence is
/// tracked per field; unknown keys are stripped (never
/// read), including `credentialParts`.
struct ConnectionBody {
    name: Option<String>,
    application_name: Option<String>,
    application_id: Option<Uuid>,
    connection_purpose: Option<String>,
    transport: Option<String>,
    auth_kind: Option<String>,
    credential_policy: Option<String>,
    ownership: Option<String>,
    status: Option<String>,
    connection_kind: Option<String>,
    config: Option<Value>,
    transport_config: Option<Value>,
    credential_refs: Option<Vec<Value>>,
    credential_secret_refs: Option<Vec<Value>>,
    enabled: Option<bool>,
    /// Outer `None` = key absent; `Some(None)` = explicit
    /// null; `Some(Some(object))` = value (E36-9 tri-state).
    agent_instructions: Option<Option<Value>>,
}

fn parse_connection_body(body: &Value, mode: BodyMode) -> Result<ConnectionBody, ApiError> {
    let obj = body
        .as_object()
        .ok_or_else(|| bad("request body must be a JSON object"))?;
    let name = opt_trimmed(obj, "name", 1, 160)?;
    if mode == BodyMode::Create && name.is_none() {
        return Err(bad("name is required"));
    }
    let application_id = if mode == BodyMode::Create {
        match obj.get("applicationId") {
            None => None,
            Some(raw) => {
                let text = as_str(raw, "applicationId")?;
                Some(Uuid::parse_str(text).map_err(|_| bad("applicationId must be a UUID"))?)
            }
        }
    } else {
        None
    };
    let credential_refs = match obj.get("credentialRefs") {
        None => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(parse_credential_ref)
                .collect::<Result<Vec<Value>, ApiError>>()?,
        ),
        Some(_) => return Err(bad("credentialRefs must be an array")),
    };
    let credential_secret_refs = match obj.get("credentialSecretRefs") {
        None => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(parse_credential_secret_ref)
                .collect::<Result<Vec<Value>, ApiError>>()?,
        ),
        Some(_) => return Err(bad("credentialSecretRefs must be an array")),
    };
    let enabled = match obj.get("enabled") {
        None => None,
        Some(value) => Some(
            value
                .as_bool()
                .ok_or_else(|| bad("enabled must be a boolean"))?,
        ),
    };
    let agent_instructions = match obj.get("agentInstructions") {
        None => None,
        Some(value) => Some(parse_agent_instructions(value)?),
    };
    if mode == BodyMode::Patch && !PATCH_KEYS.iter().any(|key| obj.contains_key(*key)) {
        return Err(bad("At least one tool connection field is required"));
    }
    Ok(ConnectionBody {
        name,
        application_name: opt_trimmed(obj, "applicationName", 1, 160)?,
        application_id,
        connection_purpose: opt_enum(obj, "connectionPurpose", PURPOSES)?,
        transport: opt_enum(obj, "transport", TRANSPORTS_CREATE)?,
        auth_kind: opt_enum(obj, "authKind", AUTH_KINDS)?,
        credential_policy: opt_enum(obj, "credentialPolicy", CREDENTIAL_POLICIES)?,
        ownership: opt_enum(obj, "ownership", OWNERSHIPS)?,
        status: opt_enum(obj, "status", STATUSES)?,
        connection_kind: opt_enum(obj, "connectionKind", KINDS)?,
        config: opt_config(obj, "config")?,
        transport_config: opt_config(obj, "transportConfig")?,
        credential_refs,
        credential_secret_refs,
        enabled,
        agent_instructions,
    })
}

fn secret_ids(refs: &[Value]) -> Vec<&str> {
    refs.iter()
        .filter_map(|item| item.get("secretId").and_then(Value::as_str))
        .collect()
}

/// Same-company ownership over merged credential refs
/// (E36-7/E36-8/E36-9): every `secretId` must resolve
/// to a secret row owned by this company, else the
/// pinned 422. Unparseable ids (only reachable from
/// merged pre-existing rows) fail the same way.
async fn assert_secret_ownership(
    state: &AppState,
    company_id: Uuid,
    refs: &[Value],
) -> Result<(), ApiError> {
    for raw in secret_ids(refs) {
        let owned = match Uuid::parse_str(raw) {
            Ok(secret_id) => state
                .store
                .get_secret(secret_id)
                .await?
                .is_some_and(|secret| secret.company_id == company_id),
            Err(_) => false,
        };
        if !owned {
            return Err(ApiError::validation(SECRET_OWNERSHIP));
        }
    }
    Ok(())
}

/// A connection is changed by whoever made it or by those who manage them (TS
/// `assertToolConnectionConfigureAccess`), and only these choose other saved
/// secrets for it.
async fn require_own_or_manager(
    state: &AppState,
    actor: &Actor,
    connection: &ToolConnectionRow,
    refs: &[Value],
) -> Result<(), ApiError> {
    if manages_sign_ins(state, actor, connection.company_id).await? {
        return Ok(());
    }
    let mut known = refs_array(&connection.credential_refs);
    known.extend(refs_array(&connection.credential_secret_refs));
    let known = secret_ids(&known);
    let is_new = |id: &&str| !known.contains(id);
    let by = board_user_id(actor);
    if connection.created_by_user_id.as_deref() != Some(by.as_str())
        || secret_ids(refs).iter().any(is_new)
    {
        return Err(ApiError::forbidden(
            "Only the connection creator or a connection manager can configure, reconnect, or \
             delete this connection",
        ));
    }
    Ok(())
}

/// A connection takes what signs in on it along to wherever it leads. So only
/// those who manage connections change that, unless all of it is of whoever asks.
pub(crate) async fn require_may_lead_elsewhere(
    state: &AppState,
    actor: &Actor,
    connection: &ToolConnectionRow,
    refs: &[Value],
) -> Result<(), ApiError> {
    let company = connection.company_id;
    let by = Some(board_user_id(actor));
    let sign_ins = state
        .store
        .list_tool_connection_grants(company, connection.id);
    let mut is_own = true;
    let mut refs = refs.to_vec();
    for one in sign_ins.await? {
        if one.status == "revoked" {
            continue;
        }
        match one.kind.as_str() {
            "user" => is_own &= one.subject_user_id == by,
            // Whoever filed it need not be who signed in.
            _ => refs.extend(refs_array(&one.credential_secret_refs)),
        }
    }
    match is_own && is_all_from(state, actor, &refs).await? {
        true => Ok(()),
        false => require_sign_in_manager(state, actor, company).await,
    }
}

/// Whether whoever asks has saved all these secrets, with the values they have now.
pub(crate) async fn is_all_from(
    state: &AppState,
    actor: &Actor,
    refs: &[Value],
) -> Result<bool, ApiError> {
    let by = board_user_id(actor);
    for id in secret_ids(refs) {
        let Ok(id) = Uuid::parse_str(id) else {
            continue;
        };
        let secret = state.store.get_secret(id).await?;
        let saved_by = secret.and_then(|secret| secret.created_by_user_id);
        if saved_by.is_none_or(|saved_by| saved_by != by) {
            return Ok(false);
        }
        // Somebody else can have put another value in it.
        let versions = state.store.list_secret_versions(id).await?;
        if versions
            .first()
            .is_some_and(|now| now["createdByUserId"] != by)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// aiRouter pool guard (E36-9/E36-10): the existing
/// row's `config.aiRouter.pluginKey` is a string.
fn has_ai_router_plugin_key(row: &ToolConnectionRow) -> bool {
    object_json(&row.config)
        .get("aiRouter")
        .and_then(|router| router.get("pluginKey"))
        .is_some_and(Value::is_string)
}

fn refs_array(text: &str) -> Vec<Value> {
    match refs_json(text) {
        Value::Array(items) => items,
        _ => Vec::new(),
    }
}

/// Best-effort activity row (E36-14): counts-only
/// details, never secret names/values; failure never
/// fails the request (`routes_access` helper shape).
async fn log_connection_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    row: &ToolConnectionRow,
) {
    let (actor_type, actor_id) = match actor {
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::Board { user_id, .. } if !user_id.is_nil() => ("user", user_id.to_string()),
        Actor::Board { .. } | Actor::None => ("user", "board".to_owned()),
    };
    let credential_ref_count =
        refs_array(&row.credential_refs).len() + refs_array(&row.credential_secret_refs).len();
    let details = json!({
        "transport": row.transport,
        "status": row.status,
        "enabled": row.enabled,
        "credentialRefCount": credential_ref_count,
    });
    let _ = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            "tool_connection",
            &row.id.to_string(),
            None,
            actor.run_id(),
            &details,
        )
        .await;
}

async fn list_tool_connections(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    require_company_board(&actor, company_id)?;
    let rows = state.store.list_tool_connections(company_id).await?;
    let total = state.store.count_tool_connections(company_id).await?;
    let connections: Vec<Value> = rows.iter().map(connection_json).collect();
    // Upstream envelope formula (E36-11): computed from
    // the count query, never hardcoded; 0 today because
    // no hiding filter exists (archived rows included).
    let hidden_count = total - connections.len() as i64;
    ok(json!({
        "connections": connections,
        "hiddenCount": hidden_count,
    }))
}

async fn load_connection(state: &AppState, raw_id: &str) -> Result<ToolConnectionRow, ApiError> {
    // Malformed id answers the upstream 404 verbatim;
    // uid-form ids are a recorded divergence (UUID
    // only, E33-11 carried into E36-6).
    let connection_id = Uuid::parse_str(raw_id).map_err(|_| ApiError::not_found(NOT_FOUND))?;
    state
        .store
        .get_tool_connection_by_id(connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND))
}

async fn get_tool_connection(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
) -> JsonResult {
    let row = load_connection(&state, &connection_id).await?;
    // Row-load-before-gate is unavoidable (company
    // unknown until read; E36-6): missing and
    // cross-company both answer the same masked 404.
    require_company_board_masked(&actor, row.company_id)?;
    ok(connection_json(&row))
}

/// POST create (E36-6/E36-8): parse company → board
/// gate → shape 400s → semantic checks in upstream
/// service order → store create (409 passthrough,
/// E36-3) → activity → 201 bare projection. Grant/
/// binding/runtime side-effects are NOT performed
/// (substrates absent, E36-8 loud divergence).
pub(crate) async fn create_tool_connection(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let company_id = parse_company(&company_id)?;
    require_company_board(&actor, company_id)?;
    let parsed = parse_connection_body(&body, BodyMode::Create)?;
    let name = parsed.name.clone().ok_or_else(|| bad("name is required"))?;
    // Semantic order (E36-8 steps 1-5).
    let Some(transport) = parsed.transport.clone() else {
        return Err(bad("Tool connection transport is required"));
    };
    if parsed.connection_purpose.as_deref() == Some("channel") {
        return Err(ApiError::validation(
            "Only tool connections can be created here",
        ));
    }
    if transport == "chat_sdk" || transport == "voice" {
        return Err(ApiError::validation(
            "Chat and voice connections cannot be created here",
        ));
    }
    let credential_refs = parsed.credential_refs.clone().unwrap_or_default();
    let credential_secret_refs = parsed.credential_secret_refs.clone().unwrap_or_default();
    let mut owned_refs: Vec<Value> = credential_refs.clone();
    owned_refs.extend(credential_secret_refs.clone());
    assert_secret_ownership(&state, company_id, &owned_refs).await?;
    if !owned_refs.is_empty() {
        require_sign_in_manager(&state, &actor, company_id).await?;
    }
    let (application_id, application_to_create, namespace) = match parsed.application_id {
        Some(supplied_id) => {
            let app = state
                .store
                .get_tool_application(company_id, supplied_id)
                .await?
                .ok_or_else(|| ApiError::not_found("Tool application not found"))?;
            if (transport == "mcp_remote" && app.type_ != "mcp_http")
                || (transport == "local_stdio" && app.type_ != "mcp_stdio")
            {
                return Err(ApiError::validation(
                    "Connection transport must match application type",
                ));
            }
            let namespace = app
                .application_key
                .clone()
                .unwrap_or_else(|| app.name.clone());
            (supplied_id, None, namespace)
        }
        None => {
            let namespace = parsed
                .application_name
                .clone()
                .unwrap_or_else(|| name.clone());
            let app_id = paperclip_domain::new_id();
            let to_create = NewToolApplication {
                id: app_id,
                application_key: Some(normalize_key(&namespace)),
                name: namespace.clone(),
                type_: auto_application_type(&transport).to_owned(),
            };
            (app_id, Some(to_create), namespace)
        }
    };
    let auth_kind = parsed
        .auth_kind
        .clone()
        .unwrap_or_else(|| "none".to_owned());
    let credential_policy = parsed.credential_policy.clone().unwrap_or_else(|| {
        if auth_kind == "oauth" {
            "per_user".to_owned()
        } else {
            "shared".to_owned()
        }
    });
    let config = parsed
        .config
        .clone()
        .or_else(|| parsed.transport_config.clone())
        .unwrap_or_else(|| json!({}));
    let transport_config = parsed
        .transport_config
        .clone()
        .unwrap_or_else(|| config.clone());
    let agent_instructions = match &parsed.agent_instructions {
        Some(Some(value)) => Some(value.to_string()),
        _ => None,
    };
    let connection_id = paperclip_domain::new_id();
    let new = NewToolConnection {
        id: connection_id,
        application_id,
        application_to_create,
        name: name.clone(),
        uid: connection_uid(&namespace, &name, connection_id),
        connection_kind: parsed
            .connection_kind
            .clone()
            .unwrap_or_else(|| "managed".to_owned()),
        connection_purpose: "tool".to_owned(),
        ownership: parsed
            .ownership
            .clone()
            .unwrap_or_else(|| "customer".to_owned()),
        transport,
        auth_kind,
        credential_policy,
        status: parsed.status.clone().unwrap_or_else(|| "draft".to_owned()),
        enabled: parsed.enabled.unwrap_or(false),
        agent_instructions,
        config: config.to_string(),
        transport_config: transport_config.to_string(),
        credential_refs: Value::Array(credential_refs).to_string(),
        credential_secret_refs: Value::Array(credential_secret_refs).to_string(),
        created_by_agent_id: None,
        created_by_user_id: Some(board_user_id(&actor)),
    };
    let row = state.store.create_tool_connection(company_id, &new).await?;
    // W3-26: TS create ensures a runtime slot for local_stdio.
    crate::routes_tool_runtime_slots::ensure_slot_for_connection(&state, &row).await?;
    log_connection_activity(&state, &actor, company_id, "tool_connection.created", &row).await;
    Ok((StatusCode::CREATED, Json(connection_json(&row))))
}

pub(crate) const AI_RECONNECT_ONLY: &str = "Use AI account reconnect to change credentials. Provider, sign-in method, and ownership cannot be changed.";

/// PATCH update (E36-6/E36-9): parse + load (404) →
/// board gate → shape 400s → aiRouter pluginKey guard
/// → merged-refs ownership 422 → store update → 200.
/// Ignored-but-recognized keys are shape-validated by
/// the parser and never written; `status:"archived"`
/// here writes status ONLY (no ref clearing).
pub(crate) async fn update_tool_connection(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let existing = load_connection(&state, &connection_id).await?;
    require_company_board_masked(&actor, existing.company_id)?;
    let parsed = parse_connection_body(&body, BodyMode::Patch)?;
    if has_ai_router_plugin_key(&existing) {
        return Err(bad(
            "Update this connection pool through its pool settings.",
        ));
    }
    // An AI account's provider, credentials and policy change only
    // through its own reconnect, which checks who may do so
    // (TS updateConnection).
    let ai_account = existing.connection_purpose == "ai";
    if ai_account
        && (parsed.config.is_some()
            || parsed.transport_config.is_some()
            || parsed.credential_refs.is_some()
            || parsed.credential_secret_refs.is_some()
            || parsed
                .credential_policy
                .as_ref()
                .is_some_and(|policy| *policy != existing.credential_policy))
    {
        return Err(bad(AI_RECONNECT_ONLY));
    }
    let merged_credential_refs = parsed
        .credential_refs
        .clone()
        .unwrap_or_else(|| refs_array(&existing.credential_refs));
    let merged_secret_refs = parsed
        .credential_secret_refs
        .clone()
        .unwrap_or_else(|| refs_array(&existing.credential_secret_refs));
    let mut owned_refs = merged_credential_refs.clone();
    owned_refs.extend(merged_secret_refs.clone());
    assert_secret_ownership(&state, existing.company_id, &owned_refs).await?;
    require_own_or_manager(&state, &actor, &existing, &owned_refs).await?;
    // Config cascade incl. the upstream quirk (E36-9):
    // a PATCH sending neither config field rewrites
    // `transport_config := existing.config`.
    let merged_config = parsed
        .config
        .clone()
        .or_else(|| parsed.transport_config.clone())
        .unwrap_or_else(|| object_json(&existing.config));
    let stored_transport_config = parsed
        .transport_config
        .clone()
        .unwrap_or_else(|| merged_config.clone());
    // Either field can end up in both. The address is taken from `config`.
    let is_changed = merged_config != object_json(&existing.config)
        || (parsed.transport_config.is_some()
            && stored_transport_config != object_json(&existing.transport_config));
    if is_changed {
        require_may_lead_elsewhere(&state, &actor, &existing, &owned_refs).await?;
    }
    let patch = ToolConnectionPatch {
        auth_kind: None,
        name: parsed.name.clone(),
        status: parsed.status.clone(),
        enabled: parsed.enabled,
        agent_instructions: parsed
            .agent_instructions
            .clone()
            .map(|value| value.map(|object| object.to_string())),
        config: (!ai_account).then(|| merged_config.to_string()),
        transport_config: (!ai_account).then(|| stored_transport_config.to_string()),
        credential_refs: parsed
            .credential_refs
            .clone()
            .map(|refs| Value::Array(refs).to_string()),
        credential_secret_refs: parsed
            .credential_secret_refs
            .clone()
            .map(|refs| Value::Array(refs).to_string()),
        credential_policy: parsed.credential_policy.clone().filter(|_| !ai_account),
    };
    let row = state
        .store
        .update_tool_connection(existing.company_id, existing.id, &patch)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND))?;
    log_connection_activity(
        &state,
        &actor,
        existing.company_id,
        "tool_connection.updated",
        &row,
    )
    .await;
    // W3-26: TS update ensures a runtime slot for local_stdio.
    crate::routes_tool_runtime_slots::ensure_slot_for_connection(&state, &row).await?;
    ok(connection_json(&row))
}

/// DELETE archive (E36-6/E36-10): parse + load (404) →
/// board gate → aiRouter pluginKey guard → soft
/// archive → 200 bare archived projection (never 204).
/// `?deleteStoredContent=true` is accepted and IGNORED
/// (no stored-content substrate, no `contentDeletion`
/// key — E36-10 loud divergence).
pub(crate) async fn delete_tool_connection(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
) -> JsonResult {
    let existing = load_connection(&state, &connection_id).await?;
    require_company_board_masked(&actor, existing.company_id)?;
    if has_ai_router_plugin_key(&existing) {
        return Err(bad(
            "Remove this connection pool through its revision-checked pool settings.",
        ));
    }
    require_own_or_manager(&state, &actor, &existing, &[]).await?;
    let (company_id, id) = (existing.company_id, existing.id);
    // It is filed also when whoever asked does not wait.
    let (filing, by) = (state.clone(), actor.clone());
    let removal = async move {
        let row = filing.store.archive_tool_connection(company_id, id).await?;
        if let Some(row) = &row {
            let action = "tool_connection.archived";
            log_connection_activity(&filing, &by, company_id, action, row).await;
        }
        Ok(row)
    };
    let of = vec![existing];
    let removed =
        crate::routes_github_oauth::remove_with_sign_ins(&state, company_id, of, |_| true, removal);
    let (row, _) = removed.await?;
    let row = row.ok_or_else(|| ApiError::not_found(NOT_FOUND))?;
    ok(connection_json(&row))
}
