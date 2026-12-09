//! Phase 10 S4 company portability bounded slice (contract S4):
//! export fidelity counts, company+agents export bundle (with the
//! pinned credential scrub), export preview, and agent-safe import
//! PREVIEW (dry, error-collecting). Import APPLY is deferred loud:
//! no apply route exists here (contract S4.2 re-entry terms).
//!
//! Gate for every route: board (after `require_company`) or a
//! same-company CEO agent (upstream `assertSameCompanyCeoAgentOrBoard`,
//! `companies.ts:365-379`). Cross-company answers 404 via
//! `require_company`; a same-company non-CEO agent answers 403.
//!
//! Wiring: INT registers this module + `app()` merge +
//! `ROUTE_CATALOG` rows (contract 2.2/2.4). The fidelity counts come
//! from the pinned L-DB op `portability_fidelity_counts`; export
//! reads use existing `get_company` / `list_agents` /
//! `get_agent_permissions` ops only. No migration (contract S4).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use base64::Engine;
use paperclip_domain::{Agent, AgentRole, Company};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/export/fidelity",
            get(get_export_fidelity),
        )
        .route("/api/companies/{cid}/export", post(post_export))
        .route("/api/companies/{cid}/exports", post(post_export))
        .route(
            "/api/companies/{cid}/exports/preview",
            post(post_export_preview),
        )
        .route(
            "/api/companies/{cid}/imports/preview",
            post(post_import_preview),
        )
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

/// Same-shape UUID parse (routes_core `path_uuid` precedent): a
/// malformed company segment answers 404, never a shape oracle.
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Slug for manifest agent paths: lowercase, collapse every run of
/// non-alphanumerics to one dash (upstream `normalizeAgentUrlKey`
/// shape; Rust agents carry no slug column).
fn slugify(input: &str) -> String {
    let mut slug = String::with_capacity(input.len());
    let mut last_was_dash = true;
    for ch in input.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

fn agent_slug(agent: &Agent) -> String {
    let slug = slugify(&agent.name);
    if slug.is_empty() {
        agent.id.to_string()
    } else {
        slug
    }
}

fn enum_string<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Board-or-same-company-CEO gate (contract S4.1). Order mirrors
/// upstream: company access first (cross-company 404), then the
/// CEO-agent check (same-company non-CEO 403).
async fn require_board_or_company_ceo(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    capability: &str,
) -> Result<Company, ApiError> {
    actor.require_company(company_id)?;
    match actor {
        Actor::Board { .. } => {}
        Actor::Agent { agent_id, .. } => {
            let agent = state
                .store
                .get_agent(*agent_id)
                .await
                .map_err(ApiError::from)?;
            if !matches!(agent.role, AgentRole::Ceo) {
                return Err(ApiError::forbidden(format!(
                    "Only CEO agents can manage {capability}"
                )));
            }
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    }
    let company = state
        .store
        .get_company(company_id)
        .await
        .map_err(ApiError::from)?;
    Ok(company)
}

// -- credential scrubbing (contract S4.2) ------------------------------------
//
// Stricter than upstream on purpose: upstream export scrubs env only
// and lets schema-secret adapterConfig fields travel plaintext. The
// pinned Rust posture is a recursive default-deny walker over
// adapterConfig/runtimeConfig/permissions/metadata: any
// credential-keyed material becomes null with a warning naming the
// key path (never the value). The write-side allowlist in
// routes_core (apikey/token/...) is NOT honored here.

/// Credential-key compact parts: Rust list (`routes_core`
/// write-side predicate parts, separators stripped) UNION
/// upstream `isSensitiveEnvKey` (`company-portability.ts:568-598`)
/// additions. Matched against the separator-free joined key
/// segments (see `is_credential_key`), so camelCase spellings of
/// stored credentials (`devicePrivateKeyPem`, `masterKey`,
/// `connectionString`) cannot slip the scrub. Local copy because
/// the routes_core walker is private; keep both lists in sync
/// there.
const CREDENTIAL_KEY_COMPACT_PARTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "authorization",
    "credential",
    "privatekey",
    "accesskey",
    "clientsecret",
    "cookie",
    "masterkey",
    "encryptionkey",
    "session",
    "pwd",
    "passphrase",
    "connectionstring",
    "jwt",
];

/// Whole key segments that mark credential material. Catches
/// `x-openclaw-auth` (write-side allowlisted header name stored
/// on agent rows) which compact matching alone would miss.
const CREDENTIAL_KEY_SEGMENTS: &[&str] = &["auth", "bearer", "jwt"];

/// Split a key into lowercase segments on `_`/`-`/non-alphanumeric
/// boundaries and camelCase humps: `devicePrivateKeyPem` →
/// `[device, private, key, pem]`, `x-openclaw-auth` →
/// `[x, openclaw, auth]`, `API_TOKEN` → `[api, token]`.
fn key_segments(key: &str) -> Vec<String> {
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev_is_lower_or_digit = false;
    for ch in key.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
            prev_is_lower_or_digit = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_is_lower_or_digit && !current.is_empty() {
            segments.push(std::mem::take(&mut current));
        }
        prev_is_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        current.extend(ch.to_lowercase());
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn is_sensitive_env_key(key: &str) -> bool {
    let normalized = key.trim().to_lowercase();
    normalized == "key"
        || normalized.ends_with("_key")
        || normalized.ends_with("-key")
        || normalized == "token"
        || normalized.ends_with("_token")
        || normalized.ends_with("-token")
        || normalized.contains("apikey")
        || normalized.contains("api_key")
        || normalized.contains("api-key")
        || normalized.contains("access_token")
        || normalized.contains("access-token")
        || normalized.contains("auth")
        || normalized.contains("auth_token")
        || normalized.contains("auth-token")
        || normalized.contains("authorization")
        || normalized.contains("bearer")
        || normalized.contains("secret")
        || normalized.contains("passwd")
        || normalized.contains("password")
        || normalized.contains("credential")
        || normalized.contains("jwt")
        || normalized.contains("privatekey")
        || normalized.contains("private_key")
        || normalized.contains("private-key")
        || normalized.contains("cookie")
        || normalized.contains("connectionstring")
}

/// Value carries material worth hiding (routes_core walker
/// exemptions: null, numbers, and blank strings carry none).
fn carries_material(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Number(_))
        && !matches!(value, Value::String(text) if text.trim().is_empty())
}

fn is_credential_key(key: &str) -> bool {
    let segments = key_segments(key);
    if segments.is_empty() {
        return false;
    }
    // A bare `key` (upstream `isSensitiveEnvKey` parity) or a
    // trailing `...Key` segment (`signingKey`, `api-key`) marks
    // credential material; single-segment lookalikes (`monkey`,
    // `keynote`) stay safe because the segment must equal `key`.
    if segments.last().map(String::as_str) == Some("key") {
        return true;
    }
    if segments
        .iter()
        .any(|segment| CREDENTIAL_KEY_SEGMENTS.contains(&segment.as_str()))
    {
        return true;
    }
    let compact: String = segments.concat();
    CREDENTIAL_KEY_COMPACT_PARTS
        .iter()
        .any(|part| compact.contains(part))
}

/// What the NEXT argv entry is, from the current bare-flag entry:
/// a credential `--flag` without `=` takes the next entry as its
/// value, and `-H`/`--header` takes a `Name: value` header line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgvPending {
    None,
    CredentialValue,
    HeaderValue,
}

fn bare_flag_pending(text: &str) -> ArgvPending {
    let trimmed = text.trim();
    if trimmed == "-H" || trimmed == "--header" {
        return ArgvPending::HeaderValue;
    }
    if let Some(flag) = trimmed.strip_prefix("--")
        && !flag.contains('=')
        && is_credential_key(flag)
    {
        return ArgvPending::CredentialValue;
    }
    ArgvPending::None
}

/// True when an argv entry after `-H`/`--header` is a credential
/// header line (`Authorization: Bearer …`, `Cookie: …`).
fn is_credential_header_value(text: &str) -> bool {
    match text.split_once(':') {
        Some((name, _)) => is_credential_key(name.trim()),
        None => false,
    }
}

/// Recursive default-deny scrub; `path` names keys only.
fn scrub_value(value: &Value, path: &str, scope: &str, warnings: &mut Vec<String>) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, val) in map {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if carries_material(val) && is_credential_key(key) {
                    warnings.push(format!(
                        "{scope} field \"{child_path}\" was redacted from the export because it looks like credential material."
                    ));
                    out.insert(key.clone(), Value::Null);
                } else {
                    out.insert(key.clone(), scrub_value(val, &child_path, scope, warnings));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            let mut pending = ArgvPending::None;
            for (index, item) in items.iter().enumerate() {
                let child_path = format!("{path}[{index}]");
                // Separate-arg forms: `--token value` and
                // `-H "Authorization: …"` put the credential in the
                // NEXT entry, which carries no key of its own.
                let redact_pending = match pending {
                    ArgvPending::CredentialValue => carries_material(item),
                    ArgvPending::HeaderValue => {
                        matches!(item, Value::String(text) if is_credential_header_value(text))
                    }
                    ArgvPending::None => false,
                };
                pending = ArgvPending::None;
                if redact_pending {
                    warnings.push(format!(
                        "{scope} field \"{child_path}\" was redacted from the export because it looks like credential material."
                    ));
                    out.push(Value::Null);
                    continue;
                }
                // Bare `--flag=value` argv strings carry no key to
                // key the walker on, but a credential flag's value
                // is still material: redact the whole entry.
                if let Value::String(text) = item
                    && let Some(flag) = text
                        .trim_start()
                        .strip_prefix("--")
                        .and_then(|rest| rest.split_once('='))
                        .map(|(flag, _)| flag)
                    && is_credential_key(flag)
                {
                    warnings.push(format!(
                        "{scope} field \"{child_path}\" was redacted from the export because it looks like credential material."
                    ));
                    out.push(Value::Null);
                    continue;
                }
                if let Value::String(text) = item {
                    pending = bare_flag_pending(text);
                }
                out.push(scrub_value(item, &child_path, scope, warnings));
            }
            Value::Array(out)
        }
        other => other.clone(),
    }
}

/// First credential-shaped key path carrying material (preview
/// reject walker; errors name keys, never values).
fn find_credential_key(value: &Value, path: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if carries_material(val) && is_credential_key(key) {
                    return Some(child_path);
                }
                if let Some(found) = find_credential_key(val, &child_path) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            let mut pending = ArgvPending::None;
            for (index, item) in items.iter().enumerate() {
                let child_path = format!("{path}[{index}]");
                // Mirror of the scrub walker's separate-arg forms.
                let redact_pending = match pending {
                    ArgvPending::CredentialValue => carries_material(item),
                    ArgvPending::HeaderValue => {
                        matches!(item, Value::String(text) if is_credential_header_value(text))
                    }
                    ArgvPending::None => false,
                };
                pending = ArgvPending::None;
                if redact_pending {
                    return Some(child_path);
                }
                if let Value::String(text) = item
                    && let Some(flag) = text
                        .trim_start()
                        .strip_prefix("--")
                        .and_then(|rest| rest.split_once('='))
                        .map(|(flag, _)| flag)
                    && is_credential_key(flag)
                {
                    return Some(child_path);
                }
                if let Value::String(text) = item {
                    pending = bare_flag_pending(text);
                }
                if let Some(found) = find_credential_key(item, &child_path) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// First `secret_ref` / `user_secret_ref` binding type found
/// anywhere in the value (preview reject walker).
fn find_secret_binding_type(value: &Value) -> Option<&'static str> {
    match value {
        Value::Object(map) => {
            if let Some(kind) = map.get("type").and_then(Value::as_str) {
                if kind == "secret_ref" {
                    return Some("secret_ref");
                }
                if kind == "user_secret_ref" {
                    return Some("user_secret_ref");
                }
            }
            map.values().find_map(find_secret_binding_type)
        }
        Value::Array(items) => items.iter().find_map(find_secret_binding_type),
        _ => None,
    }
}

fn is_absolute_command(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("~/")
        || (value.len() >= 3
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value.as_bytes()[1] == b':'
            && (value.as_bytes()[2] == b'\\' || value.as_bytes()[2] == b'/'))
}

/// Extract portable env inputs from one agent's `adapterConfig.env`
/// (upstream `extractPortableScopedEnvInputs` shape). Sensitive
/// values never travel: the input records kind=secret with an empty
/// default. The env object itself is dropped whole by the caller.
fn extract_env_inputs(
    env_value: Option<&Value>,
    slug: &str,
    warnings: &mut Vec<String>,
) -> Vec<Value> {
    let Some(Value::Object(env)) = env_value else {
        return Vec::new();
    };
    let scope = format!("Agent {slug}");
    let mut inputs = Vec::new();
    for (key, binding) in env {
        if key.to_uppercase() == "PATH" {
            warnings.push(format!(
                "{scope} PATH override was omitted from export because it is system-dependent."
            ));
            continue;
        }
        let sensitive = is_sensitive_env_key(key);
        let (kind, default_value, portability) = match binding {
            Value::Object(binding)
                if binding.get("type").and_then(Value::as_str) == Some("secret_ref") =>
            {
                ("secret", String::new(), "portable")
            }
            Value::Object(binding)
                if binding.get("type").and_then(Value::as_str) == Some("plain") =>
            {
                let plain = binding
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let portability = if !plain.is_empty() && is_absolute_command(&plain) {
                    "system_dependent"
                } else {
                    "portable"
                };
                (
                    if sensitive { "secret" } else { "plain" },
                    if sensitive { String::new() } else { plain },
                    portability,
                )
            }
            Value::Object(binding) => {
                let kind = binding
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                warnings.push(format!(
                    "{scope} env {key} binding of type \"{kind}\" was omitted from export."
                ));
                continue;
            }
            Value::String(text) => {
                let portability = if is_absolute_command(text) {
                    "system_dependent"
                } else {
                    "portable"
                };
                (
                    if sensitive { "secret" } else { "plain" },
                    if sensitive {
                        String::new()
                    } else {
                        text.clone()
                    },
                    portability,
                )
            }
            _ => continue,
        };
        if portability == "system_dependent" {
            warnings.push(format!(
                "{scope} env {key} default was exported as system-dependent."
            ));
        }
        inputs.push(json!({
            "key": key,
            "description": format!("Provide {key} for {scope}"),
            "agentSlug": slug,
            "projectSlug": null,
            "kind": kind,
            "requirement": "optional",
            "defaultValue": default_value,
            "portability": portability,
        }));
    }
    inputs
}

/// Top-level adapterConfig drops (upstream `normalizePortableConfig`
/// `:2273-2296` + contract S4.2): cwd, instructions*, prompt
/// templates, bootstrap, paperclipSkillSync, env. Returns the
/// kept object; the caller then runs the recursive scrub.
fn drop_top_level_adapter_keys(config: &Value, slug: &str, warnings: &mut Vec<String>) -> Value {
    let Some(map) = config.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for (key, val) in map {
        let lower = key.to_lowercase();
        let dropped = key == "cwd"
            || key == "promptTemplate"
            || key == "bootstrap"
            || key == "bootstrapPromptTemplate"
            || key == "paperclipSkillSync"
            || key == "env"
            || lower.starts_with("instructions");
        if dropped {
            continue;
        }
        if key == "command"
            && let Some(command) = val.as_str()
            && is_absolute_command(command)
        {
            warnings.push(format!(
                "Agent {slug} command was omitted from export because it is system-dependent."
            ));
            continue;
        }
        out.insert(key.clone(), val.clone());
    }
    Value::Object(out)
}

// -- fidelity ---------------------------------------------------------------

/// Verbatim warnings from `portability-fidelity.ts:34-52` (only the
/// three unsupported-data rows exist in either implementation).
fn fidelity_warnings(counts: &Value) -> Vec<Value> {
    const ROWS: [(&str, &str, &str, &str); 3] = [
        (
            "approvals_not_exported",
            "approvals",
            "approval",
            "approvals",
        ),
        (
            "cost_history_not_exported",
            "costEvents",
            "cost event",
            "cost events",
        ),
        (
            "activity_history_not_exported",
            "activityLogEntries",
            "activity log entry",
            "activity log entries",
        ),
    ];
    let mut warnings = Vec::new();
    for (code, key, singular, plural) in ROWS {
        let count = counts.get(key).and_then(Value::as_i64).unwrap_or(0);
        if count <= 0 {
            continue;
        }
        warnings.push(json!({
            "code": code,
            "severity": "warning",
            "message": format!(
                "{count} {} not included in the export bundle.",
                if count == 1 {
                    format!("{singular} is")
                } else {
                    format!("{plural} are")
                }
            ),
        }));
    }
    warnings
}

async fn get_export_fidelity(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let company_id = path_uuid(&cid)?;
    let _company =
        require_board_or_company_ceo(&state, &actor, company_id, "company export fidelity").await?;
    let raw_counts = state
        .store
        .portability_fidelity_counts(company_id)
        .await
        .map_err(ApiError::from)?;
    // The report always carries all ten upstream count keys; the
    // absent-substrate keys (labels/workProducts/attachments/
    // monitors) are pinned zero (contract S4.1) even when the
    // store op only returns the countable subset.
    let mut counts = serde_json::json!({
        "labelDefinitions": 0,
        "issueLabelReferences": 0,
        "issueBlockerRelations": 0,
        "issueDocuments": 0,
        "issueWorkProducts": 0,
        "issueAttachments": 0,
        "approvals": 0,
        "costEvents": 0,
        "activityLogEntries": 0,
        "issueMonitors": 0,
    });
    if let (Some(target), Some(source)) = (counts.as_object_mut(), raw_counts.as_object()) {
        for (key, value) in source {
            if target.contains_key(key) {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    let warnings = fidelity_warnings(&counts);
    ok(json!({
        "schema": "paperclip-export-fidelity-v1",
        "companyId": company_id.to_string(),
        "counts": counts,
        "warnings": warnings,
        "generatedAt": now_rfc3339(),
    }))
}

// -- export -------------------------------------------------------------------

struct ExportRequest {
    include_company: bool,
    include_agents: bool,
    agent_selection: Option<Vec<String>>,
    sidebar_order: Value,
}

/// Parse the bounded export body (upstream
/// `companyPortabilityExportSchema` subset). Deferred selections
/// (`projects`/`issues`/`skills` true, non-empty selection arrays
/// for them, `selectedFiles`, `expandReferencedSkills`) answer a
/// loud 422 — never a silent-empty bundle (contract S4.1).
fn parse_export_request(body: &Value) -> Result<ExportRequest, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(ApiError::validation("export body must be an object"));
    };
    const KNOWN: &[&str] = &[
        "include",
        "agents",
        "skills",
        "projects",
        "issues",
        "projectIssues",
        "selectedFiles",
        "expandReferencedSkills",
        "sidebarOrder",
    ];
    for key in object.keys() {
        if !KNOWN.contains(&key.as_str()) {
            return Err(ApiError::validation(format!(
                "unknown export field \"{key}\""
            )));
        }
    }
    for key in ["projects", "issues", "skills"] {
        if object
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        {
            return Err(ApiError::validation(format!(
                "include.{key} export is deferred in the bounded portability slice"
            )));
        }
    }
    if object
        .get("projectIssues")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        return Err(ApiError::validation(
            "include.issues export is deferred in the bounded portability slice",
        ));
    }
    if object
        .get("selectedFiles")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        return Err(ApiError::validation(
            "selectedFiles export is deferred in the bounded portability slice",
        ));
    }
    if object
        .get("expandReferencedSkills")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Err(ApiError::validation(
            "expandReferencedSkills export is deferred in the bounded portability slice",
        ));
    }
    let mut include_company = true;
    let mut include_agents = true;
    if let Some(include) = object.get("include") {
        let Some(include) = include.as_object() else {
            return Err(ApiError::validation("include must be an object"));
        };
        for (key, value) in include {
            let flag = value
                .as_bool()
                .ok_or_else(|| ApiError::validation(format!("include.{key} must be a boolean")))?;
            match key.as_str() {
                "company" => include_company = flag,
                "agents" => include_agents = flag,
                "projects" | "issues" | "skills" => {
                    if flag {
                        return Err(ApiError::validation(format!(
                            "include.{key} export is deferred in the bounded portability slice"
                        )));
                    }
                }
                other => {
                    return Err(ApiError::validation(format!(
                        "unknown include field \"{other}\""
                    )));
                }
            }
        }
    }
    let agent_selection = match object.get("agents") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut slugs = Vec::new();
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(ApiError::validation("agents selection must contain slugs"));
                };
                slugs.push(text.to_owned());
            }
            Some(slugs)
        }
        Some(_) => {
            return Err(ApiError::validation(
                "agents selection must be an array of slugs",
            ));
        }
    };
    let sidebar_order = match object.get("sidebarOrder") {
        None | Some(Value::Null) => Value::Null,
        Some(value) => value.clone(),
    };
    Ok(ExportRequest {
        include_company,
        include_agents,
        agent_selection,
        sidebar_order,
    })
}

/// Build the bounded export bundle (contract S4.1): company+agents
/// manifest subset (schemaVersion 7), `{.paperclip.yaml, README.md}`
/// files, scrubbed configs, extracted env inputs. No instruction
/// bodies, org-chart PNG, labels, blobs, projects, issues, or
/// skills travel — Rust has no such substrate to read them from.
async fn build_export(
    state: &AppState,
    company: &Company,
    request: &ExportRequest,
) -> Result<Value, ApiError> {
    let mut warnings: Vec<String> = Vec::new();
    let all_agents = state
        .store
        .list_agents(company.id)
        .await
        .map_err(ApiError::from)?;
    let id_to_slug: HashMap<Uuid, String> = all_agents
        .iter()
        .map(|agent| (agent.id, agent_slug(agent)))
        .collect();
    let selected: Vec<&Agent> = if !request.include_agents {
        Vec::new()
    } else {
        match &request.agent_selection {
            None => all_agents.iter().collect(),
            Some(slugs) => all_agents
                .iter()
                .filter(|agent| {
                    slugs
                        .iter()
                        .any(|want| want == &agent_slug(agent) || want == &agent.id.to_string())
                })
                .collect(),
        }
    };
    let mut env_inputs: Vec<Value> = Vec::new();
    let mut manifest_agents: Vec<Value> = Vec::new();
    for agent in &selected {
        let slug = agent_slug(agent);
        let scope = format!("Agent {slug}");
        env_inputs.extend(extract_env_inputs(
            agent.adapter_config.get("env"),
            &slug,
            &mut warnings,
        ));
        let dropped = drop_top_level_adapter_keys(&agent.adapter_config, &slug, &mut warnings);
        let adapter_config = scrub_value(
            &dropped,
            "",
            &format!("{scope} adapterConfig"),
            &mut warnings,
        );
        let runtime_config = scrub_value(
            &agent.runtime_config,
            "",
            &format!("{scope} runtimeConfig"),
            &mut warnings,
        );
        let permissions_raw = state
            .store
            .get_agent_permissions(agent.id)
            .await
            .map_err(ApiError::from)?;
        let permissions = scrub_value(
            &permissions_raw,
            "",
            &format!("{scope} permissions"),
            &mut warnings,
        );
        let reports_to_slug = agent
            .reports_to
            .and_then(|manager| id_to_slug.get(&manager))
            .cloned();
        manifest_agents.push(json!({
            "slug": slug,
            "name": agent.name,
            "path": format!("agents/{slug}/AGENTS.md"),
            "skills": [],
            "role": enum_string(&agent.role),
            "title": agent.title,
            "icon": null,
            "capabilities": agent.capabilities,
            "reportsToSlug": reports_to_slug,
            "reportsToExistingAgentId": null,
            "reportsToExistingAgentSlug": null,
            "adapterType": enum_string(&agent.adapter_type),
            "adapterConfig": adapter_config,
            "runtimeConfig": runtime_config,
            "permissions": permissions,
            "permissionGrants": [],
            "budgetMonthlyCents": agent.budget_monthly_cents,
            "metadata": null,
        }));
    }
    let company_entry = if request.include_company {
        json!({
            "path": "COMPANY.md",
            "name": company.name,
            "description": company.description,
            "logoPath": null,
            "requireBoardApprovalForNewAgents": company.require_board_approval_for_new_agents,
            "feedbackDataSharingEnabled": false,
            "feedbackDataSharingConsentAt": null,
            "feedbackDataSharingConsentByUserId": null,
            "feedbackDataSharingTermsVersion": null,
        })
    } else {
        Value::Null
    };
    let root_path = {
        let slug = slugify(&company.name);
        if slug.is_empty() {
            "company".to_owned()
        } else {
            slug
        }
    };
    let manifest = json!({
        "schemaVersion": 7,
        "generatedAt": now_rfc3339(),
        "source": {
            "companyId": company.id.to_string(),
            "companyName": company.name,
        },
        "includes": {
            "company": request.include_company,
            "agents": request.include_agents,
            "projects": false,
            "issues": false,
            "skills": false,
        },
        "company": company_entry,
        "sidebar": request.sidebar_order,
        "agents": manifest_agents,
        "skills": [],
        "projects": [],
        "issues": [],
        "envInputs": env_inputs,
    });
    let mut files = Map::new();
    files.insert(
        ".paperclip.yaml".to_owned(),
        Value::String(format!(
            "schemaVersion: 7\nsourceCompanyId: {}\n",
            company.id
        )),
    );
    files.insert(
        "README.md".to_owned(),
        Value::String(format!(
            "# {}\n\nExported by Paperclip (bounded company+agents export).\n",
            company.name.replace('\n', " ")
        )),
    );
    Ok(json!({
        "rootPath": root_path,
        "manifest": manifest,
        "files": Value::Object(files),
        "warnings": warnings,
        "paperclipExtensionPath": ".paperclip.yaml",
    }))
}

async fn post_export(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let company_id = path_uuid(&cid)?;
    let company =
        require_board_or_company_ceo(&state, &actor, company_id, "company exports").await?;
    let request = parse_export_request(&body)?;
    let result = build_export(&state, &company, &request).await?;
    ok(result)
}

fn classify_portable_file(path: &str) -> &'static str {
    if path == ".paperclip.yaml" {
        "extension"
    } else if path == "README.md" {
        "readme"
    } else if path.starts_with("agents/") {
        "agent"
    } else if path.starts_with("skills/") {
        "skill"
    } else if path.starts_with("projects/") {
        "project"
    } else {
        "other"
    }
}

async fn post_export_preview(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let company_id = path_uuid(&cid)?;
    let company =
        require_board_or_company_ceo(&state, &actor, company_id, "company exports").await?;
    let request = parse_export_request(&body)?;
    let mut result = build_export(&state, &company, &request).await?;
    let mut inventory: Vec<Value> = Vec::new();
    let mut counts = json!({
        "files": 0,
        "agents": 0,
        "skills": 0,
        "projects": 0,
        "issues": 0,
    });
    if let Some(files) = result.get("files").and_then(Value::as_object) {
        let mut paths: Vec<&String> = files.keys().collect();
        paths.sort();
        for path in paths {
            inventory.push(json!({ "path": path, "kind": classify_portable_file(path) }));
        }
        counts["files"] = json!(files.len());
    }
    if let Some(agents) = result
        .get("manifest")
        .and_then(|m| m.get("agents"))
        .and_then(Value::as_array)
    {
        counts["agents"] = json!(agents.len());
    }
    if let Some(object) = result.as_object_mut() {
        object.insert("fileInventory".to_owned(), Value::Array(inventory));
        object.insert("counts".to_owned(), counts);
    }
    ok(result)
}

// -- import preview (agent-safe, dry) ----------------------------------------

/// Decode one inline file entry (`string` or `{encoding:"base64"}`).
fn decode_file_entry(entry: &Value) -> Option<String> {
    match entry {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => {
            if map.get("encoding").and_then(Value::as_str) != Some("base64") {
                return None;
            }
            let data = map.get("data").and_then(Value::as_str)?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .ok()?;
            String::from_utf8(bytes).ok()
        }
        _ => None,
    }
}

/// Bounded manifest source for preview: `body.manifest`, else a
/// `manifest.json` inline file (string or base64). Upstream builds
/// the manifest from package files with a full parser — that port
/// is deferred with apply (contract S4.2 re-entry); the bounded
/// preview reads the manifest JSON directly and says so in errors
/// when neither form is present.
fn preview_manifest(body: &Value, files: &Map<String, Value>) -> Option<Value> {
    if let Some(manifest) = body.get("manifest") {
        return Some(manifest.clone());
    }
    let entry = files.get("manifest.json")?;
    let text = decode_file_entry(entry)?;
    serde_json::from_str(&text).ok()
}

async fn post_import_preview(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let company_id = path_uuid(&cid)?;
    let company =
        require_board_or_company_ceo(&state, &actor, company_id, "company imports").await?;
    let Some(object) = body.as_object() else {
        return Err(ApiError::validation(
            "import preview body must be an object",
        ));
    };
    // Route-level pins (upstream safe-import route, companies.ts
    // :1145-1160): target must be this company, replace forbidden.
    let target = object.get("target");
    let target_company = target
        .and_then(|t| t.get("companyId"))
        .and_then(Value::as_str);
    let target_mode = target.and_then(|t| t.get("mode")).and_then(Value::as_str);
    if target_mode != Some("existing_company")
        || target_company != Some(company_id.to_string().as_str())
    {
        return Err(ApiError::forbidden(
            "Safe import route can only target the route company",
        ));
    }
    let collision_strategy = match object.get("collisionStrategy") {
        None | Some(Value::Null) => "rename".to_owned(),
        Some(Value::String(text)) if text == "replace" => {
            return Err(ApiError::forbidden(
                "Safe import route does not allow replace collision strategy",
            ));
        }
        Some(Value::String(text)) if text == "rename" || text == "skip" => text.clone(),
        Some(_) => {
            return Err(ApiError::validation(
                "collisionStrategy must be rename, skip, or replace",
            ));
        }
    };

    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // Include resolution: bounded preview plans agents only.
    let mut include = json!({
        "company": true,
        "agents": true,
        "projects": false,
        "issues": false,
        "skills": false,
    });
    if let Some(requested) = object.get("include").and_then(Value::as_object) {
        for (key, value) in requested {
            match key.as_str() {
                "company" | "agents" => {
                    if let Some(flag) = value.as_bool() {
                        include[key.as_str()] = json!(flag);
                    }
                }
                "projects" | "issues" | "skills" => {
                    if value.as_bool() == Some(true) {
                        errors.push(format!(
                            "include.{key} import planning is deferred in the bounded portability slice"
                        ));
                    }
                }
                other => errors.push(format!("unknown include field \"{other}\"")),
            }
        }
    }

    // Source: inline files only (contract S4.1). GitHub fetch is a
    // deferred SSRF surface — loud in errors[], never fetched.
    let source = object.get("source").cloned().unwrap_or(Value::Null);
    let mut files = Map::new();
    match source.get("type").and_then(Value::as_str) {
        Some("inline") => {
            match source.get("files").and_then(Value::as_object) {
                Some(map) => files = map.clone(),
                None => errors.push("Import source files must be an inline file map.".to_owned()),
            }
            if let Some(expected) = source.get("expectedFileCount").and_then(Value::as_i64) {
                let received = files.len() as i64;
                if expected > received {
                    errors.push(format!(
                        "Import payload is incomplete: the request declared {expected} file(s) but only {received} arrived. The upload was likely truncated; retry the import."
                    ));
                }
            }
        }
        Some("github") => {
            errors.push(
                "Import source type \"github\" is deferred in the bounded portability slice; provide inline files."
                    .to_owned(),
            );
        }
        Some(other) => errors.push(format!(
            "Import source type \"{other}\" is not supported; provide inline files."
        )),
        None => errors.push("Import source is required (inline files).".to_owned()),
    }
    for (path, entry) in &files {
        match entry {
            Value::String(_) => {}
            Value::Object(map) => {
                let encoding = map.get("encoding").and_then(Value::as_str);
                if encoding != Some("base64") {
                    errors.push(format!(
                        "File \"{path}\" uses an unsupported encoding; only inline string and base64 entries are accepted."
                    ));
                }
            }
            _ => errors.push(format!(
                "File \"{path}\" must be a string or a base64 entry."
            )),
        }
    }

    let manifest = preview_manifest(&body, &files);
    if manifest.is_none() {
        errors.push(
            "Bundle manifest not found: provide manifest.json (or a manifest object) in the inline files."
                .to_owned(),
        );
    }
    let manifest_value = manifest.unwrap_or_else(|| json!({}));
    let manifest_agents: Vec<Value> = manifest_value
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Credential + secret-binding rejection (contract S4.1/S4.2):
    // every agent adapterConfig/adapterOverrides, recursive, no
    // allowlist; any secret_ref/user_secret_ref binding anywhere in
    // the manifest is instance-local and travels nowhere.
    let overrides = object
        .get("adapterOverrides")
        .cloned()
        .unwrap_or(Value::Null);
    for agent in &manifest_agents {
        let slug = agent
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        for field in ["adapterConfig", "runtimeConfig", "permissions", "metadata"] {
            if let Some(value) = agent.get(field)
                && let Some(found) = find_credential_key(value, "")
            {
                errors.push(format!(
                    "Agent \"{slug}\" {field} contains credential-shaped field \"{found}\"; remove credential material before import."
                ));
            }
        }
        if let Some(found) = overrides
            .as_object()
            .and_then(|map| map.get(&slug))
            .and_then(|entry| entry.get("adapterConfig"))
            .and_then(|value| find_credential_key(value, ""))
        {
            errors.push(format!(
                "Agent \"{slug}\" adapterOverrides.adapterConfig contains credential-shaped field \"{found}\"; remove credential material before import."
            ));
        }
    }
    if let Some(kind) = find_secret_binding_type(&manifest_value) {
        errors.push(format!(
            "Bundle contains a {kind} binding, which is instance-local and cannot be imported."
        ));
    }
    if let Some(kind) = find_secret_binding_type(&overrides) {
        errors.push(format!(
            "Adapter overrides contain a {kind} binding, which is instance-local and cannot be imported."
        ));
    }
    if let Some(env_inputs) = manifest_value.get("envInputs").and_then(Value::as_array) {
        for input in env_inputs {
            let kind = input
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let key = input.get("key").and_then(Value::as_str).unwrap_or_default();
            if kind == "plain" && is_sensitive_env_key(key) {
                errors.push(format!(
                    "Env input \"{key}\" is marked plain but its key name looks sensitive; mark it secret or rename it."
                ));
            }
        }
    }

    // Selection + collision plans against existing company agents.
    // Apply is deferred: plans describe intent only, nothing writes.
    let selection: Option<Vec<String>> = match object.get("agents") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text == "all" => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        ),
        Some(_) => {
            errors.push("agents selection must be \"all\" or an array of slugs.".to_owned());
            None
        }
    };
    let existing_agents = state
        .store
        .list_agents(company_id)
        .await
        .map_err(ApiError::from)?;
    let existing_by_slug: HashMap<String, Uuid> = existing_agents
        .iter()
        .map(|agent| (agent_slug(agent), agent.id))
        .collect();
    let name_overrides: HashMap<String, String> = object
        .get("nameOverrides")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|text| (k.clone(), text.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let mut agent_plans: Vec<Value> = Vec::new();
    let mut selected_slugs: Vec<String> = Vec::new();
    for agent in &manifest_agents {
        let slug = agent
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if selection
            .as_ref()
            .is_some_and(|wanted| !wanted.contains(&slug))
        {
            continue;
        }
        selected_slugs.push(slug.clone());
        let name = agent
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let planned_name = name_overrides
            .get(&slug)
            .cloned()
            .unwrap_or_else(|| name.clone());
        let (action, existing_id, reason): (&str, Value, Value) = match existing_by_slug.get(&slug)
        {
            Some(existing_id) if collision_strategy == "skip" => (
                "skip",
                json!(existing_id.to_string()),
                json!(
                    "Agent already exists in this company; skip strategy keeps the existing agent."
                ),
            ),
            Some(existing_id) => (
                "create",
                json!(existing_id.to_string()),
                json!("Agent already exists in this company; rename strategy creates a new agent."),
            ),
            None => ("create", Value::Null, Value::Null),
        };
        agent_plans.push(json!({
            "slug": slug,
            "action": action,
            "plannedName": planned_name,
            "existingAgentId": existing_id,
            "reason": reason,
        }));
    }
    warnings.push(
        "Import apply is deferred in the bounded portability slice; this preview writes nothing."
            .to_owned(),
    );

    ok(json!({
        "include": include,
        "targetCompanyId": company.id.to_string(),
        "targetCompanyName": company.name,
        "collisionStrategy": collision_strategy,
        "selectedAgentSlugs": selected_slugs,
        "plan": {
            "companyAction": "none",
            "agentPlans": agent_plans,
            "projectPlans": [],
            "issuePlans": [],
        },
        "manifest": manifest_value,
        "files": Value::Object(files),
        "envInputs": manifest_value.get("envInputs").cloned().unwrap_or_else(|| json!([])),
        "warnings": warnings,
        "errors": errors,
    }))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_domain::{AdapterType, AgentRole};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::hash_agent_key;
    use crate::config::Config;

    async fn setup() -> (axum::Router, paperclip_db::Store) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        (routes().with_state(state), store)
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    fn request(method: Method, uri: &str, bearer: Option<&str>, body: Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json");
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let mut req = builder.body(Body::from(body.to_string())).expect("request");
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn board_request(method: Method, uri: &str, body: Value) -> Request<Body> {
        request(method, uri, None, body)
    }

    async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn seed_agent(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        role: AgentRole,
        raw_key: &str,
        adapter_config: Value,
    ) -> Uuid {
        let agent = store
            .create_agent(
                company_id,
                name,
                role,
                &AdapterType::new("process").expect("adapter type"),
                &adapter_config,
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(
                agent.id,
                company_id,
                "test",
                &hash_agent_key(raw_key),
                "user-1",
            )
            .await
            .expect("agent key");
        agent.id
    }

    #[tokio::test]
    async fn fidelity_counts_and_warning_consistency() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/export/fidelity", company.id),
                json!(null),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["schema"], json!("paperclip-export-fidelity-v1"));
        assert_eq!(body["companyId"], json!(company.id.to_string()));
        for key in [
            "labelDefinitions",
            "issueLabelReferences",
            "issueBlockerRelations",
            "issueDocuments",
            "issueWorkProducts",
            "issueAttachments",
            "approvals",
            "costEvents",
            "activityLogEntries",
            "issueMonitors",
        ] {
            assert!(
                body["counts"][key].is_number(),
                "counts.{key} missing: {body}"
            );
        }
        // Absent-substrate counts are pinned zero (contract S4.1).
        for key in [
            "labelDefinitions",
            "issueLabelReferences",
            "issueWorkProducts",
            "issueAttachments",
            "issueMonitors",
        ] {
            assert_eq!(body["counts"][key], json!(0), "counts.{key}: {body}");
        }
        // Warnings mirror the counts verbatim (warning iff count > 0).
        let warnings = body["warnings"].as_array().expect("warnings");
        for warning in warnings {
            let code = warning["code"].as_str().expect("code");
            let count_key = match code {
                "approvals_not_exported" => "approvals",
                "cost_history_not_exported" => "costEvents",
                "activity_history_not_exported" => "activityLogEntries",
                other => panic!("unexpected warning code {other}"),
            };
            let count = body["counts"][count_key].as_i64().expect("count");
            assert!(count >= 1, "{warning} with zero count");
            assert_eq!(warning["severity"], json!("warning"));
            assert!(
                warning["message"]
                    .as_str()
                    .expect("message")
                    .starts_with(&count.to_string()),
                "{warning}"
            );
        }
    }

    /// Gap-fix regression: camelCase stored credentials match
    /// the scrub/preview predicate; lookalikes do not; separate-
    /// arg argv credentials are found by the preview walker.
    #[test]
    fn credential_predicate_covers_camel_case_and_separate_argv() {
        for key in [
            "devicePrivateKeyPem",
            "x-openclaw-auth",
            "masterKey",
            "encryptionKey",
            "privateKey",
            "accessKey",
            "connectionString",
            "authToken",
            "sessionKey",
            "jwtSecret",
            "signingKey",
            "key",
        ] {
            assert!(is_credential_key(key), "{key} must be credential-shaped");
        }
        for key in ["author", "monkey", "keynote", "model", "hostname"] {
            assert!(!is_credential_key(key), "{key} must stay clean");
        }
        let separate = json!({ "args": ["--token", "abc123"] });
        assert_eq!(
            find_credential_key(&separate, ""),
            Some("args[1]".to_owned())
        );
        let header = json!({ "args": ["-H", "Authorization: Bearer [REDACTED]"] });
        assert_eq!(find_credential_key(&header, ""), Some("args[1]".to_owned()));
        let plain_header = json!({ "args": ["-H", "X-Custom: v"] });
        assert_eq!(find_credential_key(&plain_header, ""), None);
    }

    #[tokio::test]
    async fn export_scrub_matrix_leaks_no_credential_material() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        seed_agent(
            &store,
            company.id,
            "Chief Exec",
            AgentRole::Ceo,
            "ceo-key",
            json!({
                "command": "/usr/bin/agent-binary",
                "cwd": "/work/agent",
                "promptTemplate": "template-body",
                "model": "m1",
                "apiKey": "apikey-secret-value",
                "env": {
                    "API_TOKEN": "env-secret-value",
                    "EDITOR": "vim",
                    "PATH": "/custom/bin"
                },
                "nested": { "Authorization": "Bearer nested-secret-value", "note": "kept" },
                "sessionKey": "session-secret-value",
                "devicePrivateKeyPem": "pem-secret-value",
                "masterKey": "master-secret-value",
                "encryptionKey": "encryption-secret-value",
                "privateKey": "private-secret-value",
                "accessKey": "access-secret-value",
                "connectionString": "conn-secret-value",
                "x-openclaw-auth": "openclaw-secret-value",
                "jwt": "jwt-secret-value",
                "author": "kept-author",
                "monkey": "kept-monkey",
                "tokenCount": 3,
                "extraArgs": ["--token=argv-secret-value", "--verbose", "--token", "separate-secret-value", "-H", "Authorization: Bearer [REDACTED]", "-H", "X-Custom: kept-header", "--password", "separate-pw-value"]
            }),
        )
        .await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{}/export", company.id),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let serialized = serde_json::to_string(&body).expect("serialize");
        for secret in [
            "apikey-secret-value",
            "env-secret-value",
            "nested-secret-value",
            "session-secret-value",
            "argv-secret-value",
            "pem-secret-value",
            "master-secret-value",
            "encryption-secret-value",
            "private-secret-value",
            "access-secret-value",
            "conn-secret-value",
            "openclaw-secret-value",
            "jwt-secret-value",
            "separate-secret-value",
            "header-secret-value",
            "separate-pw-value",
            "template-body",
            "/usr/bin/agent-binary",
            "/work/agent",
        ] {
            assert!(
                !serialized.contains(secret),
                "export leaked {secret:?}: {serialized}"
            );
        }
        assert_eq!(body["manifest"]["schemaVersion"], json!(7));
        assert_eq!(body["manifest"]["includes"]["projects"], json!(false));
        let agents = body["manifest"]["agents"].as_array().expect("agents");
        assert_eq!(agents.len(), 1);
        let agent = &agents[0];
        assert_eq!(agent["slug"], json!("chief-exec"));
        assert_eq!(agent["adapterConfig"]["apiKey"], Value::Null);
        assert_eq!(agent["adapterConfig"]["model"], json!("m1"));
        assert_eq!(
            agent["adapterConfig"]["nested"]["Authorization"],
            Value::Null
        );
        assert_eq!(agent["adapterConfig"]["nested"]["note"], json!("kept"));
        assert_eq!(agent["adapterConfig"]["sessionKey"], Value::Null);
        // Gap-fix regression: camelCase stored credentials and
        // separate-arg argv forms must not leak; lookalikes and
        // the number exemption stay preserved.
        for key in [
            "devicePrivateKeyPem",
            "masterKey",
            "encryptionKey",
            "privateKey",
            "accessKey",
            "connectionString",
            "x-openclaw-auth",
            "jwt",
        ] {
            assert_eq!(
                agent["adapterConfig"][key],
                Value::Null,
                "{key} must be redacted"
            );
        }
        assert_eq!(agent["adapterConfig"]["author"], json!("kept-author"));
        assert_eq!(agent["adapterConfig"]["monkey"], json!("kept-monkey"));
        assert_eq!(agent["adapterConfig"]["tokenCount"], json!(3));
        let extra_args = agent["adapterConfig"]["extraArgs"]
            .as_array()
            .expect("extraArgs");
        assert_eq!(extra_args[0], Value::Null);
        assert_eq!(extra_args[1], json!("--verbose"));
        assert_eq!(extra_args[2], json!("--token"));
        assert_eq!(extra_args[3], Value::Null);
        assert_eq!(extra_args[5], Value::Null);
        assert_eq!(extra_args[7], json!("X-Custom: kept-header"));
        assert_eq!(extra_args[9], Value::Null);
        assert!(agent["adapterConfig"].get("env").is_none());
        assert!(agent["adapterConfig"].get("command").is_none());
        assert!(agent["adapterConfig"].get("cwd").is_none());
        // Env extraction: sensitive -> secret with empty default,
        // plain non-sensitive travels, PATH is dropped with a warning.
        let env_inputs = body["manifest"]["envInputs"].as_array().expect("envInputs");
        let token = env_inputs
            .iter()
            .find(|input| input["key"] == json!("API_TOKEN"))
            .expect("API_TOKEN input");
        assert_eq!(token["kind"], json!("secret"));
        assert_eq!(token["defaultValue"], json!(""));
        let editor = env_inputs
            .iter()
            .find(|input| input["key"] == json!("EDITOR"))
            .expect("EDITOR input");
        assert_eq!(editor["kind"], json!("plain"));
        assert_eq!(editor["defaultValue"], json!("vim"));
        assert!(
            env_inputs.iter().all(|input| input["key"] != json!("PATH")),
            "{env_inputs:?}"
        );
        let warnings = body["warnings"].as_array().expect("warnings");
        assert!(
            warnings
                .iter()
                .any(|w| w.as_str().is_some_and(|text| text.contains("PATH"))),
            "{warnings:?}"
        );
        // Bounded files only.
        let files = body["files"].as_object().expect("files");
        assert_eq!(files.len(), 2);
        assert!(files.contains_key(".paperclip.yaml"));
        assert!(files.contains_key("README.md"));
    }

    #[tokio::test]
    async fn export_include_matrix_deferred_is_loud() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        for body in [
            json!({ "include": { "projects": true } }),
            json!({ "include": { "issues": true } }),
            json!({ "include": { "skills": true } }),
            json!({ "skills": ["some-skill"] }),
            json!({ "unknownField": true }),
        ] {
            let (status, response) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &format!("/api/companies/{}/export", company.id),
                    body.clone(),
                ),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{body} -> {response}"
            );
        }
        // Explicit false stays accepted and echoes the pinned includes.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{}/exports/preview", company.id),
                json!({ "include": { "projects": false, "skills": false } }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["counts"]["files"], json!(2));
        assert_eq!(
            body["fileInventory"][0]["kind"],
            json!("extension"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn export_gate_board_ceo_worker_cross_company() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let other = store.create_company("Other", "OTH").await.expect("other");
        seed_agent(
            &store,
            company.id,
            "Chief",
            AgentRole::Ceo,
            "ceo-key",
            json!({}),
        )
        .await;
        seed_agent(
            &store,
            company.id,
            "Worker",
            AgentRole::Engineer,
            "worker-key",
            json!({}),
        )
        .await;
        seed_agent(
            &store,
            other.id,
            "Chief",
            AgentRole::Ceo,
            "other-ceo-key",
            json!({}),
        )
        .await;
        let uri = format!("/api/companies/{}/export", company.id);

        let (status, body) =
            send(router.clone(), board_request(Method::POST, &uri, json!({}))).await;
        assert_eq!(status, StatusCode::OK, "board: {body}");

        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri, Some("ceo-key"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "ceo agent: {body}");

        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri, Some("worker-key"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "worker agent: {body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("Only CEO agents can manage company exports"),
            "{body}"
        );

        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri, Some("other-ceo-key"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "cross-company: {body}");
    }

    #[tokio::test]
    async fn import_preview_collects_errors_and_writes_nothing() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        seed_agent(
            &store,
            company.id,
            "Existing",
            AgentRole::Engineer,
            "k1",
            json!({}),
        )
        .await;
        let uri = format!("/api/companies/{}/imports/preview", company.id);
        let target = json!({ "mode": "existing_company", "companyId": company.id.to_string() });

        let bad_manifest = json!({
            "schemaVersion": 7,
            "agents": [{
                "slug": "leaky",
                "name": "Leaky",
                "adapterType": "process",
                "adapterConfig": { "apiKey": "preview-secret-value" }
            }],
            "envInputs": [
                { "key": "MY_API_TOKEN", "kind": "plain", "defaultValue": "plain-secret-value" }
            ]
        });
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({
                    "source": {
                        "type": "inline",
                        "files": { "manifest.json": bad_manifest.to_string() },
                        "expectedFileCount": 3
                    },
                    "target": target,
                    "collisionStrategy": "skip"
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let errors = body["errors"].as_array().expect("errors");
        let joined = errors
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("incomplete"), "{joined}");
        assert!(joined.contains("credential-shaped"), "{joined}");
        assert!(joined.contains("MY_API_TOKEN"), "{joined}");
        assert!(!joined.contains("preview-secret-value"), "{joined}");
        // No writes: agent count unchanged.
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            1
        );

        // Foreign secret_ref binding is rejected by name.
        let binding_manifest = json!({
            "agents": [{
                "slug": "bound",
                "name": "Bound",
                "adapterConfig": { "env": { "TOKEN": { "type": "secret_ref", "secretId": Uuid::new_v4().to_string() } } }
            }]
        });
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({
                    "source": { "type": "inline", "files": { "manifest.json": binding_manifest.to_string() } },
                    "target": target
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let joined = body["errors"]
            .as_array()
            .expect("errors")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("secret_ref"), "{joined}");

        // Route pins: replace strategy and foreign targets are 403.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({
                    "source": { "type": "inline", "files": {} },
                    "target": target,
                    "collisionStrategy": "replace"
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "replace: {body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({
                    "source": { "type": "inline", "files": {} },
                    "target": { "mode": "existing_company", "companyId": Uuid::new_v4().to_string() }
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "foreign target: {body}");

        // Clean bundle: no errors, create plan, still no writes.
        let clean_manifest = json!({
            "agents": [{ "slug": "newbie", "name": "Newbie", "adapterConfig": { "model": "m1" } }]
        });
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({
                    "source": { "type": "inline", "files": { "manifest.json": clean_manifest.to_string() } },
                    "target": target
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["errors"], json!([]), "{body}");
        assert_eq!(body["plan"]["companyAction"], json!("none"));
        assert_eq!(body["plan"]["agentPlans"][0]["slug"], json!("newbie"));
        assert_eq!(body["plan"]["agentPlans"][0]["action"], json!("create"));
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            1
        );
    }
}
