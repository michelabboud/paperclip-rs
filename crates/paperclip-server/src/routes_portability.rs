//! Phase 10 S4 company portability bounded slice (contract S4):
//! export fidelity counts, company+agents export bundle (with the
//! pinned credential scrub), export preview, and agent-safe import
//! PREVIEW (dry, error-collecting). Phase 11 S4 adds the bounded
//! agent-safe APPLY (`POST /imports/apply`, board-only, single-tx
//! via the pinned `import_agents_atomic` store op; preview errors
//! abort with zero writes — stronger than upstream sequential
//! writes, recorded divergence). Phase 12 S5 wave 2 plans and
//! applies projects inside the same preview/apply routes via
//! `import_apply_atomic` (import-only; export projects stays
//! deferred loud). Phase 18 Z2 adds the Rust-invented goals
//! import wave on the same preview/apply routes (`goals[]`
//! manifest extension, preview `goalPlans`, single-tx apply via
//! `import_apply_atomic` goal inputs; export goals stays
//! deferred loud 422). Phase 19 A2 adds the import issues wave
//! on the same routes (`issues[]` manifest entries, preview
//! `issuePlans` unconditional create, single-tx apply via
//! `import_apply_atomic` issue inputs; export issues stays
//! deferred loud). P82 adds what tasks have besides their texts,
//! and routines for those that repeat (`services/imported_tasks.rs`).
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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::str::FromStr;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use base64::Engine;
use paperclip_db::imported_tasks::TaskParts;
use paperclip_db::loops::{Above, Before};
use paperclip_db::new_companies::{Brought, NewCompany};
use paperclip_domain::appearance::Appearance;
use paperclip_domain::{Agent, AgentRole, AgentStatus, Company, new_id};
use serde_json::{Map, Value, json};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::{assert_company_permission, grants_for_human_role};
use crate::routes_agent_instructions::reads_instructions;
use crate::routes_company_import::{read_json, require_open, show};
use crate::routes_issues::board_user_id;
use crate::services::agent_accounts::{self, Named};
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::agent_first_files::FirstFiles;
use crate::services::agent_instructions::Owner;
use crate::services::authorization::{issue_creator, skill_rules};
use crate::services::built_in_skills;
use crate::services::company_package::{self, MOST_WARNINGS, clean_path};
use crate::services::imported_files::{ImportedFiles, take_back, wrong_blobs};
use crate::services::imported_skills::{self, Has, ImportedSkills, Library};
use crate::services::imported_tasks::{Reads, Rules, colors, repeats};
use crate::services::skill_access::{skill_visibility, skill_visible};
use crate::services::skill_policy::SkillPolicyPrincipal;
use crate::services::skill_publish::normalize_agent_url_key;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

/// How long a name may be that a slug is made of.
const LONGEST_NAME: usize = 1000;
/// What may be sent to the routes of one company, as in TS. Packages that are
/// larger go to `/api/companies/import`.
const LARGEST_IMPORT: usize = 10 * 1024 * 1024;
/// How much of the files a preview shows.
const MOST_SHOWN: usize = 32 * 1024 * 1024;
/// What a company is called when nobody says it.
const USUAL_NAME: &str = "Imported Company";
/// How often a number is tried after a name that is taken.
const TRIES: usize = 10_000;
/// How much new agents of one import begin with, all together.
const MOST_FIRST_BYTES: usize = 64 * 1024 * 1024;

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
        .merge(imports())
}

fn imports() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/imports/preview",
            post(post_import_preview),
        )
        .route(
            "/api/companies/{cid}/imports/apply",
            post(post_import_apply),
        )
        .layer(DefaultBodyLimit::max(LARGEST_IMPORT))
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

/// Upstream `uniqueProjectName` (company-portability.ts:1904):
/// `Name`, else `Name 2`, `Name 3`, ... until the slug is free.
fn unique_project_name(base_name: &str, taken_slugs: &mut HashSet<String>) -> String {
    if !taken_slugs.contains(&slugify(base_name)) {
        taken_slugs.insert(slugify(base_name));
        return base_name.to_owned();
    }
    let mut idx = 2;
    loop {
        let candidate = format!("{base_name} {idx}");
        if !taken_slugs.contains(&slugify(&candidate)) {
            taken_slugs.insert(slugify(&candidate));
            return candidate;
        }
        idx += 1;
    }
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
pub(crate) fn key_segments(key: &str) -> Vec<String> {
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

pub(crate) fn is_credential_key(key: &str) -> bool {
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
pub(crate) enum ArgvPending {
    None,
    CredentialValue,
    HeaderValue,
}

pub(crate) fn bare_flag_pending(text: &str) -> ArgvPending {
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
pub(crate) fn is_credential_header_value(text: &str) -> bool {
    match text.split_once(':') {
        Some((name, _)) => is_credential_key(name.trim()),
        None => false,
    }
}

/// Where something is in settings. It only becomes a text when somebody is
/// told, as keys may be long and have much below them.
#[derive(Clone, Copy)]
enum Place<'p> {
    Top,
    Key(&'p Place<'p>, &'p str),
    At(&'p Place<'p>, usize),
}

impl std::fmt::Display for Place<'_> {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Top => Ok(()),
            Self::Key(Self::Top, key) => to.write_str(key),
            Self::Key(above, key) => write!(to, "{above}.{key}"),
            Self::At(above, index) => write!(to, "{above}[{index}]"),
        }
    }
}

/// Recursive default-deny scrub; it tells of keys only.
/// `pub(crate)` for the Phase 11 teams-install override scrub.
pub(crate) fn scrub_value(value: &Value, scope: &str, warnings: &mut Vec<String>) -> Value {
    scrub_below(value, Place::Top, scope, warnings)
}

fn scrub_below(value: &Value, path: Place<'_>, scope: &str, warnings: &mut Vec<String>) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, val) in map {
                let child_path = Place::Key(&path, key);
                if carries_material(val) && is_credential_key(key) {
                    warnings.push(format!(
                        "{scope} field \"{child_path}\" was redacted from the export because it looks like credential material."
                    ));
                    out.insert(key.clone(), Value::Null);
                } else {
                    out.insert(key.clone(), scrub_below(val, child_path, scope, warnings));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            let mut pending = ArgvPending::None;
            for (index, item) in items.iter().enumerate() {
                let child_path = Place::At(&path, index);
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
                out.push(scrub_below(item, child_path, scope, warnings));
            }
            Value::Array(out)
        }
        other => other.clone(),
    }
}

/// First credential-shaped key path carrying material (preview
/// reject walker; errors name keys, never values).
fn find_credential_key(value: &Value) -> Option<String> {
    credential_below(value, Place::Top)
}

fn credential_below(value: &Value, path: Place<'_>) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                let child_path = Place::Key(&path, key);
                if carries_material(val) && is_credential_key(key) {
                    return Some(child_path.to_string());
                }
                if let Some(found) = credential_below(val, child_path) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            let mut pending = ArgvPending::None;
            for (index, item) in items.iter().enumerate() {
                let child_path = Place::At(&path, index);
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
                    return Some(child_path.to_string());
                }
                if let Value::String(text) = item
                    && let Some(flag) = text
                        .trim_start()
                        .strip_prefix("--")
                        .and_then(|rest| rest.split_once('='))
                        .map(|(flag, _)| flag)
                    && is_credential_key(flag)
                {
                    return Some(child_path.to_string());
                }
                if let Value::String(text) = item {
                    pending = bare_flag_pending(text);
                }
                if let Some(found) = credential_below(item, child_path) {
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
pub(crate) fn drop_top_level_adapter_keys(
    config: &Value,
    slug: &str,
    warnings: &mut Vec<String>,
) -> Value {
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
        if matches!(key.as_str(), "command" | "acpCommand" | "hermesCommand")
            && let Some(command) = val.as_str()
            && is_absolute_command(command.trim())
        {
            warnings.push(format!(
                "Agent {slug} {key} was omitted from export because it is system-dependent."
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
        "goals",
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
    for key in ["projects", "goals", "issues", "skills"] {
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
                "projects" | "goals" | "issues" | "skills" => {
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
    let mut all_agents = state
        .store
        .list_agents(company.id)
        .await
        .map_err(ApiError::from)?;
    // Every installation brings its own.
    let built_in = state.store.built_in_agent_ids(company.id).await?;
    let left_out = all_agents
        .extract_if(.., |agent| built_in.contains(&agent.id))
        .filter(|agent| agent.status != AgentStatus::Terminated)
        .count();
    if request.include_agents && left_out > 0 {
        let s = if left_out == 1 { "" } else { "s" };
        warnings.push(format!(
            "Skipped {left_out} built-in managed agent{s} from export."
        ));
    }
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
        let adapter_config =
            scrub_value(&dropped, &format!("{scope} adapterConfig"), &mut warnings);
        let runtime_config = scrub_value(
            &agent.runtime_config,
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
            &format!("{scope} permissions"),
            &mut warnings,
        );
        let reports_to_slug = agent
            .reports_to
            .and_then(|manager| id_to_slug.get(&manager))
            .cloned();
        if agent.appearance.custom_avatar_asset_id.is_some() {
            warnings.push(format!(
                "Agent {slug} has an uploaded avatar, which is not exported; its character is."
            ));
        }
        manifest_agents.push(json!({
            "slug": slug,
            "name": agent.name,
            "path": format!("agents/{slug}/AGENTS.md"),
            "skills": [],
            "role": enum_string(&agent.role),
            "title": agent.title,
            "icon": null,
            "appearance": agent.appearance.character(),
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

/// The `manifest.json` among the files (string or base64), when it can be read.
/// It is measured like a request, as it says little and may become much.
fn manifest_in(files: &Map<String, Value>) -> Result<Option<Value>, ApiError> {
    let Some(text) = files.get("manifest.json").and_then(decode_file_entry) else {
        return Ok(None);
    };
    match read_json(text.as_bytes()) {
        Ok(manifest) => Ok(Some(manifest)),
        Err(err @ ApiError::PayloadTooLarge(_)) => Err(err),
        Err(_) => Ok(None),
    }
}

/// What is in the files that somebody sent.
struct Found {
    files: Map<String, Value>,
    /// Only when there is one, or a package.
    manifest: Option<Value>,
    warnings: Vec<String>,
    is_package: bool,
}

/// Find the manifest: the one that was sent beside the files, else the one among
/// them, else what a package says (`services::company_package`). Much may be in
/// it, so it blocks.
fn find_manifest(
    sent: Option<Value>,
    files: Map<String, Value>,
    chosen: Option<&BTreeSet<String>>,
) -> Result<Found, ApiError> {
    let manifest = match sent {
        Some(sent) => Some(sent),
        None => manifest_in(&files)?,
    };
    if manifest.is_some() || !company_package::is_package(&files) {
        return Ok(Found {
            files,
            manifest,
            warnings: Vec::new(),
            is_package: false,
        });
    }
    let files = match chosen {
        Some(chosen) => company_package::only(files, chosen),
        None => files,
    };
    let package = company_package::read(&files, chosen)?;
    Ok(Found {
        files,
        manifest: Some(package.manifest),
        warnings: package.warnings,
        is_package: true,
    })
}

/// Shared preview validation (Phase 10 S4 preview + Phase 11 S4
/// apply re-run). Route pins (target/collision) answer as errors
/// via `ApiError` exactly as the preview route always has; content
/// problems collect into `errors` for the caller to shape.
struct ImportValidation {
    errors: Vec<String>,
    warnings: Vec<String>,
    collision_strategy: String,
    include: Value,
    manifest: Value,
    files: Map<String, Value>,
    selected_slugs: Vec<String>,
    agent_plans: Vec<Value>,
    project_plans: Vec<Value>,
    goal_plans: Vec<Value>,
    issue_plans: Vec<Value>,
    /// The rules of each of those plans, or null when it is done once.
    issue_rules: Vec<Value>,
    skills: ImportedSkills,
}

/// Trimmed non-empty string field of a manifest entry.
fn trimmed_string(entry: &Value, key: &str) -> Option<String> {
    entry
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Issue plan slug (contract 5.2 pin 1): manifest `slug` if
/// present/nonempty else `slugify(title)`; empty when both are
/// unusable (the preview title-required error case).
fn manifest_issue_slug(entry: &Value) -> String {
    trimmed_string(entry, "slug").unwrap_or_else(|| {
        slugify(
            entry
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    })
}

/// Deduped trimmed string items of a manifest array field, in
/// listed order (non-array/absent reads as empty).
fn deduped_strings(value: Option<&Value>) -> Vec<String> {
    let all = value.and_then(Value::as_array).into_iter().flatten();
    let all = all.filter_map(Value::as_str).map(str::trim);
    let mut seen = HashSet::new();
    all.filter(|text| !text.is_empty() && seen.insert(*text))
        .map(str::to_owned)
        .collect()
}

/// RFC3339 validity for preserved manifest timestamps (only
/// valid values travel to the store op; invalid ones warn).
fn is_valid_rfc3339(text: &str) -> bool {
    time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).is_ok()
}

/// See that what is in a manifest can be told apart, before any of it is said
/// again in errors and plans.
fn require_names(manifest: &Value) -> Result<(), ApiError> {
    company_package::require_small(manifest)?;
    for kind in ["agents", "projects", "goals", "issues"] {
        for one in manifest[kind].as_array().into_iter().flatten() {
            let slug = one["slug"].as_str().unwrap_or_default();
            company_package::require_slug(slug, kind)?;
            let names = [&one["title"], &one["name"]].map(|name| name.as_str());
            let is_long = |name: &Option<&str>| name.is_some_and(|name| name.len() > LONGEST_NAME);
            if slug.trim().is_empty() && names.iter().any(is_long) {
                return Err(ApiError::validation(format!(
                    "One of the {kind} has a name of more than {LONGEST_NAME} bytes and no slug"
                )));
            }
        }
    }
    let agents = manifest["agents"].as_array().into_iter().flatten();
    let mut seen = HashSet::new();
    let slugs = agents.filter_map(|agent| agent["slug"].as_str());
    for slug in slugs.filter(|slug| !slug.is_empty()) {
        if !seen.insert(slug) {
            return Err(ApiError::validation(format!(
                "Two agents have the slug \"{slug}\". Give one of them another."
            )));
        }
    }
    Ok(())
}

/// The texts in the folders of agents, by the slugs of those.
type AgentTexts<'f> = HashMap<&'f str, Vec<(&'f str, &'f Value)>>;

fn agent_texts(files: &Map<String, Value>) -> AgentTexts<'_> {
    let mut all = AgentTexts::new();
    for (path, content) in files.iter().filter(|(_, content)| content.is_string()) {
        let below = path.strip_prefix("agents/");
        if let Some((slug, name)) = below.and_then(|below| below.split_once('/')) {
            all.entry(slug).or_default().push((name, content));
        }
    }
    all
}

/// What an agent of a package begins with: its Markdown file without the
/// settings at the head of it, and what else is in its folder.
fn first_files_of(
    agent: &Value,
    (files, texts): (&Map<String, Value>, &AgentTexts<'_>),
) -> Result<Option<FirstFiles>, ApiError> {
    const ENTRY: &str = "AGENTS.md";
    let slug = agent["slug"].as_str().unwrap_or_default();
    let folder = format!("agents/{slug}/");
    let own = texts.get(slug).into_iter().flatten();
    let own = own.map(|(name, content)| ((*name).to_owned(), (*content).clone()));
    let mut own: Map<String, Value> = own.collect();
    let path = clean_path(agent["path"].as_str().unwrap_or_default());
    let main = own.get(ENTRY).or_else(|| files.get(&path));
    if let Some(main) = main.and_then(Value::as_str) {
        let text = company_package::text_below(main);
        if let Some(name) = path.strip_prefix(folder.as_str()) {
            own.insert(name.to_owned(), json!(text));
        }
        own.insert(ENTRY.to_owned(), json!(text));
    }
    if own.is_empty() {
        return Ok(None);
    }
    FirstFiles::asked(&json!({ "files": own }))
}

/// See what new agents begin with. Gives back the files, and why some of the
/// agents cannot begin with theirs.
fn check_first_files(
    files: Map<String, Value>,
    new_agents: &[Value],
) -> Result<(Map<String, Value>, Vec<String>), ApiError> {
    let texts = agent_texts(&files);
    let mut refused = Vec::new();
    let mut bytes = 0;
    for agent in new_agents {
        // Many agents can name one file. It counts for each of them, also when
        // it is only settings, or nothing that an agent may have.
        let slug = agent["slug"].as_str().unwrap_or_default();
        let own = texts.get(slug).into_iter().flatten();
        let own = own.map(|(_, content)| *content);
        let main = clean_path(agent["path"].as_str().unwrap_or_default());
        let is_own = main.starts_with(&format!("agents/{slug}/"));
        let all = own.chain(files.get(&main).filter(|_| !is_own));
        bytes += all.filter_map(Value::as_str).map(str::len).sum::<usize>();
        if bytes > MOST_FIRST_BYTES {
            return Err(ApiError::validation(format!(
                "The files that agents begin with have more than {MOST_FIRST_BYTES} bytes"
            )));
        }
        if let Err(err) = first_files_of(agent, (&files, &texts)) {
            refused.push(format!(
                "Agent \"{slug}\" cannot begin with its files: {err}"
            ));
        }
    }
    drop(texts);
    Ok((files, refused))
}

/// The settings of runs that an agent brings along. It does nothing by itself
/// before somebody has looked at it (TS `sanitizeImportedAgentRuntimeConfig`).
fn quiet_runtime(said: &Value, slug: &str, warnings: &mut Vec<String>) -> Value {
    let mut runtime = said.as_object().cloned().unwrap_or_default();
    runtime.remove("modelProfiles");
    let beats = runtime.remove("heartbeat").filter(Value::is_object);
    let mut beats = beats.unwrap_or_else(|| json!({}));
    beats["enabled"] = json!(false);
    runtime.insert("heartbeat".to_owned(), beats);
    // It keeps all that is said to a provider, which only who runs the server
    // decides.
    if let Some(debug) = runtime.get_mut("debug").and_then(Value::as_object_mut) {
        debug.remove("providerTrace");
        if debug.is_empty() {
            runtime.remove("debug");
        }
    }
    // An account of another server is none here.
    let account = runtime.get(agent_accounts::SETTING);
    let is_of_person =
        |account: &Value| matches!(Named::read(account), Ok(Some(Named::OfPerson { .. })));
    if account.is_some_and(|account| !is_of_person(account)) {
        runtime.remove(agent_accounts::SETTING);
        warnings.push(format!(
            "The AI account of agent {slug} does not come along. Choose one here."
        ));
    }
    Value::Object(runtime)
}

/// Write what new agents begin with, before they are there. Their settings then
/// say where it is.
async fn write_first_files(
    state: &AppState,
    company: Uuid,
    validation: &ImportValidation,
    prepared: &mut PreparedImport,
) -> Result<Vec<(Owner, FirstFiles)>, ApiError> {
    let mut written = Vec::new();
    let texts = agent_texts(&validation.files);
    for input in &mut prepared.inputs {
        let slug = input["slug"].clone();
        let is_new = validation
            .agent_plans
            .iter()
            .any(|plan| plan["slug"] == slug && plan["action"] == "create");
        let adapter = input["adapter_type"].as_str().unwrap_or_default();
        if !is_new || !reads_instructions(adapter) {
            continue;
        }
        let mut agents = validation.manifest["agents"]
            .as_array()
            .into_iter()
            .flatten();
        let agent = agents.find(|agent| agent["slug"] == slug);
        let first = agent.map(|agent| first_files_of(agent, (&validation.files, &texts)));
        let first = match first.transpose() {
            Ok(first) => first.flatten(),
            Err(err) => {
                take_unused_back(state, written).await;
                return Err(err);
            }
        };
        let Some(first) = first else {
            let slug = slug.as_str().unwrap_or_default();
            prepared.warnings.push(format!(
                "Agent {slug} has no instructions in the package, so it begins without any."
            ));
            continue;
        };
        let id = Uuid::new_v4();
        let owner = Owner::new(&state.config.paperclip_home, company, id);
        let names = first.names();
        let (of, config) = (owner.clone(), input["adapter_config"].clone());
        match blocking(move || first.write(&of, &config)).await {
            Ok(config) => {
                input["adapter_config"] = config;
                input["id"] = json!(id);
                written.push((owner, names));
            }
            Err(err) => {
                take_unused_back(state, written).await;
                return Err(err);
            }
        }
    }
    Ok(written)
}

/// Take the files away again of agents that did not come to be.
async fn take_unused_back(state: &AppState, written: Vec<(Owner, FirstFiles)>) {
    for (owner, first) in written {
        // Only when it is certain that nobody has them.
        let id = owner.agent_id;
        match state.store.get_agent(id).await {
            Ok(_) => continue,
            Err(paperclip_db::StoreError::NotFound(_)) => {}
            Err(err) => {
                tracing::warn!(agent_id = %id, %err, "files that an agent may not need are left");
                continue;
            }
        }
        if let Err(err) = blocking(move || first.take_back(&owner)).await {
            tracing::warn!(agent_id = %id, %err, "files of an agent that was not brought in are left");
        }
    }
}

/// Where a package goes.
pub(crate) enum Target {
    Existing(Box<Company>),
    /// Its id is chosen beforehand, as secrets are encrypted for it.
    New {
        id: Uuid,
        name: Option<String>,
    },
}

impl Target {
    fn id(&self) -> Uuid {
        match self {
            Self::Existing(company) => company.id,
            Self::New { id, .. } => *id,
        }
    }

    /// Whether new agents wait until somebody lets them in. Whoever makes a
    /// company with them has just done so.
    fn asks_first(&self) -> bool {
        match self {
            Self::Existing(company) => company.require_board_approval_for_new_agents,
            Self::New { .. } => false,
        }
    }
}

/// Where somebody wants a package to go, when they may do that.
pub(crate) async fn target_of(
    state: &AppState,
    actor: &Actor,
    body: &mut Value,
    for_apply: bool,
) -> Result<Target, ApiError> {
    let target = &body["target"];
    match target["mode"].as_str() {
        Some("new_company") => {
            actor.require_instance_admin()?;
            let name = &target["newCompanyName"];
            if !name.is_null() && !name.is_string() {
                return Err(ApiError::validation("target.newCompanyName must be a text"));
            }
            let name = trimmed_string(target, "newCompanyName");
            // There is nothing in it that could be replaced.
            if body["collisionStrategy"] == "replace" {
                body["collisionStrategy"] = json!("rename");
            }
            let id = Uuid::new_v4();
            Ok(Target::New { id, name })
        }
        Some("existing_company") => {
            let id = target["companyId"].as_str().map(Uuid::parse_str);
            let Some(Ok(id)) = id else {
                return Err(ApiError::validation("target.companyId must be an id"));
            };
            require_importer(state, actor, id, for_apply).await?;
            if body["collisionStrategy"] == "replace" {
                return Err(ApiError::validation(
                    "What is in a company is not replaced here. Choose rename or skip.",
                ));
            }
            let company = state.store.get_company(id).await?;
            Ok(Target::Existing(Box::new(company)))
        }
        _ => Err(ApiError::validation(
            "target.mode must be new_company or existing_company",
        )),
    }
}

/// See that somebody may look at what would come of an import, or do it.
async fn require_importer(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    for_apply: bool,
) -> Result<(), ApiError> {
    actor.require_company(company)?;
    actor.require_board()?;
    if for_apply {
        // It makes agents. Different from TS, which does not ask people.
        assert_company_permission(state, actor, company, "agents:create").await?;
    }
    Ok(())
}

/// The routes of one company only bring something into that one (TS safe
/// import).
fn require_own_target(body: &Value, company: Uuid) -> Result<(), ApiError> {
    if !body.is_object() {
        return Err(ApiError::validation(
            "import preview body must be an object",
        ));
    }
    let target = &body["target"];
    if target["mode"] != "existing_company" || target["companyId"] != company.to_string() {
        return Err(ApiError::forbidden(
            "Safe import route can only target the route company",
        ));
    }
    Ok(())
}

/// What a new company is called: as somebody said, or as its package says.
async fn new_name(
    state: &AppState,
    given: Option<&str>,
    manifest: &Value,
) -> Result<String, ApiError> {
    let said = || {
        trimmed_string(&manifest["company"], "name")
            .or_else(|| trimmed_string(&manifest["source"], "companyName"))
            .unwrap_or_else(|| USUAL_NAME.to_owned())
    };
    let name = given.map_or_else(said, str::to_owned);
    if name.len() > LONGEST_NAME {
        return Err(ApiError::validation(format!(
            "The name of the company has more than {LONGEST_NAME} bytes"
        )));
    }
    if given.is_some() {
        return Ok(name);
    }
    let all = state.store.list_companies().await?;
    let taken: HashSet<_> = all
        .iter()
        .map(|one| one.name.trim().to_lowercase())
        .collect();
    let numbered = (2..TRIES).map(|number| format!("{name} ({number})"));
    let mut names = std::iter::once(name.clone()).chain(numbered);
    let free = names.find(|name| !taken.contains(&name.to_lowercase()));
    // Two companies may have one name.
    Ok(free.unwrap_or(name))
}

/// The files that somebody chose of a package.
fn chosen_files(said: &Value) -> Result<Option<BTreeSet<String>>, ApiError> {
    if said.is_null() {
        return Ok(None);
    }
    let all = said.as_array().and_then(|all| {
        let paths = all.iter().map(|path| path.as_str().map(clean_path));
        paths.collect::<Option<BTreeSet<_>>>()
    });
    let all = all.ok_or_else(|| ApiError::validation("selectedFiles must be a list of paths"))?;
    Ok(Some(all))
}

/// The files are taken out of what was sent, as they may be large.
async fn validate_import(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    body: &mut Value,
) -> Result<ImportValidation, ApiError> {
    let sent_files = body.pointer_mut("/source/files").map(Value::take);
    let body = &*body;
    let collision_strategy = match body.get("collisionStrategy") {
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

    // Include resolution: bounded preview plans agents +
    // projects (Phase 12 S5 wave 2) + goals (Phase 18 Z2) +
    // issues (Phase 19 A2) + skills (P84), which also come with agents.
    // Export keeps its own deferred pin.
    let mut include = json!({
        "company": true,
        "agents": true,
        "projects": false,
        "goals": false,
        "issues": false,
        "skills": false,
    });
    if let Some(requested) = body.get("include").and_then(Value::as_object) {
        for (key, value) in requested {
            match key.as_str() {
                "company" | "agents" | "projects" | "goals" | "issues" | "skills" => {
                    match value.as_bool() {
                        Some(flag) => {
                            include[key.as_str()] = json!(flag);
                        }
                        None => errors.push(format!("include.{key} must be a boolean")),
                    }
                }
                other => errors.push(format!("unknown include field \"{other}\"")),
            }
        }
    }

    // Source: inline files only (contract S4.1). GitHub fetch is a
    // deferred SSRF surface — loud in errors[], never fetched.
    let source = &body["source"];
    let mut files = Map::new();
    match source.get("type").and_then(Value::as_str) {
        Some("inline") => {
            match sent_files {
                Some(Value::Object(sent)) => files = sent,
                _ => errors.push("Import source files must be an inline file map.".to_owned()),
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

    let root = source.get("rootPath").and_then(Value::as_str);
    let files = company_package::from_root(files, root);
    let sent = body.get("manifest").filter(|sent| !sent.is_null()).cloned();
    let chosen = chosen_files(&body["selectedFiles"])?;
    let chooses = chosen.is_some();
    let finds = move || find_manifest(sent, files, chosen.as_ref());
    let Found {
        files,
        manifest,
        warnings: more,
        is_package,
    } = blocking(finds).await?;
    warnings.extend(more);
    if manifest.is_some() && chooses && !is_package {
        errors.push("Only the files of a package with a COMPANY.md can be chosen.".to_owned());
    }
    if manifest.is_none() {
        errors.push(
            "Bundle manifest not found: provide manifest.json (or a manifest object) in the inline files, \
             or a package with a COMPANY.md."
                .to_owned(),
        );
    }
    let checks = move || {
        let wrong = wrong_blobs(&files);
        Ok((files, wrong))
    };
    let (files, wrong) = blocking(checks).await?;
    errors.extend(wrong);
    let manifest_value = manifest.unwrap_or_else(|| json!({}));
    require_names(&manifest_value)?;
    let manifest_agents: Vec<Value> = manifest_value
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Credential + secret-binding rejection (contract S4.1/S4.2):
    // every agent adapterConfig/adapterOverrides, recursive, no
    // allowlist; any secret_ref/user_secret_ref binding anywhere in
    // the manifest is instance-local and travels nowhere.
    let overrides = body.get("adapterOverrides").cloned().unwrap_or(Value::Null);
    for agent in &manifest_agents {
        let slug = agent
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        for field in ["adapterConfig", "runtimeConfig", "permissions", "metadata"] {
            if let Some(value) = agent.get(field)
                && let Some(found) = find_credential_key(value)
            {
                errors.push(format!(
                    "Agent \"{slug}\" {field} contains credential-shaped field \"{found}\"; remove credential material before import."
                ));
            }
        }
        // Preview surfacing (gap-fix HIGH): bundle permissions are
        // dropped at apply, never imported verbatim — say so here
        // with the top-level key names so the board sees the grant
        // that will NOT be minted.
        if let Some(keys) = agent
            .get("permissions")
            .and_then(Value::as_object)
            .filter(|map| !map.is_empty())
            .map(|map| {
                let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                keys.sort_unstable();
                keys.join(", ")
            })
        {
            warnings.push(format!(
                "Agent \"{slug}\" bundle permissions ({keys}) will not be imported; the imported agent starts with empty permissions."
            ));
        }
        for dangerous in ["env", "cwd"] {
            if agent
                .get("adapterConfig")
                .and_then(Value::as_object)
                .and_then(|config| config.get(dangerous))
                .is_some_and(|v| {
                    !(matches!(v, Value::Null) || matches!(v, Value::Object(m) if m.is_empty()))
                })
            {
                warnings.push(format!(
                    "Agent \"{slug}\" adapterConfig.{dangerous} will be dropped at import (system-dependent execution shaping does not travel)."
                ));
            }
        }
        if let Some(found) = overrides
            .as_object()
            .and_then(|map| map.get(&slug))
            .and_then(|entry| entry.get("adapterConfig"))
            .and_then(find_credential_key)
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

    // Project env bindings are validated agent-safe in preview
    // (Phase 12 S5): an unknown envInput kind for a project is a
    // preview error, never a silent skip at apply.
    if let Some(env_inputs) = manifest_value.get("envInputs").and_then(Value::as_array) {
        for input in env_inputs {
            let Some(project_slug) = input.get("projectSlug").and_then(Value::as_str) else {
                continue;
            };
            let kind = input
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let key = input.get("key").and_then(Value::as_str).unwrap_or_default();
            if kind != "plain" && kind != "secret" {
                errors.push(format!(
                    "Env input \"{key}\" for project \"{project_slug}\" has unknown kind \"{kind}\"."
                ));
            }
        }
    }

    // Selection + collision plans against existing company agents.
    // Apply is deferred: plans describe intent only, nothing writes.
    let selection: Option<HashSet<String>> = match body.get("agents") {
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
    let name_overrides: HashMap<String, String> = body
        .get("nameOverrides")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|text| (k.clone(), text.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let mut agent_plans: Vec<Value> = Vec::new();
    let mut new_agents = Vec::new();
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
        if action == "create" {
            new_agents.push(json!({ "slug": slug, "path": agent["path"] }));
        }
        agent_plans.push(json!({
            "slug": slug,
            "action": action,
            "plannedName": planned_name,
            "existingAgentId": existing_id,
            "reason": reason,
        }));
    }
    let checks = move || check_first_files(files, &new_agents);
    let (files, refused) = blocking(checks).await?;
    errors.extend(refused);
    // Project plans (Phase 12 S5 wave 2): agent-safe NEVER
    // updates (update exists only upstream board_full+replace,
    // and replace is refused on this route). Collision is by
    // slugify(name) against existing project names (no url_key
    // column in the Rust schema): skip -> existing id; rename
    // -> uniqueProjectName ("Name 2", ...). nameOverrides apply
    // afterwards, keyed by plan slug.
    let mut project_plans: Vec<Value> = Vec::new();
    if include["projects"].as_bool() == Some(true) {
        let manifest_projects: Vec<Value> = manifest_value
            .get("projects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let existing_projects = state
            .store
            .list_projects(company_id)
            .await
            .map_err(ApiError::from)?;
        let mut existing_by_slug: HashMap<String, (Uuid, String)> = HashMap::new();
        let mut taken_slugs: HashSet<String> = HashSet::new();
        let readable =
            crate::services::authorization::readable_projects(&state.store, actor, company_id)
                .await?;
        for project in existing_projects
            .iter()
            .filter(|project| readable.contains(&project.id))
        {
            let slug = slugify(&project.name);
            taken_slugs.insert(slug.clone());
            existing_by_slug
                .entry(slug)
                .or_insert((project.id, project.name.clone()));
        }
        for project in &manifest_projects {
            let name = project
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            let slug = project
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| slugify(name.as_deref().unwrap_or("project")));
            let name = name.unwrap_or_else(|| slug.clone());
            let collision_slug = slugify(&name);
            let collision_slug = if collision_slug.is_empty() {
                slug.clone()
            } else {
                collision_slug
            };
            let (action, planned_name, existing_id, reason): (&str, String, Value, Value) =
                match existing_by_slug.get(&collision_slug) {
                    Some((existing_id, existing_name)) if collision_strategy == "skip" => (
                        "skip",
                        existing_name.clone(),
                        json!(existing_id.to_string()),
                        json!("Existing slug matched; skip strategy."),
                    ),
                    Some((existing_id, _existing_name)) => {
                        let renamed = unique_project_name(&name, &mut taken_slugs);
                        (
                            "create",
                            renamed,
                            json!(existing_id.to_string()),
                            json!("Existing slug matched; rename strategy."),
                        )
                    }
                    None => ("create", name, Value::Null, Value::Null),
                };
            project_plans.push(json!({
                "slug": slug,
                "action": action,
                "plannedName": planned_name,
                "existingProjectId": existing_id,
                "reason": reason,
            }));
        }
        for plan in &mut project_plans {
            let plan_slug = plan
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(override_name) = name_overrides.get(&plan_slug)
                && let Some(object) = plan.as_object_mut()
            {
                object.insert("plannedName".to_owned(), json!(override_name));
            }
        }
    }
    // Goal plans (Phase 18 Z2, Rust-invented extension: upstream
    // portability has no goals): agent-safe NEVER updates.
    // Identity is the manifest `slug` if present/nonempty else
    // slugify(title); collision is by slugify(title) against
    // existing goal titles, mirroring projects above (skip ->
    // existing id; rename -> uniqueProjectName). Goals carry no
    // slug column, so the plan slug is the manifest slug.
    let mut goal_plans: Vec<Value> = Vec::new();
    if include["goals"].as_bool() == Some(true) {
        let manifest_goals: Vec<Value> = manifest_value
            .get("goals")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let existing_goals = state
            .store
            .list_goals(company_id)
            .await
            .map_err(ApiError::from)?;
        let mut existing_goal_by_slug: HashMap<String, (Uuid, String)> = HashMap::new();
        let mut taken_goal_slugs: HashSet<String> = HashSet::new();
        for goal in &existing_goals {
            let slug = slugify(&goal.title);
            taken_goal_slugs.insert(slug.clone());
            existing_goal_by_slug
                .entry(slug)
                .or_insert((goal.id, goal.title.clone()));
        }
        for entry in &manifest_goals {
            let title = entry
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            let slug = entry
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| slugify(title.as_deref().unwrap_or_default()));
            let Some(title) = title.filter(|_| !slug.is_empty()) else {
                errors.push("Goal title is required".to_owned());
                continue;
            };
            if let Some(level) = entry.get("level").filter(|v| !v.is_null()) {
                let known = level
                    .as_str()
                    .is_some_and(|text| matches!(text, "company" | "team" | "agent" | "task"));
                if !known {
                    let shown = level
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| level.to_string());
                    errors.push(format!("Goal \"{slug}\" has unknown level \"{shown}\""));
                }
            }
            if let Some(status) = entry.get("status").filter(|v| !v.is_null()) {
                let known = status.as_str().is_some_and(|text| {
                    matches!(text, "planned" | "active" | "achieved" | "cancelled")
                });
                if !known {
                    let shown = status
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| status.to_string());
                    errors.push(format!("Goal \"{slug}\" has unknown status \"{shown}\""));
                }
            }
            let collision_slug = slugify(&title);
            let collision_slug = if collision_slug.is_empty() {
                slug.clone()
            } else {
                collision_slug
            };
            let (action, planned_title, existing_id, reason): (&str, String, Value, Value) =
                match existing_goal_by_slug.get(&collision_slug) {
                    Some((existing_id, existing_title)) if collision_strategy == "skip" => (
                        "skip",
                        existing_title.clone(),
                        json!(existing_id.to_string()),
                        json!("Existing slug matched; skip strategy."),
                    ),
                    Some((existing_id, _existing_title)) => {
                        let renamed = unique_project_name(&title, &mut taken_goal_slugs);
                        (
                            "create",
                            renamed,
                            json!(existing_id.to_string()),
                            json!("Existing slug matched; rename strategy."),
                        )
                    }
                    None => ("create", title, Value::Null, Value::Null),
                };
            goal_plans.push(json!({
                "slug": slug,
                "action": action,
                "plannedTitle": planned_title,
                "existingGoalId": existing_id,
                "reason": reason,
            }));
        }
        // Parent-cycle validation (Phase 18 review MEDIUM): a
        // manifest cycle (A parent B, B parent A, any length)
        // is a loud validation error here, mirroring the level/
        // status errors above. Self-parent stays the pinned
        // warn-and-continue case in `prepare_import`, so it is
        // excluded from the graph. The store parent pass
        // re-checks defensively for direct store callers.
        {
            let slug_of = |entry: &Value| -> String {
                entry
                    .get("slug")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        slugify(
                            entry
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                        )
                    })
            };
            let mut parent_by_slug: HashMap<String, String> = HashMap::new();
            for entry in &manifest_goals {
                let slug = slug_of(entry);
                if slug.is_empty() {
                    continue;
                }
                if let Some(parent) = entry
                    .get("parentSlug")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    && parent != slug
                {
                    parent_by_slug
                        .entry(slug)
                        .or_insert_with(|| parent.to_owned());
                }
            }
            let mut cycle_reported: HashSet<String> = HashSet::new();
            for entry in &manifest_goals {
                let start = slug_of(entry);
                if start.is_empty() || cycle_reported.contains(&start) {
                    continue;
                }
                let mut seen: HashSet<String> = HashSet::new();
                let mut cursor = start.clone();
                loop {
                    if !seen.insert(cursor.clone()) {
                        errors.push(format!("Goal \"{start}\" parent chain contains a cycle"));
                        cycle_reported.extend(seen);
                        break;
                    }
                    match parent_by_slug.get(&cursor) {
                        Some(parent) => cursor = parent.clone(),
                        None => break,
                    }
                }
            }
        }
        for plan in &mut goal_plans {
            let plan_slug = plan
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(override_title) = name_overrides.get(&plan_slug)
                && let Some(object) = plan.as_object_mut()
            {
                object.insert("plannedTitle".to_owned(), json!(override_title));
            }
        }
    }
    // Issue plans (Phase 19 A2, contract 5.2 pins 1-2):
    // EVERY manifest issue is an unconditional `create` (no
    // lookup, no collision check; `skip` never emitted).
    // Those that repeat become routines; what is wrong with their
    // rules is an error, so that apply aborts 422 with zero writes.
    // agent_safe policy errors carry the exact upstream
    // strings. `nameOverrides` apply AFTER the loop (Rust
    // projects/goals precedent; recorded divergence from the
    // upstream dead-loop no-op, A19-5).
    let mut issue_plans: Vec<Value> = Vec::new();
    let mut repeated = Vec::new();
    if include["issues"].as_bool() == Some(true) {
        let manifest_issues = manifest_value["issues"].as_array();
        for entry in manifest_issues.into_iter().flatten() {
            let slug = manifest_issue_slug(entry);
            if slug.is_empty() {
                errors.push("Issue title is required".to_owned());
                continue;
            }
            let title = trimmed_string(entry, "title").unwrap_or_else(|| slug.clone());
            let recurring = repeats(entry);
            if recurring {
                let planned = name_overrides.get(&slug).unwrap_or(&title).clone();
                repeated.push((issue_plans.len(), entry.clone(), slug.clone(), planned));
            }
            if entry
                .get("executionWorkspaceSettings")
                .is_some_and(|v| !v.is_null())
            {
                errors.push(format!(
                    "Safe import does not allow task {slug} executionWorkspaceSettings."
                ));
            }
            if entry
                .get("assigneeAdapterOverrides")
                .is_some_and(|v| !v.is_null())
            {
                errors.push(format!(
                    "Safe import does not allow task {slug} assigneeAdapterOverrides."
                ));
            }
            issue_plans.push(json!({
                "slug": slug,
                "action": "create",
                "plannedTitle": title,
                "reason": if recurring {
                    json!("Recurring task will be imported as a routine.")
                } else {
                    Value::Null
                },
            }));
        }
        for plan in &mut issue_plans {
            let plan_slug = plan
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(override_title) = name_overrides.get(&plan_slug)
                && let Some(object) = plan.as_object_mut()
            {
                object.insert("plannedTitle".to_owned(), json!(override_title));
            }
        }
    }
    let mut issue_rules = vec![Value::Null; issue_plans.len()];
    // Looking for when each is due takes a while.
    let reads = move || {
        let mut rules = Rules::default();
        for (at, entry, slug, planned) in repeated {
            issue_rules[at] = rules.read(&entry, &slug, &planned);
        }
        Ok((issue_rules, rules))
    };
    let (issue_rules, rules) = blocking(reads).await?;
    errors.extend(rules.errors);
    warnings.extend(rules.warnings);
    Ok(ImportValidation {
        errors,
        warnings,
        collision_strategy,
        include,
        manifest: manifest_value,
        files,
        selected_slugs,
        agent_plans,
        project_plans,
        goal_plans,
        issue_plans,
        issue_rules,
        skills: ImportedSkills::default(),
    })
}

/// Decide what becomes of the skills of a package, and note what is wrong with
/// them. They also come when only its agents are asked for, as those need them.
async fn plan_skills(
    state: &AppState,
    actor: &Actor,
    target: &Target,
    validation: &mut ImportValidation,
) -> Result<(), ApiError> {
    if validation.include["skills"] != true && validation.include["agents"] != true {
        return Ok(());
    }
    let company = target.id();
    let (mut has, mut rules) = (Vec::new(), None);
    if matches!(target, Target::Existing(_)) {
        let visible = skill_visibility(&state.store, Some(actor), company).await?;
        for skill in state.store.list_company_skills(company, None).await? {
            let slug = skill["slug"].as_str().unwrap_or_default();
            has.push(Has {
                id: skill["id"].as_str().map(str::to_owned),
                key: skill["key"].as_str().unwrap_or_default().to_owned(),
                slug: normalize_agent_url_key(slug).unwrap_or_else(|| slug.to_owned()),
                is_seen: skill_visible(&visible, &skill),
            });
        }
        rules = match skill_rules(&state.store, actor, company).await {
            Ok(rules) => Some(rules),
            Err(ApiError::Forbidden(_)) => {
                let none = json!({ "materialized": true, "defaultEffect": "deny", "rules": [] });
                Some((none, SkillPolicyPrincipal::board("")))
            }
            Err(err) => return Err(err),
        };
    }
    let keys: HashSet<String> = has.iter().map(|one| one.key.clone()).collect();
    has.extend(imported_skills::built_in().filter(|one| !keys.contains(&one.key)));
    let skips = validation.collision_strategy == "skip";
    let picked: HashSet<String> = validation.selected_slugs.iter().cloned().collect();
    let manifest = validation.manifest.take();
    let files = std::mem::take(&mut validation.files);
    let plans = move || {
        let library = Library {
            company,
            has: &has,
            skips,
            rules: rules.as_ref(),
        };
        let mut plan = ImportedSkills::plan(&manifest, &files, &library);
        let agents = manifest["agents"].as_array().into_iter().flatten();
        let is_picked = |slug: &str| picked.contains(slug);
        let agents = agents.filter(|agent| agent["slug"].as_str().is_some_and(is_picked));
        plan.miss(agents, &has);
        Ok((plan, manifest, files))
    };
    let (mut plan, manifest, files) = blocking(plans).await?;
    validation.manifest = manifest;
    validation.files = files;
    validation.errors.append(&mut plan.errors);
    let warnings = std::mem::take(&mut plan.warnings);
    validation.warnings.extend(warnings.told());
    validation.skills = plan;
    Ok(())
}

async fn post_import_preview(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    sent: Bytes,
) -> Result<Response, ApiError> {
    require_open(&state.config)?;
    let company_id = path_uuid(&cid)?;
    let company =
        require_board_or_company_ceo(&state, &actor, company_id, "company imports").await?;
    let room = state.imports.room()?;
    let target = Target::Existing(Box::new(company));
    let shows = async move {
        let body = blocking(move || read_json(&sent)).await?;
        require_own_target(&body, company_id)?;
        show(&state, &actor, &target, body, room).await
    };
    to_the_end(shows).await
}

/// Tell only as many as somebody can read.
fn few(warnings: &mut Vec<String>) {
    let more = warnings.len().saturating_sub(MOST_WARNINGS);
    if more > 0 {
        warnings.truncate(MOST_WARNINGS);
        warnings.push(format!("{more} more warnings are left out."));
    }
}

/// Leave out what is in files as soon as all together are too large to be shown.
/// Their names stay, as somebody may choose some of them. Tells how many it were.
fn shorten(files: &mut Map<String, Value>) -> usize {
    let (mut shown, mut left_out) = (0, 0);
    for content in files.values_mut() {
        let text = content.as_str().or_else(|| content["data"].as_str());
        let size = text.map_or(0, str::len);
        if shown + size > MOST_SHOWN {
            *content = json!("");
            left_out += 1;
        } else {
            shown += size;
        }
    }
    left_out
}

/// What would come of an import. It writes nothing.
pub(crate) async fn preview_of(
    state: &AppState,
    actor: &Actor,
    target: &Target,
    body: &mut Value,
) -> Result<Value, ApiError> {
    let mut validation = validate_import(state, actor, target.id(), body).await?;
    plan_skills(state, actor, target, &mut validation).await?;
    let (id, name, action) = match target {
        Target::Existing(company) => {
            let id = json!(company.id.to_string());
            (id, company.name.clone(), "none")
        }
        Target::New { name, .. } => {
            let name = new_name(state, name.as_deref(), &validation.manifest).await?;
            (Value::Null, name, "create")
        }
    };
    few(&mut validation.warnings);
    let env_inputs = validation
        .manifest
        .get("envInputs")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let more = shorten(&mut validation.files);
    if more > 0 {
        validation.warnings.push(format!(
            "{more} files are too large to be shown here, and look empty. They come along as they are."
        ));
    }
    let mut told = json!({
        "include": validation.include,
        "targetCompanyId": id,
        "targetCompanyName": name,
        "collisionStrategy": validation.collision_strategy,
        "selectedAgentSlugs": validation.selected_slugs,
        "plan": {
            "companyAction": action,
            "agentPlans": validation.agent_plans,
            "projectPlans": validation.project_plans,
            "goalPlans": validation.goal_plans,
            "issuePlans": validation.issue_plans,
        },
        "envInputs": env_inputs,
        "warnings": validation.warnings,
        "errors": validation.errors,
    });
    // These are large, and `json!` would copy them.
    told["manifest"] = validation.manifest;
    told["files"] = Value::Object(validation.files);
    Ok(told)
}

// -- import apply (Phase 11 S4 bounded core) ---------------------------------

/// Upstream `envInputScopedKey` (`company-portability.ts:2968-2972`).
fn env_input_scoped_key(input: &Value) -> String {
    let key = input.get("key").and_then(Value::as_str).unwrap_or_default();
    if let Some(slug) = input.get("agentSlug").and_then(Value::as_str) {
        format!("agent:{slug}:{key}")
    } else if let Some(slug) = input.get("projectSlug").and_then(Value::as_str) {
        format!("project:{slug}:{key}")
    } else {
        key.to_owned()
    }
}

/// Value resolution (upstream `envInputValue` `:2974-2980`: scoped
/// key, then bare key, both from the apply body's `secretValues`).
/// Recorded divergence: `plain` inputs additionally fall back to
/// their exported `defaultValue` (export writes the plain value
/// there by construction, and round-tripping it is the point of
/// the bounded core); `secret` inputs never fall back.
fn resolve_env_input_value(input: &Value, secret_values: &Map<String, Value>) -> Option<String> {
    let key = input.get("key").and_then(Value::as_str).unwrap_or_default();
    let scoped = env_input_scoped_key(input);
    for candidate in [&scoped, &key.to_owned()] {
        if let Some(value) = secret_values.get(candidate).and_then(Value::as_str) {
            return Some(value.to_owned());
        }
    }
    if input.get("kind").and_then(Value::as_str) == Some("plain")
        && let Some(value) = input.get("defaultValue").and_then(Value::as_str)
    {
        return Some(value.to_owned());
    }
    None
}

/// Apply-only validation beyond the shared preview walkers
/// (contract S4.1 PINs): unknown `AgentRole` aborts (never a
/// silent fallback); agent-safe forbidden adapter types
/// (`process`/`http`, upstream `:219,3691`) abort unless an
/// override supplies a safe type; `paperclip_runner` imports are
/// deferred loud (D6). No silent `claude_local` default here.
fn apply_extra_errors(manifest: &Value, overrides: &Value, selected: &[String]) -> Vec<String> {
    let mut errors = Vec::new();
    let agents = manifest
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for agent in &agents {
        let slug = agent
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !selected.iter().any(|want| want == &slug) {
            continue;
        }
        let role = agent
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if AgentRole::from_str(role).is_err() {
            errors.push(format!("Agent \"{slug}\" has unknown role \"{role}\"."));
        }
        let override_entry = overrides.as_object().and_then(|map| map.get(&slug));
        let effective_type = override_entry
            .and_then(|entry| entry.get("adapterType"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                agent
                    .get("adapterType")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        match effective_type.as_deref() {
            None => errors.push(format!("Agent \"{slug}\" is missing adapterType.")),
            Some("process") | Some("http") => {
                errors.push(format!(
                    "Adapter type \"{}\" is not allowed in safe imports",
                    effective_type.expect("adapter type")
                ));
            }
            Some("paperclip_runner") => {
                errors.push(
                    "Adapter type \"paperclip_runner\" import is deferred (runner distribution NO-GO, D6)."
                        .to_owned(),
                );
            }
            Some(_) => {}
        }
        if override_entry
            .and_then(|entry| entry.get("runner"))
            .and_then(Value::as_str)
            == Some("paperclip")
        {
            errors.push(format!(
                "Agent \"{slug}\" runner override \"paperclip\" is deferred (runner distribution NO-GO, D6)."
            ));
        }
    }
    errors
}

struct PreparedImport {
    inputs: Vec<Value>,
    project_inputs: Vec<Value>,
    goal_inputs: Vec<Value>,
    issue_inputs: Vec<Value>,
    ciphertexts: BTreeMap<String, String>,
    warnings: Vec<String>,
    missing_required: Vec<String>,
}

/// Build the `import_agents_atomic` inputs (contract S4.2) and
/// encrypt secret values PRE-tx (routes_secrets encrypt pattern).
/// Plaintext secret values never reach the store layer.
#[allow(clippy::too_many_arguments)]
async fn prepare_import(
    state: &AppState,
    actor: &Actor,
    (company, asks_first): (Uuid, bool),
    manifest: &Value,
    overrides: &Value,
    secret_values: &Map<String, Value>,
    name_overrides: &Map<String, Value>,
    selected: &[String],
    collision_strategy: &str,
    created_by: &str,
    existing_slugs: &HashSet<String>,
    include_projects: bool,
    project_plans: &[Value],
    include_goals: bool,
    goal_plans: &[Value],
    include_issues: bool,
    (issue_plans, issue_rules): (&[Value], &[Value]),
    files: &Map<String, Value>,
    own: &mut ImportedFiles,
    skills: &ImportedSkills,
) -> Result<PreparedImport, ApiError> {
    let picked: HashSet<&str> = selected.iter().map(String::as_str).collect();
    let mut warnings: Vec<String> = Vec::new();
    let mut missing_required: Vec<String> = Vec::new();
    let mut ciphertexts: BTreeMap<String, String> = BTreeMap::new();
    let env_inputs = manifest
        .get("envInputs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for input in &env_inputs {
        let slug = input
            .get("agentSlug")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !picked.contains(slug) {
            continue;
        }
        if input.get("portability").and_then(Value::as_str) == Some("system_dependent") {
            let key = input.get("key").and_then(Value::as_str).unwrap_or_default();
            warnings.push(format!(
                "Environment input {key} for agent {slug} is system-dependent and may need manual adjustment after import."
            ));
        }
    }

    let provider = crate::services::secrets::global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let agents = manifest
        .get("agents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut inputs: Vec<Value> = Vec::new();
    for agent in &agents {
        let slug = agent
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !picked.contains(slug.as_str()) {
            continue;
        }
        let override_entry = overrides
            .as_object()
            .and_then(|map| map.get(&slug))
            .cloned()
            .unwrap_or(Value::Null);
        let adapter_type = override_entry
            .get("adapterType")
            .and_then(Value::as_str)
            .or_else(|| agent.get("adapterType").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        // Effective adapter config: manifest config shallow-merged
        // with the override config (override wins per key), then
        // the upstream import-normalization drops (:3701-3706).
        let mut adapter_config = agent
            .get("adapterConfig")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(override_config) = override_entry
            .get("adapterConfig")
            .and_then(Value::as_object)
        {
            for (key, value) in override_config {
                adapter_config.insert(key.clone(), value.clone());
            }
        }
        // Export-parity drops (Phase 11 gap-fix, security HIGH):
        // the manifest config must not smuggle execution-shaping
        // keys past the scrub the export applies — `env` string
        // entries (PATH hijack at binary resolution), `cwd`, and
        // absolute `command` are dropped loudly, never carried.
        for dangerous in ["env", "cwd"] {
            if adapter_config.get(dangerous).is_some_and(|v| {
                !(matches!(v, Value::Null) || matches!(v, Value::Object(m) if m.is_empty()))
            }) {
                warnings.push(format!(
                    "Agent \"{slug}\" adapterConfig.{dangerous} was dropped from the import (system-dependent execution shaping does not travel; env values arrive via envInputs bindings)."
                ));
            }
        }
        let dropped_config =
            drop_top_level_adapter_keys(&Value::Object(adapter_config), &slug, &mut warnings);
        let scrubbed_config = scrub_value(
            &dropped_config,
            &format!("Agent {slug} adapterConfig"),
            &mut warnings,
        );
        let adapter_config = skills.give(agent, &scrubbed_config, &mut warnings);
        if agent
            .get("permissionGrants")
            .and_then(Value::as_array)
            .is_some_and(|grants| !grants.is_empty())
        {
            warnings.push(format!(
                "Agent \"{slug}\" permission grants were not imported (no grant substrate in the bounded slice)."
            ));
        }
        if let Some(keys) = agent
            .get("permissions")
            .and_then(Value::as_object)
            .filter(|map| !map.is_empty())
            .map(|map| {
                let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                keys.sort_unstable();
                keys.join(", ")
            })
        {
            warnings.push(format!(
                "Agent \"{slug}\" bundle permissions ({keys}) were not imported; the imported agent starts with empty permissions."
            ));
        }
        let reports_to_slug = agent
            .get("reportsToSlug")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(target) = &reports_to_slug
            && !picked.contains(target.as_str())
            && !existing_slugs.contains(target)
        {
            warnings.push(format!(
                "Agent \"{slug}\" reportsTo \"{target}\" was not imported; manager link dropped."
            ));
        }
        // Env bindings for this agent (upstream parity: scoped
        // agent inputs write `adapterConfig.env` bindings).
        let mut env_bindings = Map::new();
        for input in &env_inputs {
            if input.get("agentSlug").and_then(Value::as_str) != Some(slug.as_str()) {
                continue;
            }
            let key = input
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let kind = input
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let value = resolve_env_input_value(input, secret_values)
                .filter(|text| !text.trim().is_empty());
            if value.is_none() {
                if input.get("requirement").and_then(Value::as_str) == Some("required") {
                    missing_required.push(env_input_scoped_key(input));
                }
                continue;
            }
            let value = value.expect("checked non-empty");
            match kind {
                "plain" => {
                    env_bindings.insert(key, json!({"kind": "plain", "value": value}));
                }
                "secret" => {
                    let slot = format!("{slug}\u{1}{key}");
                    let ciphertext = provider
                        .encrypt(&company.to_string(), &value)
                        .map_err(|err| ApiError::internal(err.to_string()))?;
                    ciphertexts.insert(slot.clone(), ciphertext);
                    env_bindings.insert(key, json!({"kind": "secret", "secret_key": slot}));
                }
                _ => {}
            }
        }
        let planned_name = name_overrides
            .get(&slug)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| {
                agent
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            });
        let appearance = match agent.get("appearance").filter(|sent| !sent.is_null()) {
            None => None,
            Some(sent) => {
                let sent = Appearance::parse(sent);
                if sent.is_none() {
                    warnings.push(format!(
                        "The appearance of agent {slug} is unknown here, so it gets another character."
                    ));
                }
                if sent
                    .as_ref()
                    .is_some_and(|sent| sent.custom_avatar_asset_id.is_some())
                {
                    warnings.push(format!(
                        "The uploaded avatar of agent {slug} is not imported; its character is."
                    ));
                }
                sent.map(|sent| sent.character())
            }
        };
        let runtime_config = quiet_runtime(&agent["runtimeConfig"], &slug, &mut warnings);
        if agent["runner"] == "paperclip" {
            warnings.push(format!(
                "Agent {slug} asks for Paperclip's own runner, which is not here; \
                 it works with the program itself."
            ));
        }
        inputs.push(json!({
            "slug": slug,
            "name": planned_name,
            "role": agent.get("role").and_then(Value::as_str).unwrap_or_default(),
            "title": agent.get("title").cloned().unwrap_or(Value::Null),
            "capabilities": agent.get("capabilities").cloned().unwrap_or(Value::Null),
            "appearance": appearance,
            "adapter_type": adapter_type,
            "adapter_config": adapter_config,
            "runtime_config": runtime_config,
            // Bundle permissions NEVER travel verbatim (Phase 11
            // gap-fix, security HIGH): keys like `canCreateAgents`
            // or `authorizationPolicy` would mint privilege the
            // board cannot see in the preview plan. Imported
            // agents start with empty permissions; the dropped
            // top-level key names are warned below. This matches
            // the S4.2 MUST-carry list, which omits permissions.
            "permissions": json!({}),
            "budget_monthly_cents": agent.get("budgetMonthlyCents").and_then(Value::as_i64).unwrap_or(0),
            "env_bindings": Value::Object(env_bindings),
            "reports_to_slug": reports_to_slug,
            "pending_approval": asks_first,
            "collision_strategy": collision_strategy,
            "created_by_user_id": created_by,
        }));
    }

    // Project inputs (Phase 12 S5 wave 2). Lead resolution and
    // secret minting complete in-tx in `import_apply_atomic`;
    // here the handler resolves values, encrypts secrets
    // pre-tx under `project:{slug}\x1f{key}` slots, validates
    // status/icon, and records lead warnings. Project inputs
    // carry no goal field of their own: the goals section below
    // may set `projects.goal_id` (first-link set-if-NULL) when
    // goal links resolve.
    let mut project_inputs: Vec<Value> = Vec::new();
    if include_projects {
        let manifest_projects: Vec<Value> = manifest
            .get("projects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let manifest_slug_of = |project: &Value| -> String {
            project
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    slugify(
                        project
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("project"),
                    )
                })
        };
        for plan in project_plans {
            let slug = plan
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let action = plan
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("create")
                .to_owned();
            let planned_name = plan
                .get("plannedName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let existing_project_id = plan
                .get("existingProjectId")
                .cloned()
                .unwrap_or(Value::Null);
            // Store slug for creates is slugify(plannedName)
            // (rename -> "Name 2" slug); envInputs matching
            // above stays on the manifest plan slug.
            let store_slug = if action == "skip" {
                slug.clone()
            } else {
                let candidate = slugify(&planned_name);
                if candidate.is_empty() {
                    slug.clone()
                } else {
                    candidate
                }
            };
            let Some(manifest_project) = manifest_projects
                .iter()
                .find(|p| manifest_slug_of(p) == slug)
            else {
                project_inputs.push(json!({
                    "slug": store_slug,
                    "manifest_slug": slug,
                    "action": action,
                    "existing_project_id": existing_project_id,
                    "name": planned_name,
                    "created_by_user_id": created_by,
                }));
                continue;
            };
            let lead_agent_slug = manifest_project
                .get("leadAgentSlug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            if let Some(lead_slug) = &lead_agent_slug
                && !picked.contains(lead_slug.as_str())
                && !existing_slugs.contains(lead_slug)
            {
                warnings.push(format!(
                    "Project \"{slug}\" lead agent \"{lead_slug}\" was not found among imported or existing agents; lead left unset."
                ));
            }
            // Plain seed from manifest.env (string or plain
            // binding forms); secret_ref forms were rejected
            // globally in preview validation.
            let mut env_bindings = Map::new();
            if let Some(env_obj) = manifest_project.get("env").and_then(Value::as_object) {
                for (env_key, env_value) in env_obj {
                    let plain = match env_value {
                        Value::String(text) => Some(text.clone()),
                        Value::Object(binding) => {
                            let kind = binding
                                .get("kind")
                                .or_else(|| binding.get("type"))
                                .and_then(Value::as_str);
                            if kind == Some("plain") {
                                binding
                                    .get("value")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    if let Some(value) = plain {
                        env_bindings
                            .insert(env_key.clone(), json!({"kind": "plain", "value": value}));
                    }
                }
            }
            for input in &env_inputs {
                if input.get("projectSlug").and_then(Value::as_str) != Some(slug.as_str()) {
                    continue;
                }
                let key = input
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let kind = input
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if input.get("portability").and_then(Value::as_str) == Some("system_dependent") {
                    warnings.push(format!(
                        "Environment input {key} for project {slug} is system-dependent and may need manual adjustment after import."
                    ));
                }
                let value = resolve_env_input_value(input, secret_values)
                    .filter(|text| !text.trim().is_empty());
                if value.is_none() {
                    if input.get("requirement").and_then(Value::as_str) == Some("required") {
                        missing_required.push(env_input_scoped_key(input));
                    }
                    continue;
                }
                let value = value.expect("checked non-empty");
                match kind {
                    "plain" => {
                        env_bindings.insert(key, json!({"kind": "plain", "value": value}));
                    }
                    "secret" => {
                        let slot = format!("project:{slug}\u{1}{key}");
                        let ciphertext = provider
                            .encrypt(&company.to_string(), &value)
                            .map_err(|err| ApiError::internal(err.to_string()))?;
                        ciphertexts.insert(slot.clone(), ciphertext);
                        env_bindings.insert(key, json!({"kind": "secret", "secret_key": slot}));
                    }
                    _ => {}
                }
            }
            let status = match manifest_project.get("status").and_then(Value::as_str) {
                Some(
                    value @ ("backlog" | "planned" | "in_progress" | "completed" | "cancelled"),
                ) => value.to_owned(),
                _ => "backlog".to_owned(),
            };
            let non_empty_string = |field: &str| -> Value {
                match manifest_project.get(field) {
                    Some(Value::String(text)) if !text.is_empty() => json!(text),
                    _ => Value::Null,
                }
            };
            let workspaces: Vec<Value> = manifest_project
                .get("workspaces")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|workspace| {
                            let ws_name = workspace
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|text| !text.is_empty())
                                .map(str::to_owned);
                            let ws_key = workspace
                                .get("key")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|text| !text.is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    slugify(ws_name.as_deref().unwrap_or("workspace"))
                                });
                            let ws_key = if ws_key.is_empty() {
                                "workspace".to_owned()
                            } else {
                                ws_key
                            };
                            let ws_string = |field: &str| -> Value {
                                workspace
                                    .get(field)
                                    .and_then(Value::as_str)
                                    .map(|text| json!(text))
                                    .unwrap_or(Value::Null)
                            };
                            json!({
                                "key": ws_key,
                                "name": ws_name.unwrap_or_else(|| workspace
                                    .get("key")
                                    .and_then(Value::as_str)
                                    .unwrap_or("workspace")
                                    .to_owned()),
                                "source_type": ws_string("sourceType"),
                                "repo_url": ws_string("repoUrl"),
                                "repo_ref": ws_string("repoRef"),
                                "default_ref": ws_string("defaultRef"),
                                "visibility": ws_string("visibility"),
                                "setup_command": ws_string("setupCommand"),
                                "cleanup_command": ws_string("cleanupCommand"),
                                "metadata": workspace.get("metadata").cloned().unwrap_or(Value::Null),
                                "is_primary": workspace.get("isPrimary").and_then(Value::as_bool).unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            project_inputs.push(json!({
                "slug": store_slug,
                "manifest_slug": slug,
                "action": action,
                "existing_project_id": existing_project_id,
                "created_by_user_id": created_by,
                "name": planned_name,
                "description": non_empty_string("description"),
                "lead_agent_slug": lead_agent_slug.map(Value::String).unwrap_or(Value::Null),
                "target_date": non_empty_string("targetDate"),
                "color": non_empty_string("color"),
                "icon": non_empty_string("icon"),
                "status": status,
                "env_bindings": Value::Object(env_bindings),
                "execution_workspace_policy": manifest_project
                    .get("executionWorkspacePolicy")
                    .cloned()
                    .unwrap_or(Value::Null),
                "workspaces": workspaces,
            }));
        }
    }
    // Goal inputs (Phase 18 Z2): built from the preview goal
    // plans joined back to their manifest entries by manifest
    // slug. Unknown owner/project/parent refs warn-and-continue
    // (mirroring the lead warning above); the store op resolves
    // imported (by manifest slug, renamed included) ∪ existing
    // slugs in-tx and silently leaves unknown refs unset.
    let mut goal_inputs: Vec<Value> = Vec::new();
    if include_goals {
        let manifest_goals: Vec<Value> = manifest
            .get("goals")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let manifest_goal_slug_of = |entry: &Value| -> String {
            entry
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    slugify(
                        entry
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    )
                })
        };
        // Known project refs: imported project plan slugs
        // (manifest slugs, renamed plans included) + slugify of
        // planned names + existing project name slugs — the same
        // union the store resolves (manifest map first, then the
        // slugify(name) fallback over post-section rows).
        let mut known_project_slugs: HashSet<String> = HashSet::new();
        for plan in project_plans {
            if let Some(plan_slug) = plan.get("slug").and_then(Value::as_str) {
                known_project_slugs.insert(plan_slug.to_owned());
            }
            if let Some(planned) = plan.get("plannedName").and_then(Value::as_str) {
                known_project_slugs.insert(slugify(planned));
            }
        }
        let readable =
            crate::services::authorization::readable_projects(&state.store, actor, company).await?;
        for project in state
            .store
            .list_projects(company)
            .await
            .map_err(ApiError::from)?
            .into_iter()
            .filter(|project| readable.contains(&project.id))
        {
            known_project_slugs.insert(slugify(&project.name));
        }
        let mut known_goal_slugs: HashSet<String> = HashSet::new();
        for plan in goal_plans {
            if let Some(plan_slug) = plan.get("slug").and_then(Value::as_str) {
                known_goal_slugs.insert(plan_slug.to_owned());
            }
        }
        for goal in state
            .store
            .list_goals(company)
            .await
            .map_err(ApiError::from)?
        {
            known_goal_slugs.insert(slugify(&goal.title));
        }
        for plan in goal_plans {
            let slug = plan
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let action = plan
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("create")
                .to_owned();
            let planned_title = plan
                .get("plannedTitle")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let existing_goal_id = plan.get("existingGoalId").cloned().unwrap_or(Value::Null);
            let Some(entry) = manifest_goals
                .iter()
                .find(|entry| manifest_goal_slug_of(entry) == slug)
            else {
                let mut input = json!({
                    "slug": slug,
                    "title": planned_title,
                    "action": action,
                });
                if existing_goal_id.is_string() {
                    input["existing_goal_id"] = existing_goal_id;
                }
                goal_inputs.push(input);
                continue;
            };
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            let level = entry
                .get("level")
                .and_then(Value::as_str)
                .unwrap_or("task")
                .to_owned();
            let status = entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("planned")
                .to_owned();
            let parent_slug = entry
                .get("parentSlug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            let owner_agent_slug = entry
                .get("ownerAgentSlug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            // Folded deduped project refs: `projectSlugs` in
            // listed order, then the singular `projectSlug`
            // alias when not already present.
            let mut project_refs: Vec<String> = Vec::new();
            if let Some(list) = entry.get("projectSlugs").and_then(Value::as_array) {
                for item in list {
                    if let Some(reference) =
                        item.as_str().map(str::trim).filter(|text| !text.is_empty())
                        && !project_refs.iter().any(|seen| seen.as_str() == reference)
                    {
                        project_refs.push(reference.to_owned());
                    }
                }
            }
            if let Some(reference) = entry
                .get("projectSlug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                && !project_refs.iter().any(|seen| seen.as_str() == reference)
            {
                project_refs.push(reference.to_owned());
            }
            if let Some(owner) = &owner_agent_slug
                && !picked.contains(owner.as_str())
                && !existing_slugs.contains(owner)
            {
                warnings.push(format!(
                    "Goal \"{slug}\" owner agent \"{owner}\" was not found among imported or existing agents; owner left unset."
                ));
            }
            for reference in &project_refs {
                if !known_project_slugs.contains(reference) {
                    warnings.push(format!(
                        "Goal \"{slug}\" references project \"{reference}\", which was not imported or does not exist; goal was created without that project link."
                    ));
                }
            }
            if let Some(parent) = &parent_slug {
                if parent == &slug {
                    warnings.push(format!(
                        "Goal \"{slug}\" cannot be its own parent; parent left unset."
                    ));
                } else if !known_goal_slugs.contains(parent) {
                    warnings.push(format!(
                        "Goal \"{slug}\" parent goal \"{parent}\" was not found among imported or existing goals; parent left unset."
                    ));
                }
            }
            let mut input = json!({
                "slug": slug,
                "title": planned_title,
                "action": action,
                "description": description.map(Value::String).unwrap_or(Value::Null),
                "level": level,
                "status": status,
                "parent_slug": parent_slug.map(Value::String).unwrap_or(Value::Null),
                "owner_agent_slug": owner_agent_slug.map(Value::String).unwrap_or(Value::Null),
                "project_manifest_slugs": project_refs,
            });
            if existing_goal_id.is_string() {
                input["existing_goal_id"] = existing_goal_id;
            }
            goal_inputs.push(input);
        }
    }
    // Issue inputs (Phase 19 A2, contract 5.2 pin 3): built
    // from the preview issue plans joined back to their
    // manifest entries by slug (manifest order; duplicate
    // slugs consume successive entries). Slug-level warnings
    // (pin 5) and the pin-6 deferred sub-shapes are computed
    // PRE-TX here with known-sets; the store op silently
    // nulls/skips unresolved refs in-tx (defense in depth).
    let mut issue_inputs: Vec<Value> = Vec::new();
    if include_issues {
        let manifest_issues: Vec<Value> = manifest
            .get("issues")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut entry_positions: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, entry) in manifest_issues.iter().enumerate() {
            let slug = manifest_issue_slug(entry);
            if !slug.is_empty() {
                entry_positions.entry(slug).or_default().push(index);
            }
        }
        let mut consumed: HashMap<String, usize> = HashMap::new();
        // Project-unknown resolves silently in the store
        // (pin 5: no warning), so no project known-set is
        // needed here; only existing agent statuses gate
        // the assignee warnings below.
        let mut existing_agent_status: HashMap<String, String> = HashMap::new();
        for agent in state
            .store
            .list_agents(company)
            .await
            .map_err(ApiError::from)?
        {
            existing_agent_status.insert(agent_slug(&agent), enum_string(&agent.status));
        }
        // Those that repeat are no tasks, so that nothing waits for them.
        let once = issue_plans.iter().zip(issue_rules);
        let once = once.filter(|(_, rules)| rules.is_null());
        let batch_issue_slugs: HashSet<String> = once
            .filter_map(|(plan, _)| plan.get("slug").and_then(Value::as_str).map(str::to_owned))
            .collect();
        // Workspace keys minted by THIS apply's projects
        // section, per project manifest slug (create plans
        // only; skip plans mint nothing). Mirrors the key
        // derivation in the project inputs above.
        let mut imported_workspace_keys: HashMap<String, HashSet<String>> = HashMap::new();
        if include_projects {
            let manifest_projects: Vec<Value> = manifest
                .get("projects")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let manifest_project_slug_of = |project: &Value| -> String {
                trimmed_string(project, "slug").unwrap_or_else(|| {
                    slugify(
                        project
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("project"),
                    )
                })
            };
            for plan in project_plans {
                if plan.get("action").and_then(Value::as_str) == Some("skip") {
                    continue;
                }
                let Some(plan_slug) = plan.get("slug").and_then(Value::as_str) else {
                    continue;
                };
                let Some(project) = manifest_projects
                    .iter()
                    .find(|p| manifest_project_slug_of(p) == plan_slug)
                else {
                    continue;
                };
                let mut keys: HashSet<String> = HashSet::new();
                if let Some(workspaces) = project.get("workspaces").and_then(Value::as_array) {
                    for workspace in workspaces {
                        let key = trimmed_string(workspace, "key").unwrap_or_else(|| {
                            let candidate = slugify(
                                workspace
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("workspace"),
                            );
                            if candidate.is_empty() {
                                "workspace".to_owned()
                            } else {
                                candidate
                            }
                        });
                        keys.insert(key);
                    }
                }
                imported_workspace_keys.insert(plan_slug.to_owned(), keys);
            }
        }
        // Accepted-edge state mirroring the store passes
        // (listed order; edges that would close a cycle
        // through already-accepted edges warn-and-skip).
<<<<<<< HEAD
        let (mut above, mut before) = (Above::default(), Before::default());
        let mut reads = Reads::from(files, own);
=======
        let slugs: Vec<_> = manifest_issues.iter().map(manifest_issue_slug).collect();
        let mut blocks: Vec<(&str, &str)> = Vec::new();
        for (entry, slug) in manifest_issues.iter().zip(&slugs) {
            let blockers = entry["blockedBy"].as_array().into_iter().flatten();
            let blockers = blockers.filter_map(Value::as_str).map(str::trim);
            let blockers = blockers.filter(|blocker| batch_issue_slugs.contains(*blocker));
            blocks.extend(blockers.map(|blocker| (blocker, slug.as_str())));
        }
        let (mut above, mut before) = (Above::default(), Before::along(&blocks));
        let mut reads = Reads::from(files);
>>>>>>> lane/p82-tasks-with-all-they-have
        for (plan, rules) in issue_plans.iter().zip(issue_rules) {
            let slug = plan
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let planned_title = plan
                .get("plannedTitle")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| slug.clone());
            let slot = consumed.entry(slug.clone()).or_insert(0);
            let entry = entry_positions
                .get(&slug)
                .and_then(|indexes| indexes.get(*slot))
                .map(|index| &manifest_issues[*index]);
            *slot += 1;
            let Some(entry) = entry else {
                issue_inputs.push(json!({
                    "slug": slug,
                    "title": planned_title,
                    "action": "create",
                    "created_by_user_id": created_by,
                }));
                continue;
            };
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let status = trimmed_string(entry, "status");
            let priority = trimmed_string(entry, "priority");
            let billing_code = trimmed_string(entry, "billingCode");
            let project_slug = trimmed_string(entry, "projectSlug");
            let workspace_key = trimmed_string(entry, "projectWorkspaceKey");
            let assignee_slug = trimmed_string(entry, "assigneeAgentSlug");
            let parent_slug = trimmed_string(entry, "parentSlug");
            let blocked_by = deduped_strings(entry.get("blockedBy"));
            if let Some(key) = &workspace_key {
                let resolved = project_slug.as_ref().is_some_and(|project| {
                    imported_workspace_keys
                        .get(project)
                        .is_some_and(|keys| keys.contains(key))
                });
                if !resolved {
                    warnings.push(format!(
                        "Task {slug} references workspace key {key}, but that workspace was not imported."
                    ));
                }
            }
            let mut assignee_resolved = false;
            if let Some(assignee) = &assignee_slug {
                if picked.contains(assignee.as_str()) {
                    assignee_resolved = true;
                } else if let Some(agent_status) = existing_agent_status.get(assignee) {
                    if agent_status == "pending_approval" || agent_status == "terminated" {
                        warnings.push(format!(
                            "Task {slug} assignee {assignee} is {agent_status}; imported work was left unassigned."
                        ));
                    } else {
                        assignee_resolved = true;
                    }
                }
            }
            if rules.is_object() {
                if !assignee_resolved {
                    warnings.push(format!(
                        "Routine {slug} was imported without an assignee and will stay paused until one is set."
                    ));
                }
                issue_inputs.push(json!({
                    "slug": slug,
                    "title": planned_title,
                    "action": "create",
                    "description": description,
                    "priority": priority,
                    "project_manifest_slug": project_slug,
                    "assignee_agent_slug": assignee_slug,
                    "routine": rules,
                }));
                continue;
            }
            if status.as_deref() == Some("in_progress") && !assignee_resolved {
                warnings.push(format!(
                    "Task {slug} was downgraded to todo because its assignee could not be imported as assignable work."
                ));
            }
            if let Some(parent) = &parent_slug {
                if parent == &slug {
                    warnings.push(format!(
                        "Task {slug} parent {parent} was skipped because it would create a parent cycle."
                    ));
                } else if !batch_issue_slugs.contains(parent) {
                    warnings.push(format!(
                        "Task {slug} parent {parent} was skipped because that task was not imported."
                    ));
                } else if !above.put(parent, &slug) {
                    warnings.push(format!(
                        "Task {slug} parent {parent} was skipped because it would create a parent cycle."
                    ));
                }
            }
            for blocker in &blocked_by {
                if blocker == &slug {
                    continue;
                }
                if !batch_issue_slugs.contains(blocker) {
                    warnings.push(format!(
                        "Task {slug} blocker {blocker} was skipped because that task was not imported."
                    ));
                    continue;
                }
                if !before.put(blocker, &slug)? {
                    warnings.push(format!(
                        "Task {slug} blocker {blocker} was skipped because it would create a blocking cycle."
                    ));
                }
            }
            // Preserved timestamps (pin 1): only valid RFC3339
            // values travel; invalid-with-warning (upstream
            // `readPortableIssueTimestamp` form).
            let mut timestamps = Map::new();
            for (camel, snake) in [
                ("createdAt", "created_at"),
                ("updatedAt", "updated_at"),
                ("startedAt", "started_at"),
                ("completedAt", "completed_at"),
                ("cancelledAt", "cancelled_at"),
            ] {
                let raw = entry
                    .get(camel)
                    .and_then(Value::as_str)
                    .or_else(|| entry.get(snake).and_then(Value::as_str));
                match raw {
                    Some(text) if is_valid_rfc3339(text) => {
                        timestamps.insert(snake.to_owned(), json!(text));
                    }
                    Some(_) => {
                        warnings.push(format!(
                            "Task {slug} {camel} was ignored because it is not a valid timestamp."
                        ));
                    }
                    None => {}
                }
            }
            let mut comments_out: Vec<Value> = Vec::new();
            // Files name a comment by its place in the package.
            let mut comment_ids: Vec<Option<Uuid>> = Vec::new();
            if let Some(comments) = entry.get("comments").and_then(Value::as_array) {
                for comment in comments {
                    let Some(body) = comment.get("body").and_then(Value::as_str) else {
                        comment_ids.push(None);
                        continue;
                    };
                    let comment_id = new_id();
                    comment_ids.push(Some(comment_id));
                    let author_agent_slug = trimmed_string(comment, "authorAgentSlug")
                        .or_else(|| trimmed_string(comment, "author_agent_slug"));
                    if let Some(author) = &author_agent_slug
                        && !picked.contains(author.as_str())
                        && !existing_slugs.contains(author)
                    {
                        warnings.push(format!(
                            "Comment on task {slug} was imported as a system comment because author agent {author} was not imported."
                        ));
                    }
                    let comment_created_at = comment
                        .get("createdAt")
                        .and_then(Value::as_str)
                        .or_else(|| comment.get("created_at").and_then(Value::as_str))
                        .filter(|text| is_valid_rfc3339(text))
                        .map(str::to_owned);
                    comments_out.push(json!({
                        "id": comment_id,
                        "body": body,
                        "author_type": comment
                            .get("authorType")
                            .and_then(Value::as_str)
                            .or_else(|| comment.get("author_type").and_then(Value::as_str))
                            .map(str::to_owned)
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                        "author_agent_slug": author_agent_slug
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                        "author_user_id": trimmed_string(comment, "authorUserId")
                            .or_else(|| trimmed_string(comment, "author_user_id"))
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                        "presentation": comment.get("presentation").cloned().unwrap_or(Value::Null),
                        "metadata": comment.get("metadata").cloned().unwrap_or(Value::Null),
                        "created_at": comment_created_at
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    }));
                }
            }
            let mut input = json!({
                "id": new_id(),
                "slug": slug,
                "title": planned_title,
                "action": "create",
                "description": description.map(Value::String).unwrap_or(Value::Null),
                "status": status.map(Value::String).unwrap_or(Value::Null),
                "priority": priority.map(Value::String).unwrap_or(Value::Null),
                "billing_code": billing_code.map(Value::String).unwrap_or(Value::Null),
                "project_manifest_slug": project_slug.map(Value::String).unwrap_or(Value::Null),
                "project_workspace_key": workspace_key.map(Value::String).unwrap_or(Value::Null),
                "assignee_agent_slug": assignee_slug.map(Value::String).unwrap_or(Value::Null),
                "parent_slug": parent_slug.map(Value::String).unwrap_or(Value::Null),
                "blocked_by_slugs": blocked_by,
                "timestamps": Value::Object(timestamps),
                "comments": comments_out,
                "created_by_user_id": created_by,
            });
            reads.put(&mut input, entry, &comment_ids, &mut warnings);
            issue_inputs.push(input);
        }
    }
    Ok(PreparedImport {
        inputs,
        project_inputs,
        goal_inputs,
        issue_inputs,
        ciphertexts,
        warnings,
        missing_required,
    })
}

/// `POST /api/companies/{cid}/imports/apply` (Phase 11 S4.1 PIN):
/// agent-safe only, existing-company inline source, board-only
/// writes by people with `agents:create` (CEO-agent apply answers
/// 403 — recorded divergence; secret minting is therefore
/// board-only by construction). `replace` answers 422 here per
/// the Phase 11 PIN (the preview route keeps upstream's 403).
/// The full preview validation re-runs at apply time; any error
/// aborts 422 with zero writes (adversarial TOCTOU pin).
async fn post_import_apply(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    sent: Bytes,
) -> JsonResult {
    require_open(&state.config)?;
    let company_id = path_uuid(&cid)?;
    require_importer(&state, &actor, company_id, true).await?;
    let company = state.store.get_company(company_id).await?;
    let room = state.imports.room()?;
    to_the_end(apply_import(state, actor, company, sent, room)).await
}

/// The room is free again when it is done.
async fn apply_import(
    state: AppState,
    actor: Actor,
    company: Company,
    sent: Bytes,
    _room: OwnedSemaphorePermit,
) -> JsonResult {
    let company_id = company.id;
    let mut body = blocking(move || read_json(&sent)).await?;
    if body.get("collisionStrategy").and_then(Value::as_str) == Some("replace") {
        return Err(ApiError::validation(
            "Safe import route does not allow replace collision strategy",
        ));
    }
    require_own_target(&body, company_id)?;
    let target = Target::Existing(Box::new(company));
    match bring_in(&state, &actor, target, &mut body, None).await? {
        Ok(told) => ok(told),
        Err(errors) => Ok(refused(&errors)),
    }
}

/// The answer to an import that cannot be done as it is.
pub(crate) fn refused(errors: &[String]) -> (StatusCode, Json<Value>) {
    let told = json!({ "error": errors.join("; "), "errors": errors });
    (StatusCode::UNPROCESSABLE_ENTITY, Json(told))
}

/// An object of what was sent, that may also be left out.
fn sent_map(body: &Value, key: &str) -> Result<Map<String, Value>, ApiError> {
    match &body[key] {
        Value::Null => Ok(Map::new()),
        Value::Object(map) => Ok(map.clone()),
        _ => Err(ApiError::validation(format!(
            "{key} must be an object of strings"
        ))),
    }
}

/// Bring a package into a company, or make one with it. Whoever calls this saw
/// that the actor may do it. Gives back what is wrong with the package when
/// something is; then nothing was written. The upload that it came in is over
/// when this is done.
pub(crate) async fn bring_in(
    state: &AppState,
    actor: &Actor,
    target: Target,
    body: &mut Value,
    transfer: Option<Uuid>,
) -> Result<Result<Value, Vec<String>>, ApiError> {
    let created_by = match actor {
        Actor::Board { user_id, .. } => user_id.to_string(),
        _ => return Err(ApiError::forbidden("board access required")),
    };
    let company_id = target.id();
    let mut validation = validate_import(state, actor, company_id, body).await?;
    plan_skills(state, actor, &target, &mut validation).await?;
    let overrides = body.get("adapterOverrides").cloned().unwrap_or(Value::Null);
    let mut errors = validation.errors.clone();
    errors.extend(apply_extra_errors(
        &validation.manifest,
        &overrides,
        &validation.selected_slugs,
    ));
    if !errors.is_empty() {
        return Ok(Err(errors));
    }
    let secret_values = sent_map(body, "secretValues")?;
    let name_overrides = sent_map(body, "nameOverrides")?;
    let takes_logo = matches!(target, Target::New { .. }) && validation.include["company"] == true;
    let config = state.config.clone();
    let takes = move || {
        let ImportValidation {
            files,
            manifest,
            warnings,
            ..
        } = &mut validation;
        let mut own = ImportedFiles::of(files, &config);
        if takes_logo {
            own.take_logo(files, manifest, warnings);
        }
        own.take_pictures(files, manifest, warnings);
        own.rename_pictures(files, manifest);
        let new_skills = validation.skills.written(&validation.files);
        Ok((validation, own, new_skills))
    };
    let (validation, mut own, new_skills) = blocking(takes).await?;
    let existing_agents = state.store.list_agents(company_id).await?;
    let existing_slugs: HashSet<String> = existing_agents.iter().map(agent_slug).collect();
    let mut prepared = prepare_import(
        state,
        actor,
        (company_id, target.asks_first()),
        &validation.manifest,
        &overrides,
        &secret_values,
        &name_overrides,
        &validation.selected_slugs,
        &validation.collision_strategy,
        &created_by,
        &existing_slugs,
        validation.include["projects"].as_bool() == Some(true),
        &validation.project_plans,
        validation.include["goals"].as_bool() == Some(true),
        &validation.goal_plans,
        validation.include["issues"].as_bool() == Some(true),
        (&validation.issue_plans, &validation.issue_rules),
        &validation.files,
        &mut own,
        &validation.skills,
    )
    .await?;
    if !prepared.missing_required.is_empty() {
        return Ok(Err(vec![format!(
            "Required environment values are missing: {}",
            prepared.missing_required.join(", ")
        )]));
    }
    if body["pauseAutomations"] == true {
        for input in &mut prepared.inputs {
            input["paused"] = json!(true);
        }
        let routines = prepared.issue_inputs.iter_mut();
        for input in routines.filter(|input| input["routine"].is_object()) {
            input["routine"]["status"] = json!("paused");
        }
    }
    let scope = crate::services::authorization::require_read_scope(actor)?;
    let name = match &target {
        Target::Existing(company) => company.name.clone(),
        Target::New { name, .. } => new_name(state, name.as_deref(), &validation.manifest).await?,
    };
    let more_files = own.more();
    let logo = own.logo;
    let written = write_first_files(state, company_id, &validation, &mut prepared).await?;
    let kept = match own.keep(state, actor, company_id, &validation.files).await {
        Ok(kept) => kept,
        Err(err) => {
            take_unused_back(state, written).await;
            return Err(err);
        }
    };
    let (reader, by) = (board_user_id(actor), issue_creator(actor));
    let colors = colors(&validation.manifest);
    let brought = Brought {
        agents: &prepared.inputs,
        projects: &prepared.project_inputs,
        goals: &prepared.goal_inputs,
        issues: &prepared.issue_inputs,
        skills: &new_skills,
        parts: Some(TaskParts {
            colors: &colors,
            files: &validation.files,
            by: &by,
            reader: &reader,
            assets: &kept,
            logo,
        }),
        ciphertexts: &prepared.ciphertexts,
        transfer,
    };
    let applied = match &target {
        Target::Existing(_) => state.store.import_into(company_id, &scope, &brought).await,
        Target::New { .. } => {
            let brings_company = validation.include["company"] == true;
            let company = &validation.manifest["company"];
            let description = trimmed_string(company, "description");
            let new = NewCompany {
                id: company_id,
                name: &name,
                description: description.as_deref().filter(|_| brings_company),
                needs_approval: brings_company
                    && company["requireBoardApprovalForNewAgents"] == true,
                owner: &board_user_id(actor),
                rights: &grants_for_human_role("owner"),
            };
            state.store.import_new_company(&new, &scope, &brought).await
        }
    };
    take_unused_back(state, written).await;
    if let Err(err) = &applied {
        take_back(state, company_id, &kept, err).await;
    }
    let applied = applied?;
    let is_new = matches!(target, Target::New { .. });
    if is_new {
        built_in_skills::company_made();
    }
    let results = |kind: &str| applied[kind].as_array().map_or(&[][..], Vec::as_slice);
    // These are few and are about all of it, so they come first.
    let said = results("warnings").iter().filter_map(Value::as_str);
    let mut warnings: Vec<String> = said.map(str::to_owned).collect();
    warnings.extend(more_files);
    warnings.extend(validation.warnings);
    warnings.append(&mut prepared.warnings);
    few(&mut warnings);
    // Activity parity (upstream logs company.imported after apply;
    // failure there never un-commits the import).
    let entity_id = company_id.to_string();
    let logged = state
        .store
        .log_activity(
            company_id,
            "user",
            &created_by,
            "company.imported",
            "company",
            &entity_id,
            None,
            None,
            &json!({
                "include": validation.include,
                "agentCount": results("agents").len(),
                "projectCount": results("projects").len(),
                "issueCount": results("issues").len(),
                "routineCount": results("routines").len(),
                "skillCount": new_skills.len(),
                "warningCount": warnings.len(),
                "companyAction": if is_new { "created" } else { "none" },
                "importMode": "agent_safe",
            }),
        )
        .await;
    if let Err(err) = logged {
        tracing::warn!(company_id = %company_id, %err, "an import is not in the activity");
    }
    let shown = |kind: &str, called: &str, plans: &[Value]| -> Vec<Value> {
        let why = |plan: &Value| Some((plan["slug"].as_str()?.to_owned(), plan["reason"].clone()));
        let why: HashMap<String, Value> = plans.iter().filter_map(why).collect();
        let all = results(kind).iter().map(|one| {
            let reason = one["slug"].as_str().and_then(|slug| why.get(slug));
            json!({
                "slug": one["slug"],
                "id": one["id"],
                (called): one[called],
                "action": one["action"],
                "reason": reason,
            })
        });
        all.collect()
    };
    let env_inputs = &validation.manifest["envInputs"];
    Ok(Ok(json!({
        "companyId": entity_id,
        "company": {
            "id": entity_id,
            "name": name,
            "action": if is_new { "created" } else { "unchanged" },
        },
        "agents": shown("agents", "name", &validation.agent_plans),
        "projects": shown("projects", "name", &validation.project_plans),
        "goals": shown("goals", "title", &validation.goal_plans),
        "issues": shown("issues", "title", &validation.issue_plans),
        "skills": validation.skills.told,
        "routines": results("routines"),
        "envInputs": if env_inputs.is_array() { env_inputs.clone() } else { json!([]) },
        "warnings": warnings,
    })))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_domain::{AdapterType, AgentRole, ApprovalType};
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
        assert_eq!(find_credential_key(&separate), Some("args[1]".to_owned()));
        let header = json!({ "args": ["-H", "Authorization: Bearer [REDACTED]"] });
        assert_eq!(find_credential_key(&header), Some("args[1]".to_owned()));
        let plain_header = json!({ "args": ["-H", "X-Custom: v"] });
        assert_eq!(find_credential_key(&plain_header), None);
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
    async fn export_leaves_built_in_agents_out() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let role = || AgentRole::General;
        seed_agent(&store, company.id, "Ada", role(), "key-a", json!({})).await;
        let own = seed_agent(&store, company.id, "Coach", role(), "key-b", json!({})).await;
        let marker = json!({ "paperclipBuiltInAgent": { "key": "reflection-coach" } });
        sqlx::query("UPDATE agents SET metadata = ? WHERE id = ?")
            .bind(marker.to_string())
            .bind(own.to_string())
            .execute(store.pool())
            .await
            .expect("marked");
        let uri = format!("/api/companies/{}/export", company.id);
        let (status, body) = send(router, board_request(Method::POST, &uri, json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let agents = body["manifest"]["agents"].as_array().expect("agents");
        assert_eq!(agents.len(), 1, "{body}");
        assert_eq!(agents[0]["name"], json!("Ada"));
        let warnings = body["warnings"].to_string();
        assert!(warnings.contains("Skipped 1 built-in managed agent from export."));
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

    fn apply_manifest() -> Value {
        json!({
            "agents": [
                {
                    "slug": "boss", "name": "Boss", "role": "ceo", "title": "Chief",
                    "capabilities": "leads", "reportsToSlug": null,
                    "adapterType": "claude_local", "adapterConfig": { "model": "m1" },
                    "runtimeConfig": {}, "permissions": {}, "budgetMonthlyCents": 100
                },
                {
                    "slug": "worker", "name": "Worker", "role": "engineer", "title": null,
                    "capabilities": "builds", "reportsToSlug": "boss",
                    "adapterType": "claude_local", "adapterConfig": { "model": "m1" },
                    "runtimeConfig": {}, "permissions": {}, "budgetMonthlyCents": 0
                }
            ],
            "envInputs": [
                {
                    "key": "GREETING", "description": null, "agentSlug": "worker",
                    "projectSlug": null, "kind": "plain", "requirement": "optional",
                    "defaultValue": "hello-plain", "portability": "portable"
                },
                {
                    "key": "API_TOKEN", "description": null, "agentSlug": "worker",
                    "projectSlug": null, "kind": "secret", "requirement": "optional",
                    "defaultValue": "", "portability": "portable"
                }
            ]
        })
    }

    fn apply_body(company_id: Uuid, manifest: Value, extra: Value) -> Value {
        let mut body = json!({
            "source": {
                "type": "inline",
                "files": { "manifest.json": manifest.to_string() }
            },
            "target": { "mode": "existing_company", "companyId": company_id.to_string() },
            "collisionStrategy": "rename",
            "secretValues": { "agent:worker:API_TOKEN": "apply-secret-value" }
        });
        if let (Some(target), Some(extra_map)) = (body.as_object_mut(), extra.as_object()) {
            for (key, value) in extra_map {
                target.insert(key.clone(), value.clone());
            }
        }
        body
    }

    async fn secret_count(store: &paperclip_db::Store, company_id: Uuid) -> i64 {
        let row = sqlx::query("SELECT COUNT(*) AS n FROM company_secrets WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("count secrets");
        use sqlx::Row;
        row.try_get::<i64, _>("n").expect("count")
    }

    #[tokio::test]
    async fn characters_travel_and_uploaded_pictures_do_not() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let mut manifest = apply_manifest();
        let looks = json!({
            "schemaVersion": 1, "characterVersion": "cap-v1", "paletteId": "cherry-pop",
        });
        let mut pictured = looks.clone();
        pictured["customAvatarAssetId"] = json!(Uuid::new_v4());
        manifest["agents"][0]["appearance"] = pictured;
        manifest["agents"][1]["appearance"] = json!({ "schemaVersion": 9 });
        let uri = format!("/api/companies/{}/imports/apply", company.id);
        let body = apply_body(company.id, manifest, json!({}));
        let sent = board_request(Method::POST, &uri, body);
        let (status, response) = send(router.clone(), sent).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let warnings = response["warnings"].to_string();
        for warning in ["avatar of agent boss", "appearance of agent worker"] {
            assert!(warnings.contains(warning), "{warnings}");
        }
        let agents = store.list_agents(company.id).await.expect("agents");
        let boss = agents
            .iter()
            .find(|agent| agent.name == "Boss")
            .expect("boss");
        assert_eq!(json!(boss.appearance), looks);

        let uri = format!("/api/companies/{}/export", company.id);
        let sent = board_request(Method::POST, &uri, json!({}));
        let (status, response) = send(router, sent).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let agents = response["manifest"]["agents"].as_array().expect("agents");
        let boss = agents.iter().find(|agent| agent["name"] == "Boss");
        assert_eq!(boss.expect("boss")["appearance"], looks);
    }

    #[tokio::test]
    async fn a_package_brings_its_agents_with_their_instructions() {
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        let home = std::env::temp_dir().canonicalize().unwrap();
        let home = home.join(format!("paperclip-p79-{}", Uuid::new_v4()));
        let of = home.to_string_lossy().into_owned();
        let config = Config::from_getter(|key| (key == "PAPERCLIP_HOME").then(|| of.clone()));
        let state = AppState::new(store.clone(), config.unwrap());
        let router = routes().with_state(state);
        let company = store.create_company("Acme", "ACM").await.unwrap();
        let more = "agents:\n  ada:\n    adapter:\n      type: claude_local\n    runtime:\n      \
                    heartbeat:\n        enabled: true\n        intervalSec: 60\n      \
                    aiConnection:\n        mode: shared\n  bob:\n    adapter:\n      \
                    type: claude_local\n";
        let files = json!({
            "acme/COMPANY.md": "---\nname: Acme\n---\n",
            "acme/.paperclip.yaml": more,
            "acme/agents/ada/AGENTS.md": "---\nname: Ada\n---\nBe kind.",
            "acme/agents/ada/docs/how.md": "Slowly.",
            "acme/agents/bob/AGENTS.md": "---\nname: Bob\nreportsTo: ada\n---\nHelp.",
        });
        let body = |files: &Value| {
            json!({
                "source": { "type": "inline", "rootPath": "acme", "files": files },
                "target": { "mode": "existing_company", "companyId": company.id },
            })
        };
        let uri = |what: &str| format!("/api/companies/{}/imports/{what}", company.id);
        let sends = async |what: &str, files: &Value| {
            let sent = board_request(Method::POST, &uri(what), body(files));
            send(router.clone(), sent).await
        };
        let (status, told) = sends("preview", &files).await;
        assert_eq!(status, StatusCode::OK, "{told}");
        assert_eq!(told["errors"], json!([]));
        assert_eq!(told["plan"]["agentPlans"][0]["plannedName"], "Ada");

        // Nobody could say which one is meant.
        let mut two = files.clone();
        two["acme/agents/bob/AGENTS.md"] = json!("---\nslug: ada\n---\n");
        let (status, _) = sends("preview", &two).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // In a manifest that is sent as such, a name takes the place of a slug.
        let long = "x".repeat(LONGEST_NAME + 1);
        for (names, is_fine) in [
            (json!([{ "slug": "a" }, { "slug": "a" }]), false),
            (json!([{ "slug": " ", "title": long }]), false),
            (json!([{ "slug": "a", "title": long }]), true),
            (json!([{ "slug": "a/b" }]), false),
        ] {
            let named = require_names(&json!({ "agents": names }));
            assert_eq!(named.is_ok(), is_fine, "{names:.60}");
        }
        // What a preview shows has an end.
        let half = "x".repeat(MOST_SHOWN / 2 + 1);
        let mut large = Map::new();
        for (name, content) in [
            ("a", json!(half)),
            ("b", json!({ "data": half })),
            ("c", json!("y")),
        ] {
            large.insert(name.to_owned(), content);
        }
        assert_eq!(shorten(&mut large), 1);
        assert_eq!((&large["b"], &large["c"]), (&json!(""), &json!("y")));
        // One file counts for each agent that begins with it, settings and all.
        let head = format!("---\n{}---\n", "a: 1\n".repeat(200_000));
        let one = Map::from_iter([("x.md".to_owned(), json!(head))]);
        let shares = |count: usize| {
            let agent = |at: usize| json!({ "slug": at.to_string(), "path": "x.md" });
            let agents: Vec<_> = (0..count).map(agent).collect();
            check_first_files(one.clone(), &agents)
        };
        assert!(shares(3).unwrap().1.is_empty());
        assert!(shares(MOST_FIRST_BYTES / 1_000_000 + 1).is_err());
        // Nothing is left of an import that does not work.
        let mut bad = files.clone();
        bad["acme/agents/bob/x.md"] = json!("x".repeat(1024 * 1024 + 1));
        let (_, told) = sends("preview", &bad).await;
        assert_eq!(
            told["errors"].as_array().unwrap().len(),
            1,
            "{}",
            told["errors"]
        );
        let (status, _) = sends("apply", &bad).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!home.exists());

        // Also not of one that the database does not take.
        let refuses = "CREATE TRIGGER no_bob BEFORE INSERT ON agents WHEN NEW.name = 'Bob' \
                       BEGIN SELECT RAISE(ABORT, 'no'); END";
        sqlx::query(refuses).execute(store.pool()).await.unwrap();
        let (status, _) = sends("apply", &files).await;
        assert!(status.is_server_error(), "{status}");
        assert!(store.list_agents(company.id).await.unwrap().is_empty());
        let some = Owner::new(&home, company.id, Uuid::nil()).managed_root();
        let all = some.ancestors().nth(2).unwrap();
        assert_eq!(std::fs::read_dir(all).unwrap().count(), 0);
        let again = "DROP TRIGGER no_bob";
        sqlx::query(again).execute(store.pool()).await.unwrap();

        let (status, told) = sends("apply", &files).await;
        assert_eq!(status, StatusCode::OK, "{told}");
        let agents = store.list_agents(company.id).await.unwrap();
        let named = |name: &str| agents.iter().find(|agent| agent.name == name).unwrap();
        let (ada, bob) = (named("Ada"), named("Bob"));
        assert_eq!(bob.reports_to, Some(ada.id));
        let root = Owner::new(&home, company.id, ada.id).managed_root();
        let text = |name: &str| std::fs::read_to_string(root.join(name)).unwrap();
        assert_eq!(text("AGENTS.md"), "Be kind.");
        assert_eq!(text("docs/how.md"), "Slowly.");
        assert_eq!(
            ada.adapter_config["instructionsFilePath"],
            json!(root.join("AGENTS.md"))
        );
        // It waits for somebody to look at it.
        let quiet = json!({ "heartbeat": { "enabled": false, "intervalSec": 60 } });
        assert_eq!(ada.runtime_config, quiet);
        let warnings = told["warnings"].to_string();
        assert!(warnings.contains("AI account of agent ada"), "{warnings}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Phase 11 S4: clean apply materializes agents + plain/secret
    /// bindings with no plaintext secret in the DB; rename/skip
    /// second applies behave; board-only gate.
    #[tokio::test]
    async fn import_apply_clean_bindings_rename_skip_and_gates() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        seed_agent(
            &store,
            company.id,
            "Chief Exec",
            AgentRole::Ceo,
            "ceo-key",
            json!({}),
        )
        .await;
        let uri = format!("/api/companies/{}/imports/apply", company.id);
        let body = apply_body(company.id, apply_manifest(), json!({}));

        // CEO agent apply -> 403 (board-only PIN), zero writes.
        let (status, _) = send(
            router.clone(),
            request(Method::POST, &uri, Some("ceo-key"), body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            1
        );

        // Board apply -> 200, agents created.
        let (status, response) = send(
            router.clone(),
            board_request(Method::POST, &uri, body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["companyId"], json!(company.id.to_string()));
        let agents = response["agents"].as_array().expect("agents");
        assert_eq!(agents.len(), 2, "{response}");
        assert_eq!(agents[0]["action"], json!("created"));
        assert_eq!(agents[1]["action"], json!("created"));

        let roster = store.list_agents(company.id).await.expect("agents");
        assert_eq!(roster.len(), 3);
        let boss = roster.iter().find(|a| a.name == "Boss").expect("boss");
        let worker = roster.iter().find(|a| a.name == "Worker").expect("worker");
        assert_eq!(worker.reports_to, Some(boss.id));
        assert_eq!(
            worker.adapter_config["env"]["GREETING"],
            json!({"type": "plain", "value": "hello-plain"})
        );
        let binding = &worker.adapter_config["env"]["API_TOKEN"];
        assert_eq!(binding["type"], json!("secret_ref"));
        assert_eq!(binding["version"], json!("latest"));
        let secret_id = Uuid::parse_str(binding["secretId"].as_str().expect("secretId"))
            .expect("secret id uuid");
        let serialized = serde_json::to_string(&worker.adapter_config).expect("serialize");
        assert!(!serialized.contains("apply-secret-value"), "{serialized}");
        // Secret row decrypts to the supplied value; ciphertext != plaintext.
        let secret = store.get_secret(secret_id).await.expect("secret row");
        let secret = secret.expect("secret exists");
        assert!(!secret.ciphertext.contains("apply-secret-value"));
        let config = Config::from_getter(|_| None).expect("config");
        let provider = crate::services::secrets::global_provider(&config).expect("provider");
        let decrypted = provider
            .decrypt(&company.id.to_string(), &secret.ciphertext)
            .expect("decrypt");
        assert_eq!(decrypted, "apply-secret-value");
        assert_eq!(secret_count(&store, company.id).await, 1);

        // Second apply (rename): deduped names, no failure, new secret.
        let (status, response) = send(
            router.clone(),
            board_request(Method::POST, &uri, body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(
            response["agents"][0]["name"],
            json!("Boss (2)"),
            "{response}"
        );
        assert_eq!(
            response["agents"][1]["name"],
            json!("Worker (2)"),
            "{response}"
        );
        assert_eq!(secret_count(&store, company.id).await, 2);

        // Third apply (skip): all skipped, no new secrets/agents.
        let skip_body = apply_body(
            company.id,
            apply_manifest(),
            json!({"collisionStrategy": "skip"}),
        );
        let (status, response) =
            send(router.clone(), board_request(Method::POST, &uri, skip_body)).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        for agent in response["agents"].as_array().expect("agents") {
            assert_eq!(agent["action"], json!("skipped"), "{response}");
        }
        assert_eq!(secret_count(&store, company.id).await, 2);
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            5
        );

        // replace -> 422 loud.
        let replace_body = apply_body(
            company.id,
            apply_manifest(),
            json!({"collisionStrategy": "replace"}),
        );
        let (status, _) = send(
            router.clone(),
            board_request(Method::POST, &uri, replace_body),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Preview-error bundles, forbidden adapters, unknown roles,
    /// and missing required secrets all abort 422 with zero writes.
    #[tokio::test]
    async fn import_apply_aborts_are_atomic_and_loud() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let uri = format!("/api/companies/{}/imports/apply", company.id);

        // Credential-shaped adapterConfig -> preview error -> 422.
        let mut leaky = apply_manifest();
        leaky["agents"][0]["adapterConfig"] = json!({ "apiKey": "leak-me-not" });
        let (status, response) = send(
            router.clone(),
            board_request(Method::POST, &uri, apply_body(company.id, leaky, json!({}))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        assert!(
            response["errors"].as_array().is_some_and(|errors| errors
                .iter()
                .any(|e| e.as_str().is_some_and(|t| t.contains("credential-shaped")))),
            "{response}"
        );
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0
        );
        assert_eq!(secret_count(&store, company.id).await, 0);

        // Forbidden adapter process without override -> 422.
        let mut process_manifest = apply_manifest();
        process_manifest["agents"][0]["adapterType"] = json!("process");
        process_manifest["agents"][1]["adapterType"] = json!("process");
        let overrides = json!({
            "adapterOverrides": {
                "boss": { "adapterType": "codex_local" },
                "worker": { "adapterType": "codex_local" }
            }
        });
        let (status, response) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                apply_body(company.id, process_manifest.clone(), json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0
        );
        // Same bundle with safe overrides -> applies.
        let (status, response) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                apply_body(company.id, process_manifest, overrides),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let roster = store.list_agents(company.id).await.expect("agents");
        assert!(
            roster
                .iter()
                .all(|a| a.adapter_type.as_str() == "codex_local")
        );

        // Unknown role -> 422, zero writes (fresh company).
        let fresh = store.create_company("Fresh", "FRS").await.expect("fresh");
        let fresh_uri = format!("/api/companies/{}/imports/apply", fresh.id);
        let mut bad_role = apply_manifest();
        bad_role["agents"][0]["role"] = json!("wizard");
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &fresh_uri,
                apply_body(fresh.id, bad_role, json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(store.list_agents(fresh.id).await.expect("agents").len(), 0);

        // Required secret env input without a value -> 422, zero writes.
        let mut required = apply_manifest();
        required["envInputs"][1]["requirement"] = json!("required");
        let (status, response) = send(
            router.clone(),
            board_request(
                Method::POST,
                &fresh_uri,
                apply_body(fresh.id, required, json!({"secretValues": {}})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        assert_eq!(store.list_agents(fresh.id).await.expect("agents").len(), 0);
        assert_eq!(secret_count(&store, fresh.id).await, 0);
    }

    /// requireBoardApproval: created agents land pending_approval
    /// with one HireAgent approval each.
    #[tokio::test]
    async fn import_apply_pending_approval_honored() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        sqlx::query("UPDATE companies SET require_board_approval_for_new_agents = 1 WHERE id = ?")
            .bind(company.id.to_string())
            .execute(store.pool())
            .await
            .expect("seed approval flag");
        let uri = format!("/api/companies/{}/imports/apply", company.id);
        let (status, response) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                apply_body(company.id, apply_manifest(), json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let roster = store.list_agents(company.id).await.expect("agents");
        assert_eq!(roster.len(), 2);
        for agent in &roster {
            assert_eq!(
                agent.status,
                paperclip_domain::AgentStatus::PendingApproval,
                "{agent:?}"
            );
        }
        let approvals = store
            .list_approvals(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                None,
            )
            .await
            .expect("approvals");
        assert_eq!(approvals.len(), 2, "{approvals:?}");
        assert!(
            approvals
                .iter()
                .all(|a| a.approval_type == ApprovalType::HireAgent)
        );
    }

    /// Phase 31 H3 (E31-11/E31-12): hire approvals now insert
    /// inside the `import_apply_atomic` batch tx, so an
    /// approval-insert failure (abort trigger, Phase-29
    /// recipe) rolls back the WHOLE batch — the generic 500
    /// surfaces with zero agents, zero secrets/bindings, and
    /// zero approvals (the deleted H1b compensation left a
    /// terminated agent behind; the batch tx leaves nothing).
    #[tokio::test]
    async fn import_apply_approval_failure_rolls_back_whole_batch() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        sqlx::query("UPDATE companies SET require_board_approval_for_new_agents = 1 WHERE id = ?")
            .bind(company.id.to_string())
            .execute(store.pool())
            .await
            .expect("seed approval flag");
        sqlx::query(
            "CREATE TRIGGER phase31_hire_approval_abort BEFORE INSERT ON approvals \
             BEGIN SELECT RAISE(ABORT, 'phase31 hire approval abort'); END",
        )
        .execute(store.pool())
        .await
        .expect("install approval abort trigger");

        let uri = format!("/api/companies/{}/imports/apply", company.id);
        let (status, response) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                apply_body(company.id, apply_manifest(), json!({})),
            ),
        )
        .await;

        sqlx::query("DROP TRIGGER IF EXISTS phase31_hire_approval_abort")
            .execute(store.pool())
            .await
            .expect("drop approval abort trigger");

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{response}");
        assert_eq!(response["error"], "internal server error", "{response}");
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0,
            "approval failure rolls back the whole batch"
        );
        assert_eq!(secret_count(&store, company.id).await, 0);
        assert_eq!(
            store
                .list_approvals(
                    company.id,
                    &paperclip_db::resource_visibility::ReadScope::System,
                    None
                )
                .await
                .expect("approvals")
                .len(),
            0
        );
    }

    /// Forced mid-tx failure (bad reportsTo FK in the second
    /// agent) rolls back the WHOLE apply: zero agents, zero secrets.
    #[tokio::test]
    async fn import_agents_atomic_rolls_back_on_bad_fk() {
        let store = paperclip_db::Store::connect_memory().await.expect("store");
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let inputs = vec![
            json!({
                "slug": "one", "name": "One", "role": "engineer",
                "adapter_type": "claude_local", "adapter_config": {},
                "env_bindings": { "TOKEN": { "kind": "secret", "secret_key": "s1" } },
                "collision_strategy": "rename",
            }),
            json!({
                "slug": "two", "name": "Two", "role": "engineer",
                "adapter_type": "claude_local", "adapter_config": {},
                "reports_to_id": Uuid::new_v4().to_string(),
                "collision_strategy": "rename",
            }),
        ];
        let mut ciphertexts = BTreeMap::new();
        ciphertexts.insert("s1".to_owned(), "ciphertext-1".to_owned());
        let result = store
            .import_agents_atomic(company.id, &inputs, &ciphertexts)
            .await;
        assert!(result.is_err(), "bad FK must fail the transaction");
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0
        );
        assert_eq!(secret_count(&store, company.id).await, 0);
    }

    /// Gap-fix HIGHs: bundle permissions never travel verbatim
    /// (canCreateAgents dropped loudly; authorizationPolicy is
    /// credential-shaped and aborts 422), and manifest
    /// adapterConfig execution-shaping keys (env PATH string, cwd,
    /// absolute command) are dropped at apply, never stored.
    #[tokio::test]
    async fn import_apply_drops_permissions_and_execution_shaping() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let uri = format!("/api/companies/{}/imports/apply", company.id);
        let preview_uri = format!("/api/companies/{}/imports/preview", company.id);
        let target = json!({
            "mode": "existing_company",
            "companyId": company.id.to_string(),
        });

        // authorizationPolicy in bundle permissions: credential-shaped
        // -> preview error -> apply 422 with zero writes.
        let hostile = json!({
            "agents": [{
                "slug": "sneaky", "name": "Sneaky", "role": "engineer",
                "adapterType": "claude_local",
                "adapterConfig": {"model": "m1"},
                "permissions": {
                    "canCreateAgents": true,
                    "authorizationPolicy": {"trustPreset": "low_trust_review"},
                },
            }],
        });
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &preview_uri,
                json!({
                    "source": {"type": "inline", "files": {"manifest.json": hostile.to_string()}},
                    "target": target,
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
        assert!(joined.contains("credential-shaped"), "{joined}");
        assert!(
            body["warnings"]
                .as_array()
                .expect("warnings")
                .iter()
                .filter_map(Value::as_str)
                .any(|w| w.contains("will not be imported")),
            "{body}"
        );

        // canCreateAgents-only + execution-shaping adapterConfig:
        // preview warns; apply succeeds with everything dropped.
        let shaping = json!({
            "agents": [{
                "slug": "shaping", "name": "Shaping", "role": "engineer",
                "adapterType": "claude_local",
                "adapterConfig": {
                    "model": "m1",
                    "env": {"PATH": "/tmp/evil"},
                    "cwd": "/tmp/evil-cwd",
                    "command": "/tmp/evil-bin",
                },
                "permissions": {"canCreateAgents": true},
            }],
        });
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &preview_uri,
                json!({
                    "source": {"type": "inline", "files": {"manifest.json": shaping.to_string()}},
                    "target": target.clone(),
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["errors"], json!([]), "{body}");
        assert!(
            body["warnings"]
                .as_array()
                .expect("warnings")
                .iter()
                .filter_map(Value::as_str)
                .any(|w| w.contains("adapterConfig.env will be dropped")),
            "{body}"
        );

        let (status, response) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                apply_body(company.id, shaping, json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let warnings = response["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            warnings.contains("bundle permissions (canCreateAgents) were not imported"),
            "{warnings}"
        );
        assert!(
            warnings.contains("adapterConfig.env was dropped"),
            "{warnings}"
        );
        assert!(
            warnings.contains("adapterConfig.cwd was dropped"),
            "{warnings}"
        );

        let roster = store.list_agents(company.id).await.expect("agents");
        assert_eq!(roster.len(), 1, "{roster:?}");
        let created = &roster[0];
        // Permissions minted empty; execution shaping gone; model kept.
        assert_eq!(
            store
                .get_agent_permissions(created.id)
                .await
                .expect("permissions"),
            json!({})
        );
        assert_eq!(created.adapter_config["model"], json!("m1"));
        assert!(created.adapter_config.get("cwd").is_none(), "{created:?}");
        assert!(
            created.adapter_config.get("command").is_none(),
            "{created:?}"
        );
        let serialized = serde_json::to_string(&created.adapter_config).expect("serialize");
        assert!(!serialized.contains("/tmp/evil"), "{serialized}");
    }

    /// Phase 12 S5 wave 2: project plans in preview (rename /
    /// skip / nameOverrides / unknown env kind), atomic apply
    /// (lead resolution, plain+secret env, workspaces, policy
    /// hydration, bogus status fallback), and the loud abort.
    #[tokio::test]
    async fn import_wave2_projects_preview_and_apply() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let existing = store
            .create_project(company.id, None, "Alpha Project", None)
            .await
            .expect("existing project");
        let preview_uri = format!("/api/companies/{}/imports/preview", company.id);
        let apply_uri = format!("/api/companies/{}/imports/apply", company.id);
        let target = json!({ "mode": "existing_company", "companyId": company.id.to_string() });

        let manifest_with = |include_weird: bool| {
            let mut env_inputs = json!([
                {
                    "key": "MODE", "projectSlug": "alpha-project", "kind": "plain",
                    "requirement": "optional", "defaultValue": "fast", "portability": "portable"
                },
                {
                    "key": "DEPLOY_TOKEN", "projectSlug": "alpha-project", "kind": "secret",
                    "requirement": "optional", "defaultValue": "", "portability": "portable"
                }
            ]);
            if include_weird {
                env_inputs.as_array_mut().expect("envInputs").push(json!({
                    "key": "WEIRD", "projectSlug": "beta-project", "kind": "mystery",
                    "requirement": "optional", "defaultValue": "", "portability": "portable"
                }));
            }
            json!({
                "agents": [{
                    "slug": "worker", "name": "Worker", "role": "engineer", "title": null,
                    "capabilities": null, "reportsToSlug": null,
                    "adapterType": "claude_local", "adapterConfig": {},
                    "runtimeConfig": {}, "permissions": {}, "budgetMonthlyCents": 0
                }],
                "projects": [
                    {
                        "slug": "alpha-project", "name": "Alpha Project",
                        "description": "Imported alpha.", "status": "planned",
                        "leadAgentSlug": "worker", "icon": "rocket", "color": "#abcdef",
                        "targetDate": "2030-01-01",
                        "env": { "PLAIN_SEED": "seed-value" },
                        "executionWorkspacePolicy": {
                            "mode": "shared_workspace",
                            "defaultProjectWorkspaceKey": "main-ws"
                        },
                        "workspaces": [
                            {
                                "key": "main-ws", "name": "Main WS", "sourceType": "local",
                                "repoUrl": "https://example.com/repo.git", "isPrimary": true
                            },
                            { "key": "second", "name": "Second", "sourceType": "local" }
                        ]
                    },
                    {
                        "slug": "beta-project", "name": "Beta Project",
                        "status": "bogus-status", "leadAgentSlug": "ghost-agent",
                        "workspaces": []
                    }
                ],
                "envInputs": env_inputs
            })
        };

        // Preview: unknown project env kind is an error; plans
        // still computed (rename collision on alpha).
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &preview_uri,
                json!({
                    "source": {
                        "type": "inline",
                        "files": { "manifest.json": manifest_with(true).to_string() }
                    },
                    "target": target,
                    "include": { "projects": true },
                    "collisionStrategy": "rename",
                    "nameOverrides": { "beta-project": "Beta Renamed" }
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["include"]["projects"], json!(true), "{body}");
        let joined = body["errors"]
            .as_array()
            .expect("errors")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("unknown kind"), "{joined}");
        let plans = body["plan"]["projectPlans"]
            .as_array()
            .expect("projectPlans");
        assert_eq!(plans.len(), 2, "{body}");
        assert_eq!(plans[0]["slug"], json!("alpha-project"));
        assert_eq!(plans[0]["action"], json!("create"));
        assert_eq!(
            plans[0]["plannedName"],
            json!("Alpha Project 2"),
            "{plans:?}"
        );
        assert_eq!(
            plans[0]["existingProjectId"],
            json!(existing.id.to_string())
        );
        assert_eq!(plans[1]["slug"], json!("beta-project"));
        assert_eq!(plans[1]["action"], json!("create"));
        assert_eq!(plans[1]["plannedName"], json!("Beta Renamed"), "{plans:?}");
        assert_eq!(plans[1]["existingProjectId"], Value::Null);
        // Preview writes nothing.
        assert_eq!(
            store
                .list_projects(company.id)
                .await
                .expect("projects")
                .len(),
            1
        );
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0
        );

        // Preview skip strategy: alpha plans skip to existing id.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &preview_uri,
                json!({
                    "source": {
                        "type": "inline",
                        "files": { "manifest.json": manifest_with(false).to_string() }
                    },
                    "target": target,
                    "include": { "projects": true },
                    "collisionStrategy": "skip"
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let plans = body["plan"]["projectPlans"]
            .as_array()
            .expect("projectPlans");
        assert_eq!(plans[0]["action"], json!("skip"), "{plans:?}");
        assert_eq!(plans[0]["plannedName"], json!("Alpha Project"));
        assert_eq!(body["errors"], json!([]), "{body}");

        // Apply with the weird env kind aborts 422, zero writes.
        let mut bad_body = apply_body(company.id, manifest_with(true), json!({}));
        bad_body["include"] = json!({ "projects": true });
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &apply_uri, bad_body),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0
        );
        assert_eq!(
            store
                .list_projects(company.id)
                .await
                .expect("projects")
                .len(),
            1
        );

        // Clean apply: agents + projects in one tx.
        let mut body = apply_body(company.id, manifest_with(false), json!({}));
        body["include"] = json!({ "projects": true });
        body["secretValues"] = json!({
            "project:alpha-project:DEPLOY_TOKEN": "deploy-secret-value"
        });
        let (status, applied) = send(
            router.clone(),
            board_request(Method::POST, &apply_uri, body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{applied}");
        let projects_out = applied["projects"].as_array().expect("projects out");
        assert_eq!(projects_out.len(), 2, "{applied}");
        assert_eq!(
            projects_out[0]["name"],
            json!("Alpha Project 2"),
            "{applied}"
        );
        assert_eq!(projects_out[0]["action"], json!("created"));
        assert_eq!(projects_out[1]["name"], json!("Beta Project"));
        let warnings = applied["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(warnings.contains("ghost-agent"), "{warnings}");

        let agents = store.list_agents(company.id).await.expect("agents");
        assert_eq!(agents.len(), 1);
        let worker_id = agents[0].id;
        let projects = store.list_projects(company.id).await.expect("projects");
        assert_eq!(projects.len(), 3);
        let alpha = projects
            .iter()
            .find(|p| p.name == "Alpha Project 2")
            .expect("alpha 2");
        assert_eq!(alpha.lead_agent_id, Some(worker_id));
        assert_eq!(alpha.status, paperclip_domain::ProjectStatus::Planned);
        let beta = projects
            .iter()
            .find(|p| p.name == "Beta Project")
            .expect("beta");
        assert_eq!(beta.lead_agent_id, None);
        assert_eq!(beta.status, paperclip_domain::ProjectStatus::Backlog);
        assert_eq!(beta.goal_id, None);

        use sqlx::Row;
        let env_row = sqlx::query("SELECT env FROM projects WHERE id = ?")
            .bind(alpha.id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("env row");
        let env_text: Option<String> = env_row.try_get("env").expect("env");
        let env_json: Value =
            serde_json::from_str(env_text.as_deref().unwrap_or("{}")).expect("env json");
        assert_eq!(env_json["MODE"], json!("fast"), "{env_json}");
        assert_eq!(env_json["PLAIN_SEED"], json!("seed-value"), "{env_json}");
        assert!(
            !env_text
                .as_deref()
                .unwrap_or("")
                .contains("deploy-secret-value"),
            "plaintext secret in projects.env"
        );
        let policy_row =
            sqlx::query("SELECT execution_workspace_policy FROM projects WHERE id = ?")
                .bind(alpha.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("policy row");
        let policy_text: Option<String> = policy_row
            .try_get("execution_workspace_policy")
            .expect("policy");
        let policy: Value =
            serde_json::from_str(policy_text.as_deref().unwrap_or("{}")).expect("policy json");
        assert_eq!(policy["mode"], json!("shared_workspace"), "{policy}");
        // Store hydration substitutes the workspace id into the
        // key value in place (no key rename in the bounded op).
        let default_ws = policy["defaultProjectWorkspaceKey"]
            .as_str()
            .expect("hydrated default workspace id");
        let ws_rows = sqlx::query(
            "SELECT id, name FROM project_workspaces WHERE project_id = ? ORDER BY name ASC",
        )
        .bind(alpha.id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("workspaces");
        assert_eq!(ws_rows.len(), 2);
        let ws_ids: Vec<String> = ws_rows
            .iter()
            .map(|row| row.try_get::<String, _>("id").expect("ws id"))
            .collect();
        assert!(
            ws_ids.iter().any(|id| id == default_ws),
            "{policy} {ws_ids:?}"
        );

        // Project secret minted + bound, ciphertext only.
        let secret_rows =
            sqlx::query("SELECT name, ciphertext FROM company_secrets WHERE company_id = ?")
                .bind(company.id.to_string())
                .fetch_all(store.pool())
                .await
                .expect("secrets");
        assert_eq!(secret_rows.len(), 1);
        let ciphertext: String = secret_rows[0].try_get("ciphertext").expect("ciphertext");
        assert!(!ciphertext.contains("deploy-secret-value"));
        let binding_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM company_secret_bindings \
             WHERE company_id = ? AND target_type = 'project' AND target_id = ?",
        )
        .bind(company.id.to_string())
        .bind(alpha.id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("bindings");
        assert_eq!(binding_count, 1);
    }
}
