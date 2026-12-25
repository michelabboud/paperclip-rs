//! sourceTrust core (Phase 11 contract S1): pure preset resolver,
//! trust-policy validator, actor state resolver, snapshot
//! retain-writer, write stamping, and reader-relative exposure.
//!
//! Ports upstream `trust-preset-resolver.ts`, `source-trust.ts`,
//! `document-source-trust.ts`, `run-trust-preset.ts`, and the
//! `validators/trust-policy.ts` trust subtree. Deferred branches
//! (contract S1 header): `workspaceSourceProject` input is always
//! `None` from Rust callers; the `withHumanDirectedWork` exception
//! is absent (fails closed); boundary consumers beyond the preset
//! decision are carried, not enforced; `issues.source_trust`
//! promotion writers do not exist.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use uuid::Uuid;

use paperclip_db::{Store, StoreError};
use paperclip_domain::HeartbeatRunStatus;

use crate::auth::Actor;

/// Exact quarantined-body placeholder (upstream `source-trust.ts`).
pub const LOW_TRUST_QUARANTINED_BODY: &str = "[Quarantined low-trust output omitted from higher-trust agent context. A trusted reviewer can inspect and promote a sanitized artifact.]";

/// Reserved for later ancestry consumers; the resolver never walks
/// ancestry (upstream `trust-preset-resolver.ts`).
pub const LOW_TRUST_ISSUE_ANCESTRY_MAX_DEPTH: usize = 12;

pub const DENY_UNSUPPORTED_TRUST_PRESET: &str = "unsupported_trust_preset";
pub const DENY_INVALID_AUTHORIZATION_POLICY: &str = "invalid_authorization_policy";
pub const DENY_INVALID_LOW_TRUST_BOUNDARY: &str = "invalid_low_trust_boundary";
pub const DENY_CROSS_COMPANY_BOUNDARY: &str = "cross_company_boundary";
pub const DENY_CONFLICTING_LOW_TRUST_BOUNDARY: &str = "conflicting_low_trust_boundary";
pub const DENY_MISSING_LOW_TRUST_BOUNDARY_SCOPE: &str = "missing_low_trust_boundary_scope";

pub const MISSING_LOW_TRUST_BOUNDARY_SCOPE_DETAIL: &str =
    "Low-trust review requires a concrete project, root issue, or issue-id boundary.";

/// Case write-gate message (upstream `case-access.ts`).
pub const CASE_TRUST_ERROR: &str =
    "Low-trust work must use its governed review path before writing or executing case work";

const PRESET_STANDARD: &str = "standard";
pub(crate) const PRESET_LOW: &str = "low_trust_review";

#[derive(Debug, Clone)]
pub struct PolicySource {
    pub company_id: Option<Uuid>,
    pub policy: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct ResolveCoreInput {
    pub company_id: Uuid,
    pub agent: Option<PolicySource>,
    pub project: Option<PolicySource>,
    pub workspace_source_project: Option<PolicySource>,
    pub issue: Option<PolicySource>,
    pub run: Option<PolicySource>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TrustPresetResolution {
    Standard {
        source_presets: BTreeMap<&'static str, &'static str>,
    },
    LowTrustReview {
        boundary: Value,
        source_presets: BTreeMap<&'static str, &'static str>,
    },
    Denied {
        reason: &'static str,
        source: Option<&'static str>,
        detail: String,
        source_presets: BTreeMap<&'static str, &'static str>,
    },
}

fn denied(
    reason: &'static str,
    source: Option<&'static str>,
    detail: String,
    source_presets: &BTreeMap<&'static str, &'static str>,
) -> TrustPresetResolution {
    TrustPresetResolution::Denied {
        reason,
        source,
        detail,
        source_presets: source_presets.clone(),
    }
}

/// (reason, detail) for a parse failure inside one source.
type ParseFailure = (&'static str, String);

struct ParsedSource {
    source: &'static str,
    company_id: Option<Uuid>,
    boundary: Option<Value>,
    implies_low: bool,
}

fn parse_preset_value(
    value: Option<&Value>,
    source: &'static str,
) -> Result<Option<&'static str>, ParseFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text == PRESET_STANDARD => Ok(Some(PRESET_STANDARD)),
        Some(Value::String(text)) if text == PRESET_LOW => Ok(Some(PRESET_LOW)),
        Some(_) => Err((
            DENY_UNSUPPORTED_TRUST_PRESET,
            format!("Unsupported trust preset in {source} policy."),
        )),
    }
}

fn review_preset_valid(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    if map.len() != 3 {
        return false;
    }
    map.get("id").and_then(Value::as_str) == Some(PRESET_LOW)
        && map.get("version").and_then(Value::as_i64) == Some(1)
        && map.get("rawOutputDisposition").and_then(Value::as_str) == Some("quarantine")
}

fn parse_review_preset_value(
    value: Option<&Value>,
    source: &'static str,
) -> Result<Option<&'static str>, ParseFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) if review_preset_valid(v) => Ok(Some(PRESET_LOW)),
        Some(_) => Err((
            DENY_UNSUPPORTED_TRUST_PRESET,
            format!("Unsupported review preset in {source} policy."),
        )),
    }
}

fn assignment_policy_valid(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    if let Some(mode) = map.get("mode")
        && !matches!(mode.as_str(), Some("company_default" | "protected"))
    {
        return false;
    }
    if let Some(flag) = map.get("protectedAgentRequiresApproval")
        && !flag.is_boolean()
    {
        return false;
    }
    true
}

fn protected_agent_valid(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    if let Some(flag) = map.get("blockAssignment")
        && !flag.is_boolean()
    {
        return false;
    }
    if let Some(reason) = map.get("blockReason") {
        match reason.as_str() {
            Some(text) if !text.trim().is_empty() => {}
            _ => return false,
        }
    }
    if let Some(flag) = map.get("requiresApproval")
        && !flag.is_boolean()
    {
        return false;
    }
    if let Some(reason) = map.get("approvalReason")
        && !reason.is_string()
    {
        return false;
    }
    true
}

fn guid_ok(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| Uuid::parse_str(text).is_ok())
}

fn guid_array_ok(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(guid_ok))
}

/// Strict boundary-object validation (upstream
/// `lowTrustBoundarySchema`): strict keys, GUID arrays, non-empty
/// trimmed tool classes, strict promotion target. Present-null
/// optional fields are invalid (zod `.optional()` rejects null).
fn boundary_valid(map: &Map<String, Value>) -> bool {
    const KEYS: [&str; 9] = [
        "mode",
        "companyId",
        "projectIds",
        "rootIssueId",
        "issueIds",
        "allowedAgentIds",
        "allowedSecretBindingIds",
        "allowedToolClasses",
        "outputPromotionTarget",
    ];
    if map.keys().any(|key| !KEYS.contains(&key.as_str())) {
        return false;
    }
    if map.get("mode").and_then(Value::as_str) != Some(PRESET_LOW) {
        return false;
    }
    if let Some(company) = map.get("companyId")
        && !guid_ok(company)
    {
        return false;
    }
    for key in [
        "projectIds",
        "issueIds",
        "allowedAgentIds",
        "allowedSecretBindingIds",
    ] {
        if let Some(list) = map.get(key)
            && !guid_array_ok(list)
        {
            return false;
        }
    }
    if let Some(root) = map.get("rootIssueId")
        && !guid_ok(root)
    {
        return false;
    }
    if let Some(classes) = map.get("allowedToolClasses") {
        let ok = classes.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| item.as_str().is_some_and(|text| !text.trim().is_empty()))
        });
        if !ok {
            return false;
        }
    }
    if let Some(target) = map.get("outputPromotionTarget") {
        let Some(target_map) = target.as_object() else {
            return false;
        };
        if target_map.len() != 2
            || target_map.get("type").and_then(Value::as_str) != Some("issue")
            || !target_map.get("issueId").is_some_and(guid_ok)
        {
            return false;
        }
    }
    true
}

fn parse_boundary_value(
    value: Option<&Value>,
    source: &'static str,
) -> Result<Option<Value>, ParseFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) if boundary_valid(map) => {
            // Zod trims tool-class strings; mirror that here.
            let mut normalized = map.clone();
            if let Some(classes) = normalized
                .get("allowedToolClasses")
                .and_then(Value::as_array)
            {
                let trimmed: Vec<Value> = classes
                    .iter()
                    .map(|item| Value::String(item.as_str().unwrap_or_default().trim().to_owned()))
                    .collect();
                normalized.insert("allowedToolClasses".to_owned(), Value::Array(trimmed));
            }
            Ok(Some(Value::Object(normalized)))
        }
        Some(_) => Err((
            DENY_INVALID_LOW_TRUST_BOUNDARY,
            format!("Invalid low-trust boundary in {source} policy."),
        )),
    }
}

/// Validates an `authorizationPolicy` value (known keys typed,
/// unknown keys allowed). Returns `Ok(())` when valid, else the
/// deny reason to surface.
fn authorization_policy_reason(value: &Value) -> Result<(), &'static str> {
    let Some(map) = value.as_object() else {
        return Err(DENY_INVALID_AUTHORIZATION_POLICY);
    };
    if let Some(preset) = map.get("trustPreset")
        && parse_preset_value(Some(preset), "authorizationPolicy").is_err()
    {
        return Err(DENY_INVALID_AUTHORIZATION_POLICY);
    }
    if let Some(review) = map.get("reviewPreset")
        && !review.is_null()
        && !review_preset_valid(review)
    {
        return Err(DENY_INVALID_AUTHORIZATION_POLICY);
    }
    if let Some(boundary) = map.get("trustBoundary")
        && !boundary.is_null()
    {
        let valid = boundary.as_object().is_some_and(boundary_valid);
        if !valid {
            return Err(DENY_INVALID_LOW_TRUST_BOUNDARY);
        }
    }
    if let Some(assignment) = map.get("assignmentPolicy")
        && !assignment_policy_valid(assignment)
    {
        return Err(DENY_INVALID_AUTHORIZATION_POLICY);
    }
    if let Some(protected) = map.get("protectedAgent")
        && !protected_agent_valid(protected)
    {
        return Err(DENY_INVALID_AUTHORIZATION_POLICY);
    }
    Ok(())
}

/// Whether whoever has this `authorizationPolicy` gets work as everybody else
/// does (TS `evaluateAuthorizationPolicyForAssignment`). Not where something
/// is said that is not known here.
pub(crate) fn takes_any_work(policy: &Value) -> bool {
    const TRUST: [&str; 3] = ["trustPreset", "trustBoundary", "reviewPreset"];
    const WHO: [&str; 3] = ["agentVisibility", "assignmentPolicy", "protectedAgent"];
    let Some(map) = policy.as_object() else {
        return false;
    };
    if map.is_empty() {
        return true;
    }
    let is_known = |key: &String| {
        let key = key.as_str();
        TRUST.contains(&key) || WHO.contains(&key) || key == "managedBy"
    };
    let says_something = TRUST.iter().chain(&WHO).any(|key| map.contains_key(*key));
    let is_read = TRUST.iter().all(|key| map.get(*key) != Some(&Value::Null))
        && WHO
            .iter()
            .all(|key| map.get(*key).is_none_or(Value::is_object));
    if !map.keys().all(is_known)
        || !says_something
        || !is_read
        || authorization_policy_reason(policy).is_err()
    {
        return false;
    }
    let is_on = |path: &str| policy.pointer(path) == Some(&Value::Bool(true));
    let is_seen = match policy.pointer("/agentVisibility/mode") {
        None | Some(Value::Null) => true,
        Some(mode) => mode == "discoverable",
    };
    is_seen
        && !is_on("/agentVisibility/hiddenFromDefaultDirectory")
        && policy.pointer("/assignmentPolicy/mode") != Some(&Value::from("protected"))
        && !is_on("/assignmentPolicy/protectedAgentRequiresApproval")
        && !is_on("/protectedAgent/blockAssignment")
        && !is_on("/protectedAgent/requiresApproval")
}

fn parse_authorization_policy_value(
    value: Option<&Value>,
    source: &'static str,
) -> Result<Option<Map<String, Value>>, ParseFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v @ Value::Object(map)) => {
            authorization_policy_reason(v).map_err(|_| {
                (
                    DENY_INVALID_AUTHORIZATION_POLICY,
                    format!("Invalid authorization policy in {source} policy."),
                )
            })?;
            Ok(Some(map.clone()))
        }
        Some(_) => Err((
            DENY_INVALID_AUTHORIZATION_POLICY,
            format!("Invalid authorization policy in {source} policy."),
        )),
    }
}

fn parse_source(
    source: &'static str,
    company_id: Option<Uuid>,
    raw_policy: Option<&Map<String, Value>>,
    source_presets: &mut BTreeMap<&'static str, &'static str>,
) -> Result<ParsedSource, TrustPresetResolution> {
    let fail = |failure: ParseFailure| denied(failure.0, Some(source), failure.1, source_presets);
    let get = |key: &str| raw_policy.and_then(|map| map.get(key));
    let top_preset = parse_preset_value(get("trustPreset"), source).map_err(fail)?;
    let top_review = parse_review_preset_value(get("reviewPreset"), source).map_err(fail)?;
    let auth =
        parse_authorization_policy_value(get("authorizationPolicy"), source).map_err(fail)?;
    let auth_get = |key: &str| auth.as_ref().and_then(|map| map.get(key));
    let auth_preset = parse_preset_value(auth_get("trustPreset"), source).map_err(fail)?;
    let auth_review = parse_review_preset_value(auth_get("reviewPreset"), source).map_err(fail)?;
    let boundary = parse_boundary_value(auth_get("trustBoundary"), source).map_err(fail)?;
    let preset = top_preset.or(top_review).or(auth_preset).or(auth_review);
    if let Some(p) = preset {
        source_presets.insert(source, p);
    }
    let implies_low = preset == Some(PRESET_LOW) || boundary.is_some();
    Ok(ParsedSource {
        source,
        company_id,
        boundary,
        implies_low,
    })
}

fn normalize_set(values: &[Value]) -> Vec<String> {
    let set: BTreeSet<String> = values
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    set.into_iter().collect()
}

fn string_list(value: Option<&Value>) -> Option<Vec<String>> {
    value
        .and_then(Value::as_array)
        .map(|items| normalize_set(items))
}

fn intersect_sets(left: Option<Vec<String>>, right: Option<Vec<String>>) -> Option<Vec<String>> {
    match (left, right) {
        (None, None) => None,
        (Some(l), None) => Some(l),
        (None, Some(r)) => Some(r),
        (Some(l), Some(r)) => {
            let right_set: BTreeSet<&str> = r.iter().map(String::as_str).collect();
            Some(
                l.into_iter()
                    .filter(|v| right_set.contains(v.as_str()))
                    .collect(),
            )
        }
    }
}

const BOUNDARY_LIST_KEYS: [&str; 5] = [
    "projectIds",
    "issueIds",
    "allowedAgentIds",
    "allowedSecretBindingIds",
    "allowedToolClasses",
];

fn merge_boundary(
    current: Option<Value>,
    next: &Value,
    company_id: Uuid,
    source: &'static str,
    source_presets: &BTreeMap<&'static str, &'static str>,
) -> Result<Value, TrustPresetResolution> {
    if let Some(next_company) = next.get("companyId").and_then(Value::as_str)
        && next_company != company_id.to_string()
    {
        return Err(denied(
            DENY_CROSS_COMPANY_BOUNDARY,
            Some(source),
            "Low-trust boundary refers to a different company.".to_owned(),
            source_presets,
        ));
    }
    let mut base = current.unwrap_or_else(|| {
        serde_json::json!({
            "mode": PRESET_LOW,
            "companyId": company_id.to_string(),
        })
    });
    let Some(base_map) = base.as_object_mut() else {
        return Err(denied(
            DENY_CONFLICTING_LOW_TRUST_BOUNDARY,
            Some(source),
            "Low-trust boundary root issue scopes do not overlap.".to_owned(),
            source_presets,
        ));
    };
    let base_root = base_map
        .get("rootIssueId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let next_root = next.get("rootIssueId").and_then(Value::as_str);
    if let (Some(b), Some(n)) = (&base_root, next_root)
        && b != n
    {
        return Err(denied(
            DENY_CONFLICTING_LOW_TRUST_BOUNDARY,
            Some(source),
            "Low-trust boundary root issue scopes do not overlap.".to_owned(),
            source_presets,
        ));
    }
    for key in BOUNDARY_LIST_KEYS {
        let merged = intersect_sets(string_list(base_map.get(key)), string_list(next.get(key)));
        match merged {
            Some(values) => {
                base_map.insert(
                    key.to_owned(),
                    Value::Array(values.into_iter().map(Value::String).collect()),
                );
            }
            None => {
                base_map.remove(key);
            }
        }
    }
    if base_map.get("rootIssueId").is_none()
        && let Some(root) = next.get("rootIssueId")
    {
        base_map.insert("rootIssueId".to_owned(), root.clone());
    }
    if next.get("outputPromotionTarget").is_some() {
        base_map.insert(
            "outputPromotionTarget".to_owned(),
            next.get("outputPromotionTarget")
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    Ok(base)
}

fn has_boundary_scope(boundary: &Value) -> bool {
    boundary.get("rootIssueId").is_some_and(|v| !v.is_null())
        || boundary
            .get("projectIds")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        || boundary
            .get("issueIds")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
}

/// Pure port of upstream `resolveCoreTrustPreset`: parse order
/// agent, project, workspace_source, issue, run; cross-company
/// source deny; any-implies-low wins; boundary merge with set
/// intersection, root-conflict and cross-company boundary denies;
/// no scoped boundary denies with
/// `missing_low_trust_boundary_scope`.
pub fn resolve_core_trust_preset(input: &ResolveCoreInput) -> TrustPresetResolution {
    let mut source_presets: BTreeMap<&'static str, &'static str> = BTreeMap::new();
    let mut sources: Vec<ParsedSource> = Vec::new();
    let ordered: [(&'static str, &Option<PolicySource>); 5] = [
        ("agent", &input.agent),
        ("project", &input.project),
        ("workspace_source_project", &input.workspace_source_project),
        ("issue", &input.issue),
        ("run", &input.run),
    ];
    for (name, source) in ordered {
        let (company_id, raw_map) = match source {
            Some(ps) => (ps.company_id, ps.policy.as_ref().and_then(Value::as_object)),
            None => (None, None),
        };
        match parse_source(name, company_id, raw_map, &mut source_presets) {
            Ok(parsed) => sources.push(parsed),
            Err(resolution) => return resolution,
        }
    }
    for parsed in &sources {
        if let Some(company) = parsed.company_id
            && company != input.company_id
        {
            return denied(
                DENY_CROSS_COMPANY_BOUNDARY,
                Some(parsed.source),
                "Policy source belongs to a different company.".to_owned(),
                &source_presets,
            );
        }
    }
    if !sources.iter().any(|s| s.implies_low) {
        return TrustPresetResolution::Standard { source_presets };
    }
    let mut boundary: Option<Value> = None;
    for parsed in &sources {
        let Some(next) = &parsed.boundary else {
            continue;
        };
        match merge_boundary(
            boundary.take(),
            next,
            input.company_id,
            parsed.source,
            &source_presets,
        ) {
            Ok(merged) => boundary = Some(merged),
            Err(resolution) => return resolution,
        }
    }
    let Some(boundary) = boundary else {
        return denied(
            DENY_MISSING_LOW_TRUST_BOUNDARY_SCOPE,
            None,
            MISSING_LOW_TRUST_BOUNDARY_SCOPE_DETAIL.to_owned(),
            &source_presets,
        );
    };
    if !has_boundary_scope(&boundary) {
        return denied(
            DENY_MISSING_LOW_TRUST_BOUNDARY_SCOPE,
            None,
            MISSING_LOW_TRUST_BOUNDARY_SCOPE_DETAIL.to_owned(),
            &source_presets,
        );
    }
    TrustPresetResolution::LowTrustReview {
        boundary,
        source_presets,
    }
}

pub fn is_issue_within_low_trust_boundary(
    boundary: &Value,
    company_id: Uuid,
    issue_id: Uuid,
    project_id: Option<Uuid>,
) -> bool {
    if boundary.get("companyId").and_then(Value::as_str) != Some(company_id.to_string().as_str()) {
        return false;
    }
    let issue_text = issue_id.to_string();
    if boundary.get("rootIssueId").and_then(Value::as_str) == Some(issue_text.as_str()) {
        return true;
    }
    let contains = |key: &str, needle: &str| {
        boundary
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|v| v.as_str() == Some(needle)))
    };
    if contains("issueIds", &issue_text) {
        return true;
    }
    if let Some(project) = project_id
        && contains("projectIds", &project.to_string())
    {
        return true;
    }
    false
}

/// Writer-side trust-subtree validation (contract S1.5/S1.1):
/// top-level `trustPreset`/`reviewPreset` when present, plus the
/// `authorizationPolicy` subtree with its boundary strictness.
/// The remainder of the policy stays opaque-preserved (full
/// normalization deferred). Errors are deny-reason strings.
pub fn validate_trust_policy(policy: &Value) -> Result<(), String> {
    let Some(map) = policy.as_object() else {
        return Err(DENY_UNSUPPORTED_TRUST_PRESET.to_owned());
    };
    if let Some(preset) = map.get("trustPreset")
        && parse_preset_value(Some(preset), "policy").is_err()
    {
        return Err(DENY_UNSUPPORTED_TRUST_PRESET.to_owned());
    }
    if let Some(review) = map.get("reviewPreset")
        && !review.is_null()
        && !review_preset_valid(review)
    {
        return Err(DENY_UNSUPPORTED_TRUST_PRESET.to_owned());
    }
    if let Some(auth) = map.get("authorizationPolicy") {
        authorization_policy_reason(auth).map_err(str::to_owned)?;
    }
    Ok(())
}

// -- source-trust helpers (upstream `source-trust.ts`) ----------

pub fn build_low_trust_source_trust(
    issue_id: Uuid,
    run_id: Option<Uuid>,
    agent_id: Option<Uuid>,
) -> Value {
    serde_json::json!({
        "preset": PRESET_LOW,
        "disposition": "quarantined",
        "sourceIssueId": issue_id.to_string(),
        "sourceRunId": run_id.map(|v| v.to_string()),
        "sourceAgentId": agent_id.map(|v| v.to_string()),
    })
}

pub fn is_low_trust_quarantined(source_trust: Option<&Value>) -> bool {
    match source_trust {
        Some(value) => {
            value.get("preset").and_then(Value::as_str) == Some(PRESET_LOW)
                && value.get("disposition").and_then(Value::as_str) == Some("quarantined")
        }
        None => false,
    }
}

/// Body-only redaction for a quarantined value (documents,
/// heartbeat-context projections).
pub fn redact_quarantined_body(value: &Value) -> Value {
    let mut out = value.clone();
    if is_low_trust_quarantined(out.get("sourceTrust"))
        && let Some(map) = out.as_object_mut()
    {
        map.insert(
            "body".to_owned(),
            Value::String(LOW_TRUST_QUARANTINED_BODY.to_owned()),
        );
    }
    out
}

/// Comment sanitize: placeholder body plus null
/// presentation/metadata (upstream
/// `sanitizeQuarantinedCommentForHigherTrust`).
pub fn sanitize_quarantined_comment(value: &Value) -> Value {
    let mut out = value.clone();
    if is_low_trust_quarantined(out.get("sourceTrust"))
        && let Some(map) = out.as_object_mut()
    {
        map.insert(
            "body".to_owned(),
            Value::String(LOW_TRUST_QUARANTINED_BODY.to_owned()),
        );
        map.insert("presentation".to_owned(), Value::Null);
        map.insert("metadata".to_owned(), Value::Null);
        // What was said with it is the same in other words.
        for (name, nothing) in [
            ("kvLabels", serde_json::json!({})),
            ("schemaBlocks", serde_json::json!([])),
        ] {
            if let Some(value) = map.get_mut(name) {
                *value = nothing;
            }
        }
    }
    out
}

/// Document read redaction for non-low-trust readers: placeholder
/// body and null title (runner non-muse shape).
pub fn redact_document_value(value: &Value, redact: bool) -> Value {
    let mut out = value.clone();
    if redact
        && is_low_trust_quarantined(out.get("sourceTrust"))
        && let Some(map) = out.as_object_mut()
    {
        map.insert(
            "body".to_owned(),
            Value::String(LOW_TRUST_QUARANTINED_BODY.to_owned()),
        );
        map.insert("title".to_owned(), Value::Null);
    }
    out
}

// -- async actor state resolver ---------------------------------

#[derive(Debug, Clone)]
pub struct TrustDeny {
    pub reason: String,
    pub detail: String,
}

impl std::fmt::Display for TrustDeny {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for TrustDeny {}

fn store_deny(err: StoreError) -> TrustDeny {
    TrustDeny {
        reason: "store_error".to_owned(),
        detail: err.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActorSourceTrustState {
    Standard,
    LowTrustReview { source_trust: Value },
    UnverifiedRun { source_trust: Value },
}

impl ActorSourceTrustState {
    pub fn stamp(&self) -> Option<Value> {
        match self {
            ActorSourceTrustState::Standard => None,
            ActorSourceTrustState::LowTrustReview { source_trust }
            | ActorSourceTrustState::UnverifiedRun { source_trust } => Some(source_trust.clone()),
        }
    }

    pub fn is_positively_low_trust(&self) -> bool {
        matches!(self, ActorSourceTrustState::LowTrustReview { .. })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct IssueTrustContext {
    pub issue_id: Uuid,
    pub company_id: Uuid,
    pub project_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy)]
pub struct SourceTrustActor {
    pub agent_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
}

async fn agent_policy_source(
    store: &Store,
    agent_id: Uuid,
    company_id: Uuid,
) -> Result<Option<PolicySource>, TrustDeny> {
    match store.get_agent(agent_id).await {
        Ok(agent) if agent.company_id == company_id => {
            let permissions = store
                .get_agent_permissions(agent_id)
                .await
                .map_err(store_deny)?;
            Ok(Some(PolicySource {
                company_id: Some(agent.company_id),
                policy: Some(permissions),
            }))
        }
        Ok(_) => Ok(None),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(err) => Err(store_deny(err)),
    }
}

async fn project_policy_source(
    store: &Store,
    project_id: Option<Uuid>,
    company_id: Uuid,
) -> Result<Option<PolicySource>, TrustDeny> {
    let Some(project_id) = project_id else {
        return Ok(None);
    };
    match store.get_project(project_id).await {
        Ok(project) if project.company_id == company_id => {
            let policy = store
                .get_project_execution_policy(project_id)
                .await
                .map_err(store_deny)?;
            Ok(Some(PolicySource {
                company_id: Some(project.company_id),
                policy,
            }))
        }
        Ok(_) => Ok(None),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(err) => Err(store_deny(err)),
    }
}

/// Port of `resolveActorSourceTrustStateForIssue`: missing agent /
/// project sources resolve as absent; a named run that is missing
/// or agent-mismatched fails closed as `UnverifiedRun`; a denied
/// preset resolution errors (handlers answer 403).
pub async fn resolve_actor_source_trust_state(
    store: &Store,
    issue: &IssueTrustContext,
    actor: &SourceTrustActor,
) -> Result<ActorSourceTrustState, TrustDeny> {
    let Some(agent_id) = actor.agent_id else {
        return Ok(ActorSourceTrustState::Standard);
    };
    let agent_source = agent_policy_source(store, agent_id, issue.company_id).await?;
    let project_source = project_policy_source(store, issue.project_id, issue.company_id).await?;

    let mut run_source: Option<PolicySource> = None;
    if let Some(run_id) = actor.run_id {
        let run_ok = match store.get_run(run_id).await {
            Ok(run) => run.company_id == issue.company_id && run.agent_id == agent_id,
            Err(StoreError::NotFound(_)) => false,
            Err(err) => return Err(store_deny(err)),
        };
        if !run_ok {
            return Ok(ActorSourceTrustState::UnverifiedRun {
                source_trust: build_low_trust_source_trust(
                    issue.issue_id,
                    Some(run_id),
                    Some(agent_id),
                ),
            });
        }
        let snapshot = store
            .get_run_context_snapshot(run_id)
            .await
            .map_err(store_deny)?;
        let run_policy = snapshot
            .as_ref()
            .and_then(|snap| snap.get("executionPolicy"))
            .filter(|v| v.is_object())
            .cloned();
        run_source = Some(PolicySource {
            company_id: Some(issue.company_id),
            policy: run_policy,
        });
    }

    let issue_policy = store
        .get_issue_execution_policy(issue.issue_id)
        .await
        .map_err(store_deny)?;
    let resolution = resolve_core_trust_preset(&ResolveCoreInput {
        company_id: issue.company_id,
        agent: agent_source,
        project: project_source,
        workspace_source_project: None,
        issue: Some(PolicySource {
            company_id: Some(issue.company_id),
            policy: issue_policy,
        }),
        run: run_source,
    });
    match resolution {
        TrustPresetResolution::Standard { .. } => Ok(ActorSourceTrustState::Standard),
        TrustPresetResolution::LowTrustReview { .. } => Ok(ActorSourceTrustState::LowTrustReview {
            source_trust: build_low_trust_source_trust(
                issue.issue_id,
                actor.run_id,
                Some(agent_id),
            ),
        }),
        TrustPresetResolution::Denied { reason, detail, .. } => Err(TrustDeny {
            reason: reason.to_owned(),
            detail,
        }),
    }
}

/// Company-wide privileged gate (upstream `authorization.ts`
/// low-trust arm): is this agent's effective execution context
/// standard trust? Agent, run, issue and project policies all
/// count. Fails closed: an unverifiable run or issue, or a denied
/// preset, is not standard. Only store failures are errors.
pub async fn agent_has_standard_trust(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Option<Uuid>,
) -> Result<bool, StoreError> {
    let mut issue_id: Option<Uuid> = None;
    if let Some(run_id) = run_id {
        let Some(run) = store.get_run_context(company_id, run_id).await? else {
            return Ok(false);
        };
        let snapshot: Option<Value> = run
            .context_snapshot
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());
        let named = ["issueId", "taskId"].iter().find_map(|key| {
            snapshot
                .as_ref()?
                .get(key)?
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
        });
        issue_id = match (run.issue_id, named) {
            (Some(id), _) => Some(id),
            (None, Some(raw)) => match Uuid::parse_str(raw) {
                Ok(id) => Some(id),
                Err(_) => return Ok(false),
            },
            (None, None) => None,
        };
    }
    let project_id = match issue_id {
        None => None,
        Some(id) => match store.get_issue(id).await {
            Ok(issue) if issue.company_id == company_id => issue.project_id,
            Ok(_) | Err(StoreError::NotFound(_)) => return Ok(false),
            Err(err) => return Err(err),
        },
    };
    let state = resolve_actor_source_trust_state(
        store,
        &IssueTrustContext {
            // No issue: the nil id matches no row, so no issue policy.
            issue_id: issue_id.unwrap_or(Uuid::nil()),
            company_id,
            project_id,
        },
        &SourceTrustActor {
            agent_id: Some(agent_id),
            run_id,
        },
    )
    .await;
    match state {
        Ok(state) => Ok(state == ActorSourceTrustState::Standard),
        Err(deny) if deny.reason == "store_error" => Err(StoreError::InvalidData(
            "trust preset".to_owned(),
            deny.detail,
        )),
        Err(_) => Ok(false),
    }
}

// -- snapshot retain-writer (upstream `run-trust-preset.ts`) ----

#[derive(Debug)]
pub struct RetainOutcome {
    pub resolution: TrustPresetResolution,
    pub execution_policy: Option<Value>,
}

#[derive(Debug)]
pub enum RetainError {
    Conflict(String),
    Denied { reason: String, detail: String },
    Store(StoreError),
}

impl std::fmt::Display for RetainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RetainError::Conflict(msg) => write!(f, "{msg}"),
            RetainError::Denied { reason, detail } => {
                write!(f, "trust_preset_denied: {reason}: {detail}")
            }
            RetainError::Store(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RetainError {}

impl From<StoreError> for RetainError {
    fn from(err: StoreError) -> Self {
        RetainError::Store(err)
    }
}

const RETAIN_CONFLICT: &str = "Cannot retain policy for an inactive execution";

/// Resolve the run's effective preset from server-side sources
/// and, for low-trust runs only, overwrite the snapshot
/// `executionPolicy` with the server merge. Standard writes
/// nothing; denied writes nothing and errors (caller settles the
/// run Failed).
///
/// Persistence uses the tightened scoped stamp op (contract
/// S1.6.3: company+agent+running predicates in one tx); the
/// pre-checks below fail with the same Conflict before resolving.
pub async fn resolve_and_retain_run_trust_preset(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
) -> Result<RetainOutcome, RetainError> {
    let run = store.get_run(run_id).await.map_err(|err| match err {
        StoreError::NotFound(_) => RetainError::Conflict(RETAIN_CONFLICT.to_owned()),
        other => RetainError::Store(other),
    })?;
    if run.company_id != company_id
        || run.agent_id != agent_id
        || run.status != HeartbeatRunStatus::Running
    {
        return Err(RetainError::Conflict(RETAIN_CONFLICT.to_owned()));
    }
    let snapshot = store.get_run_context_snapshot(run_id).await?;
    let existing = snapshot
        .as_ref()
        .and_then(|snap| snap.get("executionPolicy"))
        .filter(|v| v.is_object())
        .cloned();

    let agent_source = agent_policy_source(store, agent_id, company_id)
        .await
        .map_err(|deny| {
            RetainError::Store(StoreError::InvalidData("trust".to_owned(), deny.detail))
        })?;

    let (issue_source, project_source) = match run.issue_id {
        Some(issue_id) => {
            let issue_policy = store.get_issue_execution_policy(issue_id).await?;
            let project_id = store
                .get_issue(issue_id)
                .await
                .ok()
                .and_then(|issue| issue.project_id);
            let project_source = project_policy_source(store, project_id, company_id)
                .await
                .map_err(|deny| {
                    RetainError::Store(StoreError::InvalidData("trust".to_owned(), deny.detail))
                })?;
            (
                Some(PolicySource {
                    company_id: Some(company_id),
                    policy: issue_policy,
                }),
                project_source,
            )
        }
        None => (None, None),
    };

    let resolution = resolve_core_trust_preset(&ResolveCoreInput {
        company_id,
        agent: agent_source,
        project: project_source,
        workspace_source_project: None,
        issue: issue_source,
        run: Some(PolicySource {
            company_id: Some(company_id),
            policy: existing.clone(),
        }),
    });

    match resolution {
        TrustPresetResolution::Standard { .. } => Ok(RetainOutcome {
            resolution,
            execution_policy: existing,
        }),
        TrustPresetResolution::Denied { reason, detail, .. } => Err(RetainError::Denied {
            reason: reason.to_owned(),
            detail,
        }),
        TrustPresetResolution::LowTrustReview { ref boundary, .. } => {
            let mut merged = existing
                .as_ref()
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut auth = merged
                .get("authorizationPolicy")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            auth.insert(
                "trustPreset".to_owned(),
                Value::String(PRESET_LOW.to_owned()),
            );
            auth.insert("trustBoundary".to_owned(), boundary.clone());
            merged.insert(
                "trustPreset".to_owned(),
                Value::String(PRESET_LOW.to_owned()),
            );
            merged.insert("authorizationPolicy".to_owned(), Value::Object(auth));
            let merged_value = Value::Object(merged);
            store
                .stamp_run_execution_policy(company_id, agent_id, run_id, &merged_value)
                .await?;
            Ok(RetainOutcome {
                resolution,
                execution_policy: Some(merged_value),
            })
        }
    }
}

// -- write stamping + reader exposure ---------------------------

#[derive(Debug, Clone)]
pub struct WriteTrust {
    pub created_by_run_id: Option<Uuid>,
    pub source_trust: Option<Value>,
}

async fn validate_run_in_company(
    store: &Store,
    company_id: Uuid,
    run_id: Option<Uuid>,
) -> Option<Uuid> {
    let run_id = run_id?;
    match store.get_run(run_id).await {
        Ok(run) if run.company_id == company_id => Some(run_id),
        _ => None,
    }
}

/// Server-derived document/comment write trust. Board writes
/// stamp nothing. Agent writes resolve the validated actor run
/// (run-token only, company-validated); low/unverified states
/// stamp quarantined; denied errors (handlers answer 403).
/// Body-supplied `sourceTrust`/`createdByRunId` keys are never
/// read (authorship is `Actor`-derived).
pub async fn resolve_document_write_source_trust(
    store: &Store,
    issue: &IssueTrustContext,
    actor: &Actor,
) -> Result<WriteTrust, TrustDeny> {
    match actor {
        Actor::Board { .. } | Actor::None => Ok(WriteTrust {
            created_by_run_id: None,
            source_trust: None,
        }),
        Actor::Agent {
            agent_id, run_id, ..
        } => {
            let validated = validate_run_in_company(store, issue.company_id, *run_id).await;
            let state = resolve_actor_source_trust_state(
                store,
                issue,
                &SourceTrustActor {
                    agent_id: Some(*agent_id),
                    run_id: validated,
                },
            )
            .await?;
            Ok(WriteTrust {
                created_by_run_id: validated,
                source_trust: state.stamp(),
            })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exposure {
    Raw,
    Redact,
}

/// Reader-relative exposure: board reads raw; a positively
/// low-trust agent reader reads raw; standard/unverified agent
/// readers redact; denied errors (handlers answer 403).
pub async fn reader_exposure(
    store: &Store,
    actor: &Actor,
    issue: &IssueTrustContext,
) -> Result<Exposure, TrustDeny> {
    match actor {
        Actor::Board { .. } => Ok(Exposure::Raw),
        Actor::None => Ok(Exposure::Redact),
        Actor::Agent {
            agent_id, run_id, ..
        } => {
            let state = resolve_actor_source_trust_state(
                store,
                issue,
                &SourceTrustActor {
                    agent_id: Some(*agent_id),
                    run_id: *run_id,
                },
            )
            .await?;
            Ok(if state.is_positively_low_trust() {
                Exposure::Raw
            } else {
                Exposure::Redact
            })
        }
    }
}

// -- restore stamping (upstream `document-source-trust.ts`) -----

#[derive(Debug, Clone)]
pub struct RestoreTrust {
    pub source_trust: Option<Value>,
    pub revision_agent_id: Option<Uuid>,
    pub revision_user_id: Option<String>,
    pub revision_run_id: Option<Uuid>,
}

pub async fn resolve_restore_source_trust(
    store: &Store,
    issue: &IssueTrustContext,
    restoring_agent: Option<Uuid>,
    restoring_user: Option<String>,
    restoring_run: Option<Uuid>,
    original_agent: Option<Uuid>,
    original_run: Option<Uuid>,
) -> Result<RestoreTrust, TrustDeny> {
    let validated_restoring = validate_run_in_company(store, issue.company_id, restoring_run).await;
    let actor_stamp = match restoring_agent {
        Some(agent_id) => {
            let state = resolve_actor_source_trust_state(
                store,
                issue,
                &SourceTrustActor {
                    agent_id: Some(agent_id),
                    run_id: validated_restoring,
                },
            )
            .await?;
            state.stamp()
        }
        None => None,
    };
    let normalized_original = if original_agent.is_some() {
        validate_run_in_company(store, issue.company_id, original_run).await
    } else {
        None
    };
    let mut restored_stamp: Option<Value> = None;
    if actor_stamp.is_none()
        && let Some(agent_id) = original_agent
    {
        restored_stamp = match resolve_actor_source_trust_state(
            store,
            issue,
            &SourceTrustActor {
                agent_id: Some(agent_id),
                run_id: original_run,
            },
        )
        .await
        {
            Ok(state) => state.stamp(),
            Err(_) => Some(build_low_trust_source_trust(
                issue.issue_id,
                normalized_original,
                Some(agent_id),
            )),
        };
    }
    let preserve = actor_stamp.is_none() && restored_stamp.is_some();
    Ok(RestoreTrust {
        source_trust: actor_stamp.or(restored_stamp),
        revision_agent_id: if preserve {
            original_agent
        } else {
            restoring_agent
        },
        revision_user_id: if preserve { None } else { restoring_user },
        revision_run_id: if preserve {
            normalized_original
        } else {
            validated_restoring
        },
    })
}

// -- case trust gate (bounded port of `case-access.ts`) ---------

fn case_deny() -> TrustDeny {
    TrustDeny {
        reason: DENY_MISSING_LOW_TRUST_BOUNDARY_SCOPE.to_owned(),
        detail: CASE_TRUST_ERROR.to_owned(),
    }
}

/// Agent case writes fail closed when the run does not belong to
/// the agent/company, when either the work-issue context or the
/// pseudo-context (company + case project) resolves low-trust or
/// unverified, or when resolution denies. Board callers pass.
pub async fn assert_agent_can_write_case(
    store: &Store,
    company_id: Uuid,
    project_id: Option<Uuid>,
    work_issue: Option<&IssueTrustContext>,
    actor: &SourceTrustActor,
) -> Result<(), TrustDeny> {
    let Some(agent_id) = actor.agent_id else {
        return Ok(());
    };
    if let Some(run_id) = actor.run_id {
        let run_ok = match store.get_run(run_id).await {
            Ok(run) => run.company_id == company_id && run.agent_id == agent_id,
            Err(_) => false,
        };
        if !run_ok {
            return Err(case_deny());
        }
    }
    let pseudo = IssueTrustContext {
        issue_id: company_id,
        company_id,
        project_id,
    };
    let mut contexts: Vec<IssueTrustContext> = Vec::new();
    if let Some(work) = work_issue {
        contexts.push(*work);
    }
    contexts.push(pseudo);
    for ctx in &contexts {
        let state = resolve_actor_source_trust_state(store, ctx, actor)
            .await
            .map_err(|_| case_deny())?;
        if state.stamp().is_some() {
            return Err(case_deny());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};

    fn uid(n: u8) -> Uuid {
        Uuid::parse_str(&format!("00000000-0000-0000-0000-{:012}", n))
            .unwrap_or_else(|_| Uuid::from_u128(u128::from(n)))
    }

    fn src(company: Option<Uuid>, policy: Value) -> Option<PolicySource> {
        Some(PolicySource {
            company_id: company,
            policy: Some(policy),
        })
    }

    fn boundary(company: Uuid, root: Option<Uuid>, projects: &[Uuid]) -> Value {
        let mut map = serde_json::json!({
            "mode": "low_trust_review",
            "companyId": company.to_string(),
        });
        if let Some(root) = root {
            map["rootIssueId"] = Value::String(root.to_string());
        }
        if !projects.is_empty() {
            map["projectIds"] =
                serde_json::json!(projects.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        }
        map
    }

    fn low_with_boundary(b: Value) -> Value {
        serde_json::json!({
            "authorizationPolicy": {
                "trustPreset": "low_trust_review",
                "trustBoundary": b,
            }
        })
    }

    fn input(company: Uuid) -> ResolveCoreInput {
        ResolveCoreInput {
            company_id: company,
            agent: None,
            project: None,
            workspace_source_project: None,
            issue: None,
            run: None,
        }
    }

    #[test]
    fn resolver_standard_without_policies() {
        let company = uid(1);
        let out = resolve_core_trust_preset(&input(company));
        assert!(
            matches!(out, TrustPresetResolution::Standard { .. }),
            "{out:?}"
        );
    }

    #[test]
    fn resolver_low_via_issue_boundary() {
        let company = uid(1);
        let issue = uid(2);
        let mut inp = input(company);
        inp.issue = src(
            Some(company),
            low_with_boundary(boundary(company, Some(issue), &[])),
        );
        match resolve_core_trust_preset(&inp) {
            TrustPresetResolution::LowTrustReview {
                boundary: b,
                source_presets,
            } => {
                assert_eq!(b["companyId"], Value::String(company.to_string()));
                assert_eq!(b["rootIssueId"], Value::String(issue.to_string()));
                assert_eq!(source_presets.get("issue"), Some(&"low_trust_review"));
            }
            other => panic!("expected low, got {other:?}"),
        }
    }

    #[test]
    fn resolver_missing_scope_denies() {
        let company = uid(1);
        let mut inp = input(company);
        inp.issue = src(
            Some(company),
            serde_json::json!({"trustPreset": "low_trust_review"}),
        );
        match resolve_core_trust_preset(&inp) {
            TrustPresetResolution::Denied { reason, detail, .. } => {
                assert_eq!(reason, DENY_MISSING_LOW_TRUST_BOUNDARY_SCOPE);
                assert_eq!(detail, MISSING_LOW_TRUST_BOUNDARY_SCOPE_DETAIL);
            }
            other => panic!("expected denied, got {other:?}"),
        }
    }

    #[test]
    fn resolver_cross_company_source_denies() {
        let company = uid(1);
        let other_company = uid(9);
        let mut inp = input(company);
        inp.project = src(
            Some(other_company),
            low_with_boundary(boundary(other_company, Some(uid(2)), &[])),
        );
        match resolve_core_trust_preset(&inp) {
            TrustPresetResolution::Denied { reason, source, .. } => {
                assert_eq!(reason, DENY_CROSS_COMPANY_BOUNDARY);
                assert_eq!(source, Some("project"));
            }
            other => panic!("expected denied, got {other:?}"),
        }
    }

    #[test]
    fn resolver_conflicting_root_denies() {
        let company = uid(1);
        let mut inp = input(company);
        inp.project = src(
            Some(company),
            low_with_boundary(boundary(company, Some(uid(2)), &[])),
        );
        inp.issue = src(
            Some(company),
            low_with_boundary(boundary(company, Some(uid(3)), &[])),
        );
        match resolve_core_trust_preset(&inp) {
            TrustPresetResolution::Denied { reason, .. } => {
                assert_eq!(reason, DENY_CONFLICTING_LOW_TRUST_BOUNDARY);
            }
            other => panic!("expected denied, got {other:?}"),
        }
    }

    #[test]
    fn resolver_boundary_intersection() {
        let company = uid(1);
        let (p1, p2, p3) = (uid(11), uid(12), uid(13));
        let mut inp = input(company);
        inp.project = src(
            Some(company),
            low_with_boundary(boundary(company, None, &[p1, p2])),
        );
        inp.issue = src(
            Some(company),
            low_with_boundary(boundary(company, None, &[p2, p3])),
        );
        match resolve_core_trust_preset(&inp) {
            TrustPresetResolution::LowTrustReview { boundary: b, .. } => {
                assert_eq!(b["projectIds"], serde_json::json!([p2.to_string()]));
            }
            other => panic!("expected low, got {other:?}"),
        }
    }

    #[test]
    fn resolver_review_preset_object_implies_low() {
        let company = uid(1);
        let mut inp = input(company);
        inp.agent = src(
            Some(company),
            serde_json::json!({
                "reviewPreset": {
                    "id": "low_trust_review",
                    "version": 1,
                    "rawOutputDisposition": "quarantine"
                }
            }),
        );
        inp.issue = src(
            Some(company),
            low_with_boundary(boundary(company, Some(uid(2)), &[])),
        );
        assert!(matches!(
            resolve_core_trust_preset(&inp),
            TrustPresetResolution::LowTrustReview { .. }
        ));
    }

    #[test]
    fn resolver_invalid_preset_and_boundary_reasons() {
        let company = uid(1);
        let mut inp = input(company);
        inp.issue = src(Some(company), serde_json::json!({"trustPreset": "bogus"}));
        match resolve_core_trust_preset(&inp) {
            TrustPresetResolution::Denied { reason, source, .. } => {
                assert_eq!(reason, DENY_UNSUPPORTED_TRUST_PRESET);
                assert_eq!(source, Some("issue"));
            }
            other => panic!("expected denied, got {other:?}"),
        }
        let bad_boundary = serde_json::json!({
            "mode": "low_trust_review",
            "surpriseKey": 1,
            "rootIssueId": uid(2).to_string(),
        });
        let mut inp2 = input(company);
        inp2.issue = src(Some(company), low_with_boundary(bad_boundary));
        match resolve_core_trust_preset(&inp2) {
            TrustPresetResolution::Denied { reason, .. } => {
                // Upstream validates the whole authorizationPolicy
                // object (zod) before the boundary sub-parse, so a
                // bad nested boundary denies at the auth level.
                assert_eq!(reason, DENY_INVALID_AUTHORIZATION_POLICY);
            }
            other => panic!("expected denied, got {other:?}"),
        }
    }

    #[test]
    fn within_boundary_checks() {
        let company = uid(1);
        let (root, proj) = (uid(2), uid(3));
        let b = boundary(company, Some(root), &[proj]);
        let mut merged = b.clone();
        merged["companyId"] = Value::String(company.to_string());
        assert!(is_issue_within_low_trust_boundary(
            &merged, company, root, None
        ));
        assert!(is_issue_within_low_trust_boundary(
            &merged,
            company,
            uid(5),
            Some(proj)
        ));
        assert!(!is_issue_within_low_trust_boundary(
            &merged,
            uid(9),
            root,
            None
        ));
        assert!(!is_issue_within_low_trust_boundary(
            &merged,
            company,
            uid(6),
            None
        ));
    }

    #[test]
    fn validator_matrix() {
        let company = uid(1);
        let ok_policy = low_with_boundary(boundary(company, Some(uid(2)), &[]));
        assert!(validate_trust_policy(&ok_policy).is_ok());
        // Opaque remainder preserved: unrelated keys pass.
        let mut with_stages = ok_policy.clone();
        with_stages["stages"] = serde_json::json!([{"anything": true}]);
        assert!(validate_trust_policy(&with_stages).is_ok());
        assert_eq!(
            validate_trust_policy(&serde_json::json!({"trustPreset": "nope"})),
            Err(DENY_UNSUPPORTED_TRUST_PRESET.to_owned())
        );
        assert_eq!(
            validate_trust_policy(&serde_json::json!({"trustPreset": 3})),
            Err(DENY_UNSUPPORTED_TRUST_PRESET.to_owned())
        );
        let bad_guid = low_with_boundary(serde_json::json!({
            "mode": "low_trust_review",
            "rootIssueId": "not-a-guid",
        }));
        assert_eq!(
            validate_trust_policy(&bad_guid),
            Err(DENY_INVALID_LOW_TRUST_BOUNDARY.to_owned())
        );
        let bad_assignment = serde_json::json!({
            "authorizationPolicy": {"assignmentPolicy": {"mode": "bogus"}}
        });
        assert_eq!(
            validate_trust_policy(&bad_assignment),
            Err(DENY_INVALID_AUTHORIZATION_POLICY.to_owned())
        );
        assert!(validate_trust_policy(&serde_json::json!("text")).is_err());
        let unknown_auth_key_ok = serde_json::json!({
            "authorizationPolicy": {"someFutureKey": {"deep": true}}
        });
        assert!(validate_trust_policy(&unknown_auth_key_ok).is_ok());
    }

    #[test]
    fn quarantined_helpers() {
        let stamp = build_low_trust_source_trust(uid(2), Some(uid(3)), Some(uid(4)));
        assert!(is_low_trust_quarantined(Some(&stamp)));
        assert!(!is_low_trust_quarantined(None));
        assert!(!is_low_trust_quarantined(Some(&Value::Null)));
        let doc = serde_json::json!({"body": "secret", "title": "t", "sourceTrust": stamp});
        let redacted = redact_document_value(&doc, true);
        assert_eq!(
            redacted["body"],
            Value::String(LOW_TRUST_QUARANTINED_BODY.to_owned())
        );
        assert_eq!(redacted["title"], Value::Null);
        let kept = redact_document_value(&doc, false);
        assert_eq!(kept["body"], Value::String("secret".to_owned()));
        let comment = sanitize_quarantined_comment(&doc);
        assert_eq!(
            comment["body"],
            Value::String(LOW_TRUST_QUARANTINED_BODY.to_owned())
        );
        assert_eq!(comment["presentation"], Value::Null);
        assert_eq!(comment["metadata"], Value::Null);
        let body_only = redact_quarantined_body(&doc);
        assert_eq!(body_only["title"], Value::String("t".to_owned()));
    }

    // -- async store-backed tests --------------------------------

    async fn seed() -> (Store, Uuid, Uuid, Uuid) {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store.create_company("Co", "CO").await.expect("company");
        let agent = store
            .create_agent(
                company.id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &serde_json::json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        let issue = store
            .create_issue(
                company.id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Issue".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: Some(agent.id),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        (store, company.id, agent.id, issue.id)
    }

    fn ctx(company: Uuid, issue: Uuid) -> IssueTrustContext {
        IssueTrustContext {
            issue_id: issue,
            company_id: company,
            project_id: None,
        }
    }

    #[tokio::test]
    async fn actor_state_unverified_run_fails_closed() {
        let (store, company, agent, issue) = seed().await;
        let bogus_run = uid(77);
        let state = resolve_actor_source_trust_state(
            &store,
            &ctx(company, issue),
            &SourceTrustActor {
                agent_id: Some(agent),
                run_id: Some(bogus_run),
            },
        )
        .await
        .expect("state");
        match state {
            ActorSourceTrustState::UnverifiedRun { source_trust } => {
                assert_eq!(
                    source_trust["preset"],
                    Value::String("low_trust_review".to_owned())
                );
                assert_eq!(
                    source_trust["sourceRunId"],
                    Value::String(bogus_run.to_string())
                );
                assert_eq!(
                    source_trust["sourceAgentId"],
                    Value::String(agent.to_string())
                );
            }
            other => panic!("expected unverified, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn actor_state_board_caller_is_standard() {
        let (store, company, issue) = {
            let (s, c, _a, i) = seed().await;
            (s, c, i)
        };
        let state = resolve_actor_source_trust_state(
            &store,
            &ctx(company, issue),
            &SourceTrustActor {
                agent_id: None,
                run_id: None,
            },
        )
        .await
        .expect("state");
        assert_eq!(state, ActorSourceTrustState::Standard);
    }

    #[tokio::test]
    async fn retain_low_overwrites_forged_snapshot() {
        let (store, company, agent, issue) = seed().await;
        store
            .set_issue_execution_policy(
                company,
                issue,
                &low_with_boundary(boundary(company, Some(issue), &[])),
            )
            .await
            .expect("issue policy");
        let forged = serde_json::json!({
            "executionPolicy": {
                "trustPreset": "low_trust_review",
                "authorizationPolicy": {
                    "trustBoundary": {
                        "mode": "low_trust_review",
                        "companyId": company.to_string(),
                        "rootIssueId": uid(99).to_string(),
                    }
                }
            }
        });
        let (run, _checked) = store
            .enqueue_and_checkout(
                company, agent, issue, "checkout", None, &forged, None, None, None,
            )
            .await
            .expect("checkout");
        // Enqueue strip (L-DB S1.6.4): caller key never persists.
        let snap0 = store
            .get_run_context_snapshot(run.id)
            .await
            .expect("snapshot")
            .expect("snapshot present");
        assert!(
            snap0.get("executionPolicy").is_none(),
            "forge survived enqueue: {snap0}"
        );
        let outcome = resolve_and_retain_run_trust_preset(&store, company, agent, run.id)
            .await
            .expect("retain");
        assert!(matches!(
            outcome.resolution,
            TrustPresetResolution::LowTrustReview { .. }
        ));
        let snap = store
            .get_run_context_snapshot(run.id)
            .await
            .expect("snapshot")
            .expect("snapshot present");
        let policy = snap.get("executionPolicy").expect("retained policy");
        assert_eq!(
            policy["trustPreset"],
            Value::String("low_trust_review".to_owned())
        );
        assert_eq!(
            policy["authorizationPolicy"]["trustBoundary"]["rootIssueId"],
            Value::String(issue.to_string())
        );
    }

    #[tokio::test]
    async fn retain_standard_writes_nothing() {
        let (store, company, agent, issue) = seed().await;
        let (run, _checked) = store
            .enqueue_and_checkout(
                company,
                agent,
                issue,
                "checkout",
                None,
                &serde_json::json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("checkout");
        let outcome = resolve_and_retain_run_trust_preset(&store, company, agent, run.id)
            .await
            .expect("retain");
        assert!(matches!(
            outcome.resolution,
            TrustPresetResolution::Standard { .. }
        ));
        let snap = store
            .get_run_context_snapshot(run.id)
            .await
            .expect("snapshot")
            .expect("snapshot present");
        assert!(
            snap.get("executionPolicy").is_none(),
            "standard wrote policy: {snap}"
        );
    }

    #[tokio::test]
    async fn retain_denied_missing_scope_writes_nothing() {
        let (store, company, agent, issue) = seed().await;
        store
            .set_issue_execution_policy(
                company,
                issue,
                &serde_json::json!({"trustPreset": "low_trust_review"}),
            )
            .await
            .expect("issue policy");
        let (run, _checked) = store
            .enqueue_and_checkout(
                company,
                agent,
                issue,
                "checkout",
                None,
                &serde_json::json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("checkout");
        match resolve_and_retain_run_trust_preset(&store, company, agent, run.id).await {
            Err(RetainError::Denied { reason, .. }) => {
                assert_eq!(reason, DENY_MISSING_LOW_TRUST_BOUNDARY_SCOPE);
            }
            other => panic!("expected denied, got {other:?}"),
        }
        let snap = store
            .get_run_context_snapshot(run.id)
            .await
            .expect("snapshot")
            .expect("snapshot present");
        assert!(snap.get("executionPolicy").is_none());
    }

    #[tokio::test]
    async fn retain_conflict_for_non_running_run() {
        let (store, company, agent, issue) = seed().await;
        let run = store
            .enqueue_wakeup(
                company,
                agent,
                Some(issue),
                "test",
                None,
                &serde_json::json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue");
        match resolve_and_retain_run_trust_preset(&store, company, agent, run.id).await {
            Err(RetainError::Conflict(msg)) => {
                assert_eq!(msg, "Cannot retain policy for an inactive execution");
            }
            other => panic!("expected conflict, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_trust_stamps_only_validated_agent_runs() {
        let (store, company, agent, issue) = seed().await;
        let board = Actor::Board {
            user_id: Uuid::nil(),
            source: crate::auth::BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let board_trust = resolve_document_write_source_trust(&store, &ctx(company, issue), &board)
            .await
            .expect("board trust");
        assert_eq!(board_trust.source_trust, None);
        assert_eq!(board_trust.created_by_run_id, None);

        store
            .set_issue_execution_policy(
                company,
                issue,
                &low_with_boundary(boundary(company, Some(issue), &[])),
            )
            .await
            .expect("issue policy");
        let api_agent = Actor::Agent {
            agent_id: agent,
            company_id: company,
            responsible_user_id: "user-1".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let agent_trust =
            resolve_document_write_source_trust(&store, &ctx(company, issue), &api_agent)
                .await
                .expect("agent trust");
        let stamp = agent_trust.source_trust.expect("quarantined stamp");
        assert_eq!(stamp["sourceIssueId"], Value::String(issue.to_string()));
        assert_eq!(stamp["sourceRunId"], Value::Null);
        assert_eq!(agent_trust.created_by_run_id, None);
    }
}
