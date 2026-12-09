//! Company skill-policy validation + evaluation (Phase 11 contract
//! S6.2): pure port of upstream `validators/skill-policy.ts`
//! (document/resource schemas, locator safety + normalization) and
//! the evaluation half of `company-skill-policy.ts`
//! (`subjectMatches`/`resourceMatches`/`evaluate`, priority+id
//! tiebreak).
//!
//! Recorded divergences (contract S6.2):
//! - NO legacy-grant fallback: upstream falls back to
//!   `principalPermissionGrants` (`skills:create` /
//!   `skills:suggest-changes`) under a deny default; Rust has no
//!   grants table, so that branch is unreachable and omitted.
//! - Locator normalization is hand-rolled (zero new deps): the
//!   repo-style https canonicalization matches upstream exactly;
//!   non-repo-style URLs pass through trimmed instead of via
//!   `URL.toString()` serialization. Both rule and resource sides
//!   normalize identically, so deny matching is unaffected.
//! - This module is store/evaluate only: NO gate wiring into any
//!   skill mutation (decision D7). Existing board-only delete
//!   gates are unchanged.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use uuid::Uuid;

/// The eight policy actions verbatim (upstream
/// `validators/skill-policy.ts:3-12`).
pub const SKILL_POLICY_ACTIONS: [&str; 8] = [
    "skills.create",
    "skills.import",
    "skills.install",
    "skills.edit",
    "skills.update",
    "skills.test",
    "skills.reset",
    "skills.remove",
];

/// Resource source types verbatim (`skill-policy.ts:14-21`).
pub const SKILL_POLICY_SOURCE_TYPES: [&str; 6] = [
    "workspace",
    "catalog",
    "git",
    "external_package",
    "generated",
    "unknown",
];

const MAX_SUBJECTS: usize = 500;
const MAX_RULES: usize = 1_000;
const MAX_LOCATORS: usize = 500;
const MAX_LOCATOR_CHARS: usize = 2_048;
const MAX_STRING_CHARS: usize = 512;
const MAX_RULE_ID_CHARS: usize = 128;

// -- source locator safety + normalization ---------------------------

fn credential_param_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("authorization")
        || lower.contains("apikey")
        || lower.contains("api-key")
        || lower.contains("api_key")
}

/// Upstream `isSafeSourceLocator` (`skill-policy.ts:30-42`):
/// credentials in the authority, or credential query/fragment
/// parameters, make a locator unsafe. Non-URL strings are safe.
fn is_safe_source_locator(value: &str) -> bool {
    let Some(authority_and_rest) = value.split_once("://").map(|(_, rest)| rest) else {
        return true;
    };
    let authority = authority_and_rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if let Some(userinfo) = authority.split_once('@').map(|(user, _)| user)
        && userinfo.contains(':')
    {
        return false;
    }
    if let Some(query) = authority_and_rest.split(['?', '#']).nth(1) {
        let query = query.split('#').next().unwrap_or_default();
        // Fragment-only input also lands here when no '?' segment
        // exists; both shapes get the same key check upstream.
        for pair in query.split(['&', ';']) {
            let key = pair.split('=').next().unwrap_or_default();
            if !key.is_empty() && credential_param_key(key) {
                return false;
            }
        }
    }
    true
}

/// Upstream `normalizeSkillPolicySourceLocator`
/// (`skill-policy.ts:48-70`): repo-style https URLs canonicalize
/// to lowercased host (www.github.com -> github.com), lowercased
/// owner/repo, stripped `.git`. Everything else passes through
/// trimmed (see module divergence note).
pub fn normalize_source_locator(value: &str) -> String {
    let trimmed = value.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return trimmed.to_owned();
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, String::new()),
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('?')
        || authority.contains('#')
        || path.contains('?')
        || path.contains('#')
    {
        return trimmed.to_owned();
    }
    let host_raw = authority
        .split_once(':')
        .map(|(host, _port)| host)
        .unwrap_or(authority);
    let hostname = if host_raw.eq_ignore_ascii_case("www.github.com") {
        "github.com".to_owned()
    } else {
        host_raw.to_lowercase()
    };
    if hostname.ends_with(".githubusercontent.com") || hostname == "gist.github.com" {
        return trimmed.to_owned();
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() < 2 || path.to_lowercase().ends_with(".md") {
        return trimmed.to_owned();
    }
    let owner = segments[0].to_lowercase();
    let repo_lower = segments[1].to_lowercase();
    let repo = repo_lower
        .strip_suffix(".git")
        .unwrap_or(&repo_lower)
        .to_owned();
    let suffix = segments[2..].join("/");
    if suffix.is_empty() {
        format!("https://{hostname}/{owner}/{repo}")
    } else {
        format!("https://{hostname}/{owner}/{repo}/{suffix}")
    }
}

// -- validation ---------------------------------------------------------

fn strict_keys(map: &Map<String, Value>, allowed: &[&str], what: &str) -> Result<(), String> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{what} has unknown field \"{key}\""));
        }
    }
    Ok(())
}

fn as_object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{what} must be an object"))
}

fn int_in_range(value: Option<&Value>, field: &str, min: i64, max: i64) -> Result<i64, String> {
    let raw = value.ok_or_else(|| format!("field {field} is required"))?;
    let number = raw
        .as_i64()
        .or_else(|| raw.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
        .ok_or_else(|| format!("field {field} must be an integer"))?;
    if !(min..=max).contains(&number) {
        return Err(format!("field {field} must be between {min} and {max}"));
    }
    Ok(number)
}

fn trimmed_string(
    value: &Value,
    field: &str,
    min_chars: usize,
    max_chars: usize,
) -> Result<String, String> {
    let text = value
        .as_str()
        .ok_or_else(|| format!("field {field} must be a string"))?
        .trim()
        .to_owned();
    let chars = text.chars().count();
    if chars < min_chars || chars > max_chars {
        return Err(format!(
            "field {field} must be between {min_chars} and {max_chars} characters"
        ));
    }
    Ok(text)
}

fn is_guid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok()
}

/// `nonEmptyUniqueStrings` (`skill-policy.ts:27-28`): trimmed
/// strings, 1..=500 entries, unique after trimming.
fn unique_strings(value: &Value, field: &str) -> Result<Vec<String>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| format!("field {field} must be an array"))?;
    if items.is_empty() || items.len() > MAX_SUBJECTS {
        return Err(format!(
            "field {field} must contain between 1 and {MAX_SUBJECTS} entries"
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let text = trimmed_string(item, field, 1, MAX_STRING_CHARS)?;
        if !seen.insert(text.clone()) {
            return Err(format!("field {field} values must be unique"));
        }
        out.push(text);
    }
    Ok(out)
}

fn unique_guids(value: &Value, field: &str) -> Result<Vec<String>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| format!("field {field} must be an array"))?;
    if items.is_empty() || items.len() > MAX_SUBJECTS {
        return Err(format!(
            "field {field} must contain between 1 and {MAX_SUBJECTS} entries"
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| format!("field {field} entries must be strings"))?;
        if !is_guid(text) {
            return Err(format!("field {field} entries must be GUIDs"));
        }
        if !seen.insert(text.to_owned()) {
            return Err(format!("field {field} values must be unique"));
        }
        out.push(text.to_owned());
    }
    Ok(out)
}

/// `skillPolicySourceLocatorSchema` (`skill-policy.ts:72-74`):
/// trimmed 1..=2048, credential-safe, normalized.
fn locator_string(value: &Value, field: &str) -> Result<String, String> {
    let text = trimmed_string(value, field, 1, MAX_LOCATOR_CHARS)?;
    if !is_safe_source_locator(&text) {
        return Err(format!(
            "field {field} must not contain credentials or secret query or fragment parameters"
        ));
    }
    Ok(normalize_source_locator(&text))
}

fn effect_string(value: Option<&Value>, field: &str) -> Result<String, String> {
    let text = value
        .and_then(Value::as_str)
        .ok_or_else(|| format!("field {field} must be an effect"))?;
    if !matches!(text, "allow" | "deny") {
        return Err(format!("field {field} must be \"allow\" or \"deny\""));
    }
    Ok(text.to_owned())
}

fn validate_subject(value: &Value) -> Result<Value, String> {
    let map = as_object(value, "subject")?;
    let kind = map
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "subject.type is required".to_owned())?;
    match kind {
        "all_agents" => {
            strict_keys(map, &["type"], "subject")?;
            Ok(json!({ "type": "all_agents" }))
        }
        "agents" => {
            strict_keys(map, &["type", "agentIds"], "subject")?;
            let ids = map
                .get("agentIds")
                .ok_or_else(|| "subject.agentIds is required".to_owned())?;
            Ok(json!({
                "type": "agents",
                "agentIds": unique_guids(ids, "subject.agentIds")?,
            }))
        }
        "roles" => {
            strict_keys(map, &["type", "roles"], "subject")?;
            let roles = map
                .get("roles")
                .ok_or_else(|| "subject.roles is required".to_owned())?;
            Ok(json!({
                "type": "roles",
                "roles": unique_strings(roles, "subject.roles")?,
            }))
        }
        _ => Err(format!("subject.type \"{kind}\" is not supported")),
    }
}

fn validate_resources(value: &Value) -> Result<Value, String> {
    let map = as_object(value, "resources")?;
    strict_keys(
        map,
        &["skillIds", "skillKeys", "sourceTypes", "sourceLocators"],
        "resources",
    )?;
    if map.is_empty() {
        return Err("resources must select at least one dimension".to_owned());
    }
    let mut out = Map::new();
    if let Some(ids) = map.get("skillIds") {
        out.insert(
            "skillIds".to_owned(),
            json!(unique_guids(ids, "resources.skillIds")?),
        );
    }
    if let Some(keys) = map.get("skillKeys") {
        out.insert(
            "skillKeys".to_owned(),
            json!(unique_strings(keys, "resources.skillKeys")?),
        );
    }
    if let Some(types) = map.get("sourceTypes") {
        let items = types
            .as_array()
            .ok_or_else(|| "field resources.sourceTypes must be an array".to_owned())?;
        if items.is_empty() {
            return Err("field resources.sourceTypes must not be empty".to_owned());
        }
        let mut seen = HashSet::new();
        let mut normalized = Vec::with_capacity(items.len());
        for item in items {
            let text = item
                .as_str()
                .ok_or_else(|| "field resources.sourceTypes entries must be strings".to_owned())?;
            if !SKILL_POLICY_SOURCE_TYPES.contains(&text) {
                return Err(format!(
                    "field resources.sourceTypes entry \"{text}\" is not supported"
                ));
            }
            if !seen.insert(text.to_owned()) {
                return Err("field resources.sourceTypes values must be unique".to_owned());
            }
            normalized.push(text.to_owned());
        }
        out.insert("sourceTypes".to_owned(), json!(normalized));
    }
    if let Some(locators) = map.get("sourceLocators") {
        let items = locators
            .as_array()
            .ok_or_else(|| "field resources.sourceLocators must be an array".to_owned())?;
        if items.is_empty() || items.len() > MAX_LOCATORS {
            return Err(format!(
                "field resources.sourceLocators must contain between 1 and {MAX_LOCATORS} entries"
            ));
        }
        let mut seen = HashSet::new();
        let mut normalized = Vec::with_capacity(items.len());
        for item in items {
            let text = locator_string(item, "resources.sourceLocators")?;
            if !seen.insert(text.clone()) {
                return Err("field resources.sourceLocators values must be unique".to_owned());
            }
            normalized.push(text);
        }
        out.insert("sourceLocators".to_owned(), json!(normalized));
    }
    Ok(Value::Object(out))
}

fn validate_rule(value: &Value) -> Result<Value, String> {
    let map = as_object(value, "rule")?;
    strict_keys(
        map,
        &[
            "id",
            "priority",
            "effect",
            "subject",
            "actions",
            "resources",
        ],
        "rule",
    )?;
    let id_raw = map
        .get("id")
        .ok_or_else(|| "rule.id is required".to_owned())?;
    let id = trimmed_string(id_raw, "rule.id", 1, MAX_RULE_ID_CHARS)?;
    let id_ok = id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'));
    if !id_ok {
        return Err("field rule.id must match ^[a-zA-Z0-9][a-zA-Z0-9._:-]*$".to_owned());
    }
    let priority = int_in_range(map.get("priority"), "rule.priority", -1_000_000, 1_000_000)?;
    let effect = effect_string(map.get("effect"), "rule.effect")?;
    let subject_raw = map
        .get("subject")
        .ok_or_else(|| "rule.subject is required".to_owned())?;
    let subject = validate_subject(subject_raw)?;
    let actions_raw = map
        .get("actions")
        .ok_or_else(|| "rule.actions is required".to_owned())?;
    let action_items = actions_raw
        .as_array()
        .ok_or_else(|| "field rule.actions must be an array".to_owned())?;
    if action_items.is_empty() {
        return Err("field rule.actions must not be empty".to_owned());
    }
    let mut seen = HashSet::new();
    let mut actions = Vec::with_capacity(action_items.len());
    for item in action_items {
        let text = item
            .as_str()
            .ok_or_else(|| "field rule.actions entries must be strings".to_owned())?;
        if !SKILL_POLICY_ACTIONS.contains(&text) {
            return Err(format!(
                "field rule.actions entry \"{text}\" is not supported"
            ));
        }
        if !seen.insert(text.to_owned()) {
            return Err("field rule.actions values must be unique".to_owned());
        }
        actions.push(text.to_owned());
    }
    let mut out = Map::new();
    out.insert("id".to_owned(), json!(id));
    out.insert("priority".to_owned(), json!(priority));
    out.insert("effect".to_owned(), json!(effect));
    out.insert("subject".to_owned(), subject);
    out.insert("actions".to_owned(), json!(actions));
    if let Some(resources) = map.get("resources") {
        out.insert("resources".to_owned(), validate_resources(resources)?);
    }
    Ok(Value::Object(out))
}

/// Validate a policy document (`skillPolicyDocumentSchema`):
/// strict keys, `schemaVersion` literal 1, <=1000 rules with
/// unique ids. Returns the normalized document (locators
/// canonicalized, strings trimmed) to persist.
pub fn validate_document(doc: &Value) -> Result<Value, String> {
    let map = as_object(doc, "skill policy document")?;
    strict_keys(
        map,
        &["schemaVersion", "defaultEffect", "rules"],
        "document",
    )?;
    let version = map
        .get("schemaVersion")
        .and_then(Value::as_i64)
        .ok_or_else(|| "field schemaVersion must be 1".to_owned())?;
    if version != 1 {
        return Err("field schemaVersion must be 1".to_owned());
    }
    let default_effect = effect_string(map.get("defaultEffect"), "defaultEffect")?;
    let rules_raw = map
        .get("rules")
        .ok_or_else(|| "field rules is required".to_owned())?;
    let rule_items = rules_raw
        .as_array()
        .ok_or_else(|| "field rules must be an array".to_owned())?;
    if rule_items.len() > MAX_RULES {
        return Err(format!(
            "field rules must contain at most {MAX_RULES} entries"
        ));
    }
    let mut seen = HashSet::new();
    let mut rules = Vec::with_capacity(rule_items.len());
    for item in rule_items {
        let rule = validate_rule(item)?;
        let id = rule
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !seen.insert(id) {
            return Err("field rules ids must be unique".to_owned());
        }
        rules.push(rule);
    }
    Ok(json!({
        "schemaVersion": 1,
        "defaultEffect": default_effect,
        "rules": rules,
    }))
}

/// Validate a replace body (`replaceSkillPolicySchema`): the
/// document fields plus `expectedRevision` (nonnegative int).
/// Returns `(normalized_document, expected_revision)`.
pub fn validate_replace(body: &Value) -> Result<(Value, i64), String> {
    let map = as_object(body, "replace skill policy body")?;
    strict_keys(
        map,
        &[
            "schemaVersion",
            "defaultEffect",
            "rules",
            "expectedRevision",
        ],
        "replace body",
    )?;
    let expected = int_in_range(map.get("expectedRevision"), "expectedRevision", 0, i64::MAX)?;
    let mut doc_map = map.clone();
    doc_map.remove("expectedRevision");
    let document = validate_document(&Value::Object(doc_map))?;
    Ok((document, expected))
}

/// Validated evaluate input (`evaluateSkillPolicySchema`).
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluateInput {
    pub action: String,
    /// Normalized resource selectors (`{}` when absent).
    pub resource: Value,
    /// Named agent to evaluate (admin pin enforced by the route).
    pub principal_agent_id: Option<Uuid>,
}

/// Validate an evaluate body: strict keys, action enum, resource
/// strict keys with GUID/enum/locator checks, optional principal.
pub fn validate_evaluate(body: &Value) -> Result<EvaluateInput, String> {
    let map = as_object(body, "evaluate skill policy body")?;
    strict_keys(map, &["action", "resource", "principal"], "evaluate body")?;
    let action = map
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "field action is required".to_owned())?;
    if !SKILL_POLICY_ACTIONS.contains(&action) {
        return Err(format!("field action \"{action}\" is not supported"));
    }
    let mut resource = Map::new();
    if let Some(raw) = map.get("resource") {
        let rmap = as_object(raw, "resource")?;
        strict_keys(
            rmap,
            &["skillId", "skillKey", "sourceType", "sourceLocator"],
            "resource",
        )?;
        if let Some(skill_id) = rmap.get("skillId") {
            let text = skill_id
                .as_str()
                .ok_or_else(|| "field resource.skillId must be a string".to_owned())?;
            if !is_guid(text) {
                return Err("field resource.skillId must be a GUID".to_owned());
            }
            resource.insert("skillId".to_owned(), json!(text));
        }
        if let Some(skill_key) = rmap.get("skillKey") {
            resource.insert(
                "skillKey".to_owned(),
                json!(trimmed_string(
                    skill_key,
                    "resource.skillKey",
                    1,
                    MAX_STRING_CHARS
                )?),
            );
        }
        if let Some(source_type) = rmap.get("sourceType") {
            let text = source_type
                .as_str()
                .ok_or_else(|| "field resource.sourceType must be a string".to_owned())?;
            if !SKILL_POLICY_SOURCE_TYPES.contains(&text) {
                return Err(format!(
                    "field resource.sourceType \"{text}\" is not supported"
                ));
            }
            resource.insert("sourceType".to_owned(), json!(text));
        }
        if let Some(locator) = rmap.get("sourceLocator") {
            resource.insert(
                "sourceLocator".to_owned(),
                json!(locator_string(locator, "resource.sourceLocator")?),
            );
        }
    }
    let mut principal_agent_id = None;
    if let Some(principal) = map.get("principal") {
        let pmap = as_object(principal, "principal")?;
        strict_keys(pmap, &["agentId"], "principal")?;
        let text = pmap
            .get("agentId")
            .and_then(Value::as_str)
            .ok_or_else(|| "field principal.agentId is required".to_owned())?;
        if !is_guid(text) {
            return Err("field principal.agentId must be a GUID".to_owned());
        }
        principal_agent_id = Some(
            Uuid::parse_str(text)
                .map_err(|_| "field principal.agentId must be a GUID".to_owned())?,
        );
    }
    Ok(EvaluateInput {
        action: action.to_owned(),
        resource: Value::Object(resource),
        principal_agent_id,
    })
}

// -- evaluation -----------------------------------------------------------

/// Who a policy decision is about (upstream `SkillPolicyPrincipal`).
#[derive(Debug, Clone, PartialEq)]
pub struct SkillPolicyPrincipal {
    pub is_agent: bool,
    pub id: String,
    pub role: Option<String>,
}

impl SkillPolicyPrincipal {
    pub fn agent(id: impl Into<String>, role: Option<String>) -> Self {
        Self {
            is_agent: true,
            id: id.into(),
            role,
        }
    }

    pub fn board(id: impl Into<String>) -> Self {
        Self {
            is_agent: false,
            id: id.into(),
            role: Some("board".to_owned()),
        }
    }
}

fn normalize_role(role: Option<&str>) -> Option<String> {
    role.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.to_lowercase())
}

fn subject_matches(rule: &Value, principal: &SkillPolicyPrincipal) -> bool {
    let Some(subject) = rule.get("subject") else {
        return false;
    };
    match subject.get("type").and_then(Value::as_str) {
        Some("all_agents") => principal.is_agent,
        Some("agents") => {
            principal.is_agent
                && subject
                    .get("agentIds")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| {
                        ids.iter()
                            .any(|id| id.as_str() == Some(principal.id.as_str()))
                    })
        }
        Some("roles") => {
            let Some(role) = normalize_role(principal.role.as_deref()) else {
                return false;
            };
            subject
                .get("roles")
                .and_then(Value::as_array)
                .is_some_and(|roles| {
                    roles.iter().filter_map(Value::as_str).any(|candidate| {
                        normalize_role(Some(candidate)).as_deref() == Some(role.as_str())
                    })
                })
        }
        _ => false,
    }
}

fn string_list_contains(value: Option<&Value>, needle: &str) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(needle)))
}

fn resource_matches(rule: &Value, resource: &Value) -> bool {
    let Some(selector) = rule.get("resources") else {
        return true;
    };
    if let Some(skill_ids) = selector.get("skillIds") {
        let Some(skill_id) = resource.get("skillId").and_then(Value::as_str) else {
            return false;
        };
        if !string_list_contains(Some(skill_ids), skill_id) {
            return false;
        }
    }
    if let Some(skill_keys) = selector.get("skillKeys") {
        let Some(skill_key) = resource.get("skillKey").and_then(Value::as_str) else {
            return false;
        };
        if !string_list_contains(Some(skill_keys), skill_key) {
            return false;
        }
    }
    if let Some(source_types) = selector.get("sourceTypes") {
        let Some(source_type) = resource.get("sourceType").and_then(Value::as_str) else {
            return false;
        };
        if !string_list_contains(Some(source_types), source_type) {
            return false;
        }
    }
    if let Some(locators) = selector.get("sourceLocators") {
        let Some(resource_locator) = resource
            .get("sourceLocator")
            .and_then(Value::as_str)
            .map(normalize_source_locator)
        else {
            return false;
        };
        let matched = locators.as_array().is_some_and(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .any(|candidate| normalize_source_locator(candidate) == resource_locator)
        });
        if !matched {
            return false;
        }
    }
    true
}

fn decision(
    allowed: bool,
    action: &str,
    reason: &str,
    revision: i64,
    matched_rule_id: Option<&str>,
) -> Value {
    json!({
        "allowed": allowed,
        "action": action,
        "reason": reason,
        "policyRevision": revision,
        "matchedRuleId": matched_rule_id,
        "remediation": if allowed {
            Value::Null
        } else {
            json!("Contact a company administrator to change the skill policy.")
        },
    })
}

/// Evaluate one action against an effective policy Value (the
/// `get_skill_policy` store shape). Port of
/// `company-skill-policy.ts:156-188` minus the legacy-grant
/// fallback (recorded divergence above): no-row policy allows
/// with `no_policy_default`; otherwise the first matching rule
/// in (priority, id) order decides; else `policy_default`.
pub fn evaluate(
    policy: &Value,
    principal: &SkillPolicyPrincipal,
    action: &str,
    resource: &Value,
) -> Value {
    let revision = policy.get("revision").and_then(Value::as_i64).unwrap_or(0);
    let materialized = policy
        .get("materialized")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !materialized {
        return decision(true, action, "no_policy_default", revision, None);
    }
    let mut rules: Vec<&Value> = policy
        .get("rules")
        .and_then(Value::as_array)
        .map(|items| items.iter().collect())
        .unwrap_or_default();
    rules.sort_by(|a, b| {
        let pa = a.get("priority").and_then(Value::as_i64).unwrap_or(0);
        let pb = b.get("priority").and_then(Value::as_i64).unwrap_or(0);
        pa.cmp(&pb).then_with(|| {
            let ia = a.get("id").and_then(Value::as_str).unwrap_or_default();
            let ib = b.get("id").and_then(Value::as_str).unwrap_or_default();
            ia.cmp(ib)
        })
    });
    for rule in rules {
        let applies = rule
            .get("actions")
            .and_then(Value::as_array)
            .is_some_and(|actions| {
                actions
                    .iter()
                    .any(|candidate| candidate.as_str() == Some(action))
            });
        if applies && subject_matches(rule, principal) && resource_matches(rule, resource) {
            let allowed = rule.get("effect").and_then(Value::as_str) == Some("allow");
            let matched = rule.get("id").and_then(Value::as_str);
            return decision(allowed, action, "explicit_rule", revision, matched);
        }
    }
    let allowed = policy.get("defaultEffect").and_then(Value::as_str) == Some("allow");
    decision(allowed, action, "policy_default", revision, None)
}

/// Upstream `normalizeSkillPolicySourceType`
/// (`company-skill-policy.ts:90-113`): fold free-form source
/// labels onto the six policy source types.
pub fn normalize_source_type(source_type: Option<&str>) -> &'static str {
    match source_type.map(str::trim).map(str::to_lowercase).as_deref() {
        Some("managed" | "local_path" | "workspace" | "project_scan") => "workspace",
        Some("catalog" | "bundled" | "optional") => "catalog",
        Some("git" | "github") => "git",
        Some("skills_sh" | "external_package" | "npm") => "external_package",
        Some("generated") => "generated",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent() -> SkillPolicyPrincipal {
        SkillPolicyPrincipal::agent(
            "11111111-1111-1111-1111-111111111111",
            Some("Engineer".to_owned()),
        )
    }

    fn policy(rules: Value, default_effect: &str) -> Value {
        json!({
            "schemaVersion": 1,
            "revision": 3,
            "defaultEffect": default_effect,
            "rules": rules,
            "materialized": true,
        })
    }

    #[test]
    fn locator_normalization_both_sides() {
        assert_eq!(
            normalize_source_locator("https://www.GitHub.com/Owner/Repo.git"),
            "https://github.com/owner/repo"
        );
        assert_eq!(
            normalize_source_locator("https://github.com/Owner/Repo/tree/main/skills/x"),
            "https://github.com/owner/repo/tree/main/skills/x"
        );
        // Non-repo-style and non-URL values pass through trimmed.
        assert_eq!(normalize_source_locator("  local/path  "), "local/path");
        assert_eq!(
            normalize_source_locator("http://github.com/Owner/Repo"),
            "http://github.com/Owner/Repo"
        );
    }

    #[test]
    fn locator_credential_refusal() {
        assert!(is_safe_source_locator("https://github.com/o/r"));
        assert!(!is_safe_source_locator("https://user:pass@github.com/o/r"));
        assert!(!is_safe_source_locator("https://github.com/o/r?token=abc"));
        assert!(!is_safe_source_locator(
            "https://github.com/o/r#access_token=x"
        ));
        // Opaque (non-URL) locators stay safe, matching upstream.
        assert!(is_safe_source_locator("owner/repo"));
    }

    #[test]
    fn document_validation_strict_and_normalizing() {
        let doc = json!({
            "schemaVersion": 1,
            "defaultEffect": "deny",
            "rules": [{
                "id": "deny-git",
                "priority": 10,
                "effect": "deny",
                "subject": {"type": "all_agents"},
                "actions": ["skills.install"],
                "resources": {"sourceLocators": ["https://www.GitHub.com/Owner/Repo.git"]},
            }],
        });
        let normalized = validate_document(&doc).expect("valid document");
        assert_eq!(
            normalized["rules"][0]["resources"]["sourceLocators"][0],
            json!("https://github.com/owner/repo")
        );
        // Unknown top-level, rule, subject, and resource keys fail.
        for bad in [
            json!({"schemaVersion": 1, "defaultEffect": "allow", "rules": [], "extra": 1}),
            json!({"schemaVersion": 2, "defaultEffect": "allow", "rules": []}),
            json!({"schemaVersion": 1, "defaultEffect": "allow", "rules": [{
                "id": "x", "priority": 0, "effect": "allow",
                "subject": {"type": "all_agents", "agentIds": []},
                "actions": ["skills.create"],
            }]}),
            json!({"schemaVersion": 1, "defaultEffect": "allow", "rules": [{
                "id": "x", "priority": 0, "effect": "allow",
                "subject": {"type": "all_agents"},
                "actions": ["skills.create"],
                "resources": {},
            }]}),
            json!({"schemaVersion": 1, "defaultEffect": "allow", "rules": [{
                "id": "dup", "priority": 0, "effect": "allow",
                "subject": {"type": "roles", "roles": ["engineer", "engineer"]},
                "actions": ["skills.create"],
            }]}),
            json!({"schemaVersion": 1, "defaultEffect": "allow", "rules": [{
                "id": "bad id!", "priority": 0, "effect": "allow",
                "subject": {"type": "all_agents"},
                "actions": ["skills.create"],
            }]}),
            json!({"schemaVersion": 1, "defaultEffect": "allow", "rules": [{
                "id": "cred", "priority": 0, "effect": "deny",
                "subject": {"type": "all_agents"},
                "actions": ["skills.install"],
                "resources": {"sourceLocators": ["https://github.com/o/r?api_key=secret"]},
            }]}),
        ] {
            assert!(validate_document(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn evaluate_matrix() {
        // No-row policy: open default allows.
        let open = json!({
            "schemaVersion": 1, "revision": 0, "defaultEffect": "allow",
            "rules": [], "materialized": false,
        });
        let decision = evaluate(&open, &agent(), "skills.create", &json!({}));
        assert_eq!(decision["allowed"], json!(true));
        assert_eq!(decision["reason"], json!("no_policy_default"));

        // all_agents deny with resource selector + locator denial.
        let pol = policy(
            json!([{
                "id": "deny-git",
                "priority": 10,
                "effect": "deny",
                "subject": {"type": "all_agents"},
                "actions": ["skills.install"],
                "resources": {
                    "sourceTypes": ["git"],
                    "sourceLocators": ["https://github.com/owner/repo"],
                },
            }]),
            "allow",
        );
        let denied = evaluate(
            &pol,
            &agent(),
            "skills.install",
            &json!({
                "sourceType": "git",
                "sourceLocator": "https://www.GitHub.com/Owner/Repo.git",
            }),
        );
        assert_eq!(denied["allowed"], json!(false));
        assert_eq!(denied["matchedRuleId"], json!("deny-git"));
        assert_eq!(denied["policyRevision"], json!(3));
        // Wrong locator misses the rule -> policy default allow.
        let missed = evaluate(
            &pol,
            &agent(),
            "skills.install",
            &json!({
                "sourceType": "git",
                "sourceLocator": "https://github.com/other/repo",
            }),
        );
        assert_eq!(missed["allowed"], json!(true));
        assert_eq!(missed["reason"], json!("policy_default"));

        // agents-list subject matches only the named agent.
        let pol = policy(
            json!([{
                "id": "deny-me",
                "priority": 0,
                "effect": "deny",
                "subject": {
                    "type": "agents",
                    "agentIds": ["11111111-1111-1111-1111-111111111111"],
                },
                "actions": ["skills.create"],
            }]),
            "allow",
        );
        let mine = evaluate(&pol, &agent(), "skills.create", &json!({}));
        assert_eq!(mine["allowed"], json!(false));
        let other = SkillPolicyPrincipal::agent(
            "22222222-2222-2222-2222-222222222222",
            Some("engineer".to_owned()),
        );
        let theirs = evaluate(&pol, &other, "skills.create", &json!({}));
        assert_eq!(theirs["allowed"], json!(true));

        // roles subject is case/space-normalized on both sides.
        let pol = policy(
            json!([{
                "id": "deny-role",
                "priority": 0,
                "effect": "deny",
                "subject": {"type": "roles", "roles": [" ENGINEER "]},
                "actions": ["skills.edit"],
            }]),
            "allow",
        );
        let by_role = evaluate(&pol, &agent(), "skills.edit", &json!({}));
        assert_eq!(by_role["allowed"], json!(false));

        // Priority then id tiebreak; default-deny fallthrough.
        let pol = policy(
            json!([
                {
                    "id": "b-rule", "priority": 5, "effect": "deny",
                    "subject": {"type": "all_agents"}, "actions": ["skills.remove"],
                },
                {
                    "id": "a-rule", "priority": 5, "effect": "allow",
                    "subject": {"type": "all_agents"}, "actions": ["skills.remove"],
                },
            ]),
            "deny",
        );
        let tied = evaluate(&pol, &agent(), "skills.remove", &json!({}));
        assert_eq!(tied["matchedRuleId"], json!("a-rule"));
        assert_eq!(tied["allowed"], json!(true));
        let fallthrough = evaluate(&pol, &agent(), "skills.test", &json!({}));
        assert_eq!(fallthrough["allowed"], json!(false));
        assert_eq!(fallthrough["reason"], json!("policy_default"));
        assert!(fallthrough["remediation"].is_string());

        // Board principal never matches all_agents/agents subjects.
        let board = SkillPolicyPrincipal::board("user-1");
        let pol = policy(
            json!([{
                "id": "deny-agents", "priority": 0, "effect": "deny",
                "subject": {"type": "all_agents"}, "actions": ["skills.create"],
            }]),
            "allow",
        );
        let board_decision = evaluate(&pol, &board, "skills.create", &json!({}));
        assert_eq!(board_decision["allowed"], json!(true));
    }

    #[test]
    fn source_type_folding() {
        assert_eq!(normalize_source_type(Some("managed")), "workspace");
        assert_eq!(normalize_source_type(Some("GitHub")), "git");
        assert_eq!(normalize_source_type(Some("npm")), "external_package");
        assert_eq!(normalize_source_type(None), "unknown");
    }

    #[test]
    fn evaluate_body_validation() {
        let ok = validate_evaluate(&json!({
            "action": "skills.install",
            "resource": {"sourceType": "git"},
        }))
        .expect("valid evaluate");
        assert_eq!(ok.action, "skills.install");
        assert!(validate_evaluate(&json!({"action": "skills.fly"})).is_err());
        assert!(
            validate_evaluate(&json!({
                "action": "skills.create",
                "resource": {"bogus": 1},
            }))
            .is_err()
        );
        assert!(
            validate_evaluate(&json!({
                "action": "skills.create",
                "principal": {"agentId": "not-a-guid"},
            }))
            .is_err()
        );
    }
}
