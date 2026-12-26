//! Company search and text extraction (W2-02): actor-scoped
//! full-text search over tasks, comments, documents, artifacts,
//! agents and projects, plus literal/URL extraction from
//! readable tasks. Both routes share one rate-limit bucket per
//! company and actor. Read-only: handlers never write.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{Store, StoreError, StoreResult};
use serde_json::{Value, json};
use sqlx::Row;
use time::{Duration as TimeDuration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::services::authorization::{
    DecideAction, DecideActor, DecideResource, decide, names_readable_project, read_scope,
    readable_projects,
};
use crate::services::trust_preset::{
    PolicySource, ResolveCoreInput, TrustPresetResolution, resolve_core_trust_preset,
};

const SEARCH_BOUNDARY_ERROR: &str = "Company search is outside this actor's authorization boundary";
const RATE_LIMIT_MAX: usize = 60;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/search", get(search_handler))
        .route("/api/companies/{cid}/search/extract", get(extract_handler))
}

fn internal_error() -> ApiError {
    ApiError::internal("internal server error")
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message.into())
}

fn search_boundary_error() -> ApiError {
    ApiError::forbidden(SEARCH_BOUNDARY_ERROR.to_owned())
}

/// Shared company gate: signed-in, UUID parse, company access,
/// existence — malformed/missing/inaccessible collapse to the
/// uniform 404 `resource not found` after authentication.
async fn company_gate(state: &AppState, actor: &Actor, cid_raw: &str) -> Result<Uuid, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company_id = Uuid::parse_str(cid_raw.trim()).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company_id)?;
    state
        .store
        .get_company(company_id)
        .await
        .map_err(ApiError::from)?;
    Ok(company_id)
}

/// Agent trust scope plus the company-level project-read
/// decision. Only `Standard` trust proceeds; board local-implicit
/// skips the decision. Any denial is the boundary 403.
pub(crate) async fn resolve_search_scope(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
) -> Result<(), ApiError> {
    match actor {
        Actor::Board {
            source,
            instance_admin,
            ..
        } => {
            if matches!(source, crate::auth::BoardSource::LocalImplicit) {
                return Ok(());
            }
            let principal = board_user_id(actor);
            let inputs = state
                .store
                .load_authorization_inputs(cid, "user", &principal, None, None)
                .await
                .map_err(|_| internal_error())?;
            let decide_actor = DecideActor::Board {
                user_id: Some(principal),
                source: *source,
                is_instance_admin: *instance_admin,
                ignore_instance_admin: false,
            };
            let decision = decide(
                &decide_actor,
                DecideAction::ProjectRead,
                &DecideResource::Company { company_id: cid },
                &inputs,
            );
            if decision.allowed {
                Ok(())
            } else {
                Err(search_boundary_error())
            }
        }
        Actor::Agent {
            agent_id,
            responsible_user_id,
            run_id,
            ..
        } => {
            let permissions = state
                .store
                .get_agent_permissions(*agent_id)
                .await
                .map_err(|_| internal_error())?;
            let mut run_source: Option<PolicySource> = None;
            if let Some(run_id) = run_id {
                let run = state
                    .store
                    .get_run(*run_id)
                    .await
                    .map_err(|_| internal_error())?;
                if run.company_id != cid || run.agent_id != *agent_id {
                    return Err(search_boundary_error());
                }
                let snapshot = state
                    .store
                    .get_run_context_snapshot(*run_id)
                    .await
                    .map_err(|_| internal_error())?;
                let run_policy = snapshot
                    .as_ref()
                    .and_then(|snap| snap.get("executionPolicy"))
                    .filter(|value| value.is_object())
                    .cloned();
                run_source = Some(PolicySource {
                    company_id: Some(cid),
                    policy: run_policy,
                });
            }
            let resolution = resolve_core_trust_preset(&ResolveCoreInput {
                company_id: cid,
                agent: Some(PolicySource {
                    company_id: Some(cid),
                    policy: Some(permissions),
                }),
                project: None,
                workspace_source_project: None,
                issue: None,
                run: run_source,
            });
            if !matches!(resolution, TrustPresetResolution::Standard { .. }) {
                return Err(search_boundary_error());
            }
            let on_behalf = crate::routes_issues::d1_person(responsible_user_id);
            let on_behalf = on_behalf.as_deref();
            let inputs = state
                .store
                .load_authorization_inputs(cid, "agent", &agent_id.to_string(), on_behalf, None)
                .await
                .map_err(|_| internal_error())?;
            let decide_actor = DecideActor::Agent {
                agent_id: agent_id.to_string(),
                company_id: cid,
                on_behalf_of_user_id: on_behalf.map(str::to_owned),
            };
            let decision = decide(
                &decide_actor,
                DecideAction::ProjectRead,
                &DecideResource::Company { company_id: cid },
                &inputs,
            );
            if decision.allowed {
                Ok(())
            } else {
                Err(search_boundary_error())
            }
        }
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn resolve_assignee_user(
    actor: &Actor,
    supplied: Option<&str>,
) -> Result<Option<String>, ApiError> {
    match supplied {
        None => Ok(None),
        Some("me") => match actor {
            Actor::Board { .. } => Ok(Some(board_user_id(actor))),
            _ => Err(ApiError::forbidden(
                "assigneeUserId=me requires board authentication".to_owned(),
            )),
        },
        Some(other) => Ok(Some(other.to_owned())),
    }
}

/// Decode the raw query into ordered pairs (repeats preserved)
/// via a dummy-origin URL, never requested.
fn query_pairs(raw: &str) -> Vec<(String, String)> {
    let mut url = reqwest::Url::parse("http://paperclip.invalid/").expect("dummy origin parses");
    url.set_query(Some(raw));
    url.query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn values_of<'a>(pairs: &'a [(String, String)], key: &str) -> Vec<&'a str> {
    pairs
        .iter()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
        .collect()
}

fn scalar_first<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    values_of(pairs, key).into_iter().next()
}

fn has_bracketed(pairs: &[(String, String)], field: &str) -> bool {
    let prefix = format!("{field}[");
    pairs
        .iter()
        .any(|(key, _)| key.starts_with(&prefix) && key.ends_with(']'))
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn truncate_utf16(text: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if units + width > max_units {
            break;
        }
        units += width;
        out.push(ch);
    }
    out
}

fn parse_hyphenated_uuid(raw: &str) -> Option<Uuid> {
    let text = raw.trim();
    let parts: Vec<&str> = text.split('-').collect();
    if parts.len() != 5
        || parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
        || !text.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-')
    {
        return None;
    }
    Uuid::parse_str(text).ok()
}

fn bracketed_string_error(field: &str) -> ApiError {
    bad_request(format!("{field} must be a string"))
}

fn parse_int_field(
    pairs: &[(String, String)],
    field: &str,
    default: i64,
    min: i64,
    max: i64,
) -> Result<i64, ApiError> {
    if has_bracketed(pairs, field) {
        return Err(bad_request(format!("{field} must be an integer")));
    }
    let Some(raw) = scalar_first(pairs, field) else {
        return Ok(default);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }
    let digits = trimmed.strip_prefix('-').unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad_request(format!("{field} must be an integer")));
    }
    let value: i64 = trimmed
        .parse()
        .map_err(|_| bad_request(format!("{field} must be between {min} and {max}")))?;
    if value < min || value > max {
        return Err(bad_request(format!(
            "{field} must be between {min} and {max}"
        )));
    }
    Ok(value)
}

fn parse_list_field(
    pairs: &[(String, String)],
    field: &str,
    allowed: &[&str],
) -> Result<Vec<String>, ApiError> {
    if has_bracketed(pairs, field) {
        return Err(bad_request(format!(
            "{field} must be a comma-separated string"
        )));
    }
    let mut out: Vec<String> = Vec::new();
    for value in values_of(pairs, field) {
        for part in value.split(',') {
            let item = part.trim();
            if item.is_empty() {
                continue;
            }
            if !allowed.contains(&item) {
                return Err(bad_request(format!(
                    "{field} contains an unsupported value"
                )));
            }
            if !out.iter().any(|existing| existing == item) {
                out.push(item.to_owned());
            }
        }
    }
    Ok(out)
}

fn parse_uuid_field(pairs: &[(String, String)], field: &str) -> Result<Option<Uuid>, ApiError> {
    if has_bracketed(pairs, field) {
        return Err(bracketed_string_error(field));
    }
    let Some(raw) = scalar_first(pairs, field) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    parse_hyphenated_uuid(trimmed)
        .map(Some)
        .ok_or_else(|| bad_request(format!("{field} must be a UUID")))
}

fn parse_scalar_string(
    pairs: &[(String, String)],
    field: &str,
) -> Result<Option<String>, ApiError> {
    if has_bracketed(pairs, field) {
        return Err(bracketed_string_error(field));
    }
    Ok(scalar_first(pairs, field)
        .map(|raw| raw.trim().to_owned())
        .filter(|text| !text.is_empty()))
}

fn within_duration(amount: i64, unit: char) -> TimeDuration {
    match unit {
        'h' => TimeDuration::hours(amount),
        'd' => TimeDuration::days(amount),
        'w' => TimeDuration::weeks(amount),
        _ => TimeDuration::days(amount.saturating_mul(30)),
    }
}

fn parse_updated_within(pairs: &[(String, String)]) -> Result<Option<(i64, char)>, ApiError> {
    let field = "updatedWithin";
    if has_bracketed(pairs, field) {
        return Err(bracketed_string_error(field));
    }
    let Some(raw) = scalar_first(pairs, field) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let invalid =
        || bad_request("updatedWithin must be a duration like 24h, 7d, 4w, or 3m".to_owned());
    let unit = trimmed.chars().last().ok_or_else(invalid)?;
    if !matches!(unit, 'h' | 'd' | 'w' | 'm') {
        return Err(invalid());
    }
    let amount_text = &trimmed[..trimmed.len() - unit.len_utf8()];
    if amount_text.is_empty()
        || amount_text.starts_with('0')
        || !amount_text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(invalid());
    }
    let amount: i64 = amount_text.parse().map_err(|_| invalid())?;
    if !(1..=999).contains(&amount) {
        return Err(invalid());
    }
    Ok(Some((amount, unit)))
}

fn parse_updated_after(pairs: &[(String, String)]) -> Result<Option<OffsetDateTime>, ApiError> {
    let field = "updatedAfter";
    if has_bracketed(pairs, field) {
        return Err(bracketed_string_error(field));
    }
    let Some(raw) = scalar_first(pairs, field) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let invalid = || bad_request("updatedAfter must be a valid date".to_owned());
    if let Ok(instant) =
        OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339)
    {
        return Ok(Some(instant));
    }
    let date_fmt = time::macros::format_description!("[year]-[month]-[day]");
    let date = time::Date::parse(trimmed, &date_fmt).map_err(|_| invalid())?;
    Ok(Some(date.midnight().assume_utc()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchScope {
    All,
    Issues,
    Comments,
    Documents,
    Artifacts,
    Agents,
    Projects,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtractScope {
    All,
    Issues,
    Comments,
    Documents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchSort {
    Relevance,
    Updated,
    Created,
    Priority,
}

impl SearchSort {
    fn as_str(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Updated => "updated",
            Self::Created => "created",
            Self::Priority => "priority",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssigneeAgentFilter {
    Person(Uuid),
    Unassigned,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
struct SearchQuery {
    q: String,
    scope: SearchScope,
    limit: usize,
    offset: usize,
    statuses: Vec<String>,
    display_statuses: Vec<String>,
    priorities: Vec<String>,
    assignee_agent_id: Option<AssigneeAgentFilter>,
    assignee_user_id: Option<String>,
    project_id: Option<Uuid>,
    label_id: Option<Uuid>,
    updated_within: Option<(i64, char)>,
    updated_after: Option<OffsetDateTime>,
    sort: SearchSort,
}

/// A search that is kept, as a status card has them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SavedSearch(SearchQuery);

impl SavedSearch {
    /// Read it from an object with the same fields as the address has.
    pub(crate) fn parse(saved: &Value) -> Result<Self, ApiError> {
        let parts = saved
            .as_object()
            .ok_or_else(|| bad_request("a query must be an object"))?;
        let mut pairs = Vec::new();
        for (key, value) in parts {
            let values = match value {
                Value::Array(values) => values.as_slice(),
                one => std::slice::from_ref(one),
            };
            for value in values {
                let text = match value {
                    // Unassigned is said this way, and nothing else is null.
                    Value::Null if key == "assigneeAgentId" => "null".to_owned(),
                    Value::Null => continue,
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    _ => return Err(bad_request(format!("{key} must be a text or a number"))),
                };
                pairs.push((key.clone(), text));
            }
        }
        parse_search_query(&pairs).map(Self)
    }

    /// With all its fields that say something.
    pub(crate) fn to_json(&self) -> Value {
        let query = &self.0;
        let mut saved = json!({
            "q": query.q,
            "scope": scope_as_str(query.scope),
            "limit": query.limit,
            "offset": query.offset,
            "status": query.statuses,
            "displayStatus": query.display_statuses,
            "priority": query.priorities,
            "sort": query.sort.as_str(),
        });
        match query.assignee_agent_id {
            Some(AssigneeAgentFilter::Person(id)) => saved["assigneeAgentId"] = json!(id),
            Some(AssigneeAgentFilter::Unassigned) => saved["assigneeAgentId"] = Value::Null,
            None => {}
        }
        let mut also = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                saved[key] = value;
            }
        };
        also(
            "assigneeUserId",
            query.assignee_user_id.as_ref().map(|id| json!(id)),
        );
        also("projectId", query.project_id.map(|id| json!(id)));
        also("labelId", query.label_id.map(|id| json!(id)));
        let within = query.updated_within;
        also(
            "updatedWithin",
            within.map(|(amount, unit)| json!(format!("{amount}{unit}"))),
        );
        let after = query.updated_after.map(format_rfc3339_millis);
        also("updatedAfter", after.map(Value::String));
        saved
    }
}

/// Run a kept search for `actor`, whose company was checked.
pub(crate) async fn search_company(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    search: &SavedSearch,
) -> Result<Value, ApiError> {
    let SavedSearch(query) = search;
    let person = query.assignee_user_id.as_deref();
    let now = paperclip_domain::now();
    Box::pin(run_search(state, actor, company, query, person, now)).await
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
struct ExtractQuery {
    contains: String,
    kind_is_url: bool,
    scope: ExtractScope,
    limit: usize,
    offset: usize,
    matches_per_issue: usize,
    statuses: Vec<String>,
    updated_within: Option<(i64, char)>,
    updated_after: Option<OffsetDateTime>,
}

const ISSUE_STATUSES: [&str; 7] = [
    "backlog",
    "todo",
    "in_progress",
    "in_review",
    "done",
    "blocked",
    "cancelled",
];
const DISPLAY_STATUSES: [&str; 8] = [
    "backlog",
    "todo",
    "in_progress",
    "in_review",
    "done",
    "blocked",
    "cancelled",
    "monitoring",
];
const ISSUE_PRIORITIES: [&str; 4] = ["critical", "high", "medium", "low"];

fn parse_search_query(pairs: &[(String, String)]) -> Result<SearchQuery, ApiError> {
    if has_bracketed(pairs, "q") {
        return Err(bracketed_string_error("q"));
    }
    let q = truncate_utf16(
        scalar_first(pairs, "q").map(str::trim).unwrap_or_default(),
        200,
    );
    let scope_text = parse_scalar_string(pairs, "scope")?;
    let scope = match scope_text.as_deref() {
        None | Some("all") => SearchScope::All,
        Some("issues") => SearchScope::Issues,
        Some("comments") => SearchScope::Comments,
        Some("documents") => SearchScope::Documents,
        Some("artifacts") => SearchScope::Artifacts,
        Some("agents") => SearchScope::Agents,
        Some("projects") => SearchScope::Projects,
        Some(_) => {
            return Err(bad_request(
                "scope must be a supported search scope".to_owned(),
            ));
        }
    };
    let limit = parse_int_field(pairs, "limit", 20, 1, 50)? as usize;
    let offset = parse_int_field(pairs, "offset", 0, 0, 200)? as usize;
    let statuses = parse_list_field(pairs, "status", &ISSUE_STATUSES)?;
    let display_statuses = parse_list_field(pairs, "displayStatus", &DISPLAY_STATUSES)?;
    let priorities = parse_list_field(pairs, "priority", &ISSUE_PRIORITIES)?;
    if has_bracketed(pairs, "assigneeAgentId") {
        return Err(bracketed_string_error("assigneeAgentId"));
    }
    let assignee_agent_id = match scalar_first(pairs, "assigneeAgentId") {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.eq_ignore_ascii_case("null") {
                Some(AssigneeAgentFilter::Unassigned)
            } else {
                Some(AssigneeAgentFilter::Person(
                    parse_hyphenated_uuid(trimmed).ok_or_else(|| {
                        bad_request("assigneeAgentId must be a UUID or 'null'".to_owned())
                    })?,
                ))
            }
        }
    };
    let assignee_user_id = parse_scalar_string(pairs, "assigneeUserId")?;
    let project_id = parse_uuid_field(pairs, "projectId")?;
    let label_id = parse_uuid_field(pairs, "labelId")?;
    let updated_within = parse_updated_within(pairs)?;
    let updated_after = parse_updated_after(pairs)?;
    if has_bracketed(pairs, "sort") {
        return Err(bracketed_string_error("sort"));
    }
    let sort = match parse_scalar_string(pairs, "sort")?.as_deref() {
        None | Some("relevance") => SearchSort::Relevance,
        Some("updated") => SearchSort::Updated,
        Some("created") => SearchSort::Created,
        Some("priority") => SearchSort::Priority,
        Some(_) => {
            return Err(bad_request(
                "sort must be relevance, updated, created, or priority".to_owned(),
            ));
        }
    };
    Ok(SearchQuery {
        q,
        scope,
        limit,
        offset,
        statuses,
        display_statuses,
        priorities,
        assignee_agent_id,
        assignee_user_id,
        project_id,
        label_id,
        updated_within,
        updated_after,
        sort,
    })
}

fn parse_extract_query(pairs: &[(String, String)]) -> Result<ExtractQuery, ApiError> {
    if has_bracketed(pairs, "contains") {
        return Err(bracketed_string_error("contains"));
    }
    let contains = scalar_first(pairs, "contains")
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let contains_len = utf16_len(&contains);
    if contains_len < 2 {
        return Err(bad_request(
            "contains must be at least 2 characters".to_owned(),
        ));
    }
    if contains_len > 200 {
        return Err(bad_request(
            "contains must be at most 200 characters".to_owned(),
        ));
    }
    if has_bracketed(pairs, "kind") {
        return Err(bracketed_string_error("kind"));
    }
    let kind_is_url = match parse_scalar_string(pairs, "kind")?.as_deref() {
        None | Some("literal") => false,
        Some("url") => true,
        Some(_) => {
            return Err(bad_request("kind must be literal or url".to_owned()));
        }
    };
    if has_bracketed(pairs, "scope") {
        return Err(bracketed_string_error("scope"));
    }
    let scope = match parse_scalar_string(pairs, "scope")?.as_deref() {
        None | Some("all") => ExtractScope::All,
        Some("issues") => ExtractScope::Issues,
        Some("comments") => ExtractScope::Comments,
        Some("documents") => ExtractScope::Documents,
        Some(_) => {
            return Err(bad_request(
                "scope must be all, issues, comments, or documents".to_owned(),
            ));
        }
    };
    let limit = parse_int_field(pairs, "limit", 100, 1, 200)? as usize;
    let offset = parse_int_field(pairs, "offset", 0, 0, 5000)? as usize;
    let matches_per_issue = parse_int_field(pairs, "matchesPerIssue", 20, 1, 200)? as usize;
    let statuses = parse_list_field(pairs, "status", &ISSUE_STATUSES)?;
    let updated_within = parse_updated_within(pairs)?;
    let updated_after = parse_updated_after(pairs)?;
    if updated_within.is_some() && updated_after.is_some() {
        return Err(bad_request(
            "updatedWithin and updatedAfter cannot be used together".to_owned(),
        ));
    }
    Ok(ExtractQuery {
        contains,
        kind_is_url,
        scope,
        limit,
        offset,
        matches_per_issue,
        statuses,
        updated_within,
        updated_after,
    })
}

#[derive(Debug, Clone)]
struct SearchAdmission {
    remaining: usize,
    retry_after_seconds: Option<u64>,
}

type SearchBuckets = HashMap<(Uuid, bool, String), VecDeque<Instant>>;

fn search_buckets() -> &'static Mutex<SearchBuckets> {
    static BUCKETS: OnceLock<Mutex<SearchBuckets>> = OnceLock::new();
    BUCKETS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn consume_search_limit(
    buckets: &mut SearchBuckets,
    key: (Uuid, bool, String),
    now: Instant,
) -> SearchAdmission {
    buckets.retain(|_, hits| {
        while hits
            .front()
            .is_some_and(|at| now.duration_since(*at) >= RATE_LIMIT_WINDOW)
        {
            hits.pop_front();
        }
        !hits.is_empty()
    });
    let hits = buckets.entry(key).or_default();
    if hits.len() >= RATE_LIMIT_MAX {
        let retry = hits
            .front()
            .map(|oldest| {
                let elapsed = now.duration_since(*oldest).as_secs_f64();
                let wait = (RATE_LIMIT_WINDOW.as_secs_f64() - elapsed).ceil() as u64;
                wait.max(1)
            })
            .unwrap_or(1);
        return SearchAdmission {
            remaining: 0,
            retry_after_seconds: Some(retry),
        };
    }
    hits.push_back(now);
    SearchAdmission {
        remaining: RATE_LIMIT_MAX - hits.len(),
        retry_after_seconds: None,
    }
}

fn consume_search_hit(cid: Uuid, actor: &Actor) -> Result<SearchAdmission, ApiError> {
    let is_agent = matches!(actor, Actor::Agent { .. });
    let principal = match actor {
        Actor::Agent { agent_id, .. } => agent_id.to_string(),
        _ => board_user_id(actor),
    };
    let mut buckets = search_buckets().lock().map_err(|_| internal_error())?;
    Ok(consume_search_limit(
        &mut buckets,
        (cid, is_agent, principal),
        Instant::now(),
    ))
}

/// Count one more search of `actor`, which may be one too many.
pub(crate) fn admit_search(cid: Uuid, actor: &Actor) -> Result<(), ApiError> {
    match consume_search_hit(cid, actor)?.retry_after_seconds {
        None => Ok(()),
        Some(_) => Err(ApiError::too_many_requests("Search rate limit exceeded")),
    }
}

fn success_response(value: Value, remaining: usize) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert("x-ratelimit-limit", HeaderValue::from_static("60"));
    if let Ok(value) = HeaderValue::from_str(&remaining.to_string()) {
        headers.insert("x-ratelimit-remaining", value);
    }
    (StatusCode::OK, headers, Json(value)).into_response()
}

fn rate_limit_response(retry_after_seconds: u64) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert("x-ratelimit-limit", HeaderValue::from_static("60"));
    headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
    if let Ok(value) = HeaderValue::from_str(&retry_after_seconds.to_string()) {
        headers.insert(axum::http::header::RETRY_AFTER, value);
    }
    (
        StatusCode::TOO_MANY_REQUESTS,
        headers,
        Json(json!({
            "error": "Search rate limit exceeded",
            "retryAfterSeconds": retry_after_seconds,
        })),
    )
        .into_response()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IssueFilterField {
    StatusDisplay,
    Priority,
    AssigneeAgent,
    AssigneeUser,
    Project,
    Label,
    UpdatedWithin,
    UpdatedAfter,
    TimeBoth,
}

#[derive(Debug, Clone, Copy)]
struct FilterPass {
    status_display: bool,
    priority: bool,
    assignee_agent: bool,
    assignee_user: bool,
    project: bool,
    label: bool,
    updated_within: bool,
    updated_after: bool,
}

impl FilterPass {
    fn all_except(&self, except: Option<IssueFilterField>) -> bool {
        let skip = |field| {
            except == Some(field)
                || except == Some(IssueFilterField::TimeBoth)
                    && matches!(
                        field,
                        IssueFilterField::UpdatedWithin | IssueFilterField::UpdatedAfter
                    )
        };
        (skip(IssueFilterField::StatusDisplay) || self.status_display)
            && (skip(IssueFilterField::Priority) || self.priority)
            && (skip(IssueFilterField::AssigneeAgent) || self.assignee_agent)
            && (skip(IssueFilterField::AssigneeUser) || self.assignee_user)
            && (skip(IssueFilterField::Project) || self.project)
            && (skip(IssueFilterField::Label) || self.label)
            && (skip(IssueFilterField::UpdatedWithin) || self.updated_within)
            && (skip(IssueFilterField::UpdatedAfter) || self.updated_after)
    }

    fn all(&self) -> bool {
        self.all_except(None)
    }
}

fn priority_rank(priority: &str) -> u8 {
    match priority {
        "critical" => 0,
        "high" => 1,
        "medium" => 2,
        "low" => 3,
        _ => 4,
    }
}

fn cmp_instant_desc(
    left: Option<OffsetDateTime>,
    right: Option<OffsetDateTime>,
) -> std::cmp::Ordering {
    match (left, right) {
        (Some(a), Some(b)) => b.cmp(&a),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn token_hits_in(text: &str, tokens: &[QueryToken]) -> Vec<bool> {
    tokens
        .iter()
        .map(|token| !token_spans_in(text, token).is_empty())
        .collect()
}

fn all_covered(hits: &[bool]) -> bool {
    !hits.is_empty() && hits.iter().all(|hit| *hit)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct ApprovedMemo {
    row: SearchIssue,
    display: String,
    identifier_kind: u8,
    direct_full: bool,
    comment_full: bool,
    document_full: bool,
    combined_full: bool,
    comment_any: bool,
    document_any: bool,
    filters: FilterPass,
    updated_instant: Option<OffsetDateTime>,
}

#[derive(Debug, Clone)]
struct EmittedIssue {
    row: SearchIssue,
    display: String,
    signal: SearchSignals,
    score: i64,
    snippets: Vec<SnippetPiece>,
    anchor: Option<String>,
    created_instant: Option<OffsetDateTime>,
    updated_instant: Option<OffsetDateTime>,
}

#[derive(Debug, Clone)]
struct EmittedArtifact {
    document: SearchDocument,
    issue: SearchIssue,
    score: i64,
    snippets: Vec<SnippetPiece>,
}

enum SearchItem {
    Issue(Box<EmittedIssue>),
    Artifact(Box<EmittedArtifact>),
    Ready {
        value: Value,
        score: i64,
        updated: Option<OffsetDateTime>,
        created: Option<OffsetDateTime>,
        priority_rank: u8,
        id: String,
    },
}

impl SearchItem {
    fn score(&self) -> i64 {
        match self {
            Self::Issue(item) => item.score,
            Self::Artifact(item) => item.score,
            Self::Ready { score, .. } => *score,
        }
    }
    fn updated(&self) -> Option<OffsetDateTime> {
        match self {
            Self::Issue(item) => item.updated_instant,
            Self::Artifact(item) => parse_rfc3339(&item.document.updated_at),
            Self::Ready { updated, .. } => *updated,
        }
    }
    fn created(&self) -> Option<OffsetDateTime> {
        match self {
            Self::Issue(item) => item.created_instant,
            Self::Artifact(item) => parse_rfc3339(&item.document.updated_at),
            Self::Ready { created, .. } => *created,
        }
    }
    fn priority_rank(&self) -> u8 {
        match self {
            Self::Issue(item) => priority_rank(&item.row.priority),
            Self::Artifact(_) => 4,
            Self::Ready { priority_rank, .. } => *priority_rank,
        }
    }
    fn id(&self) -> String {
        match self {
            Self::Issue(item) => item.row.id.clone(),
            Self::Artifact(item) => format!("document:{}", item.document.document_id),
            Self::Ready { id, .. } => id.clone(),
        }
    }
}

fn cmp_search_items(sort: SearchSort, left: &SearchItem, right: &SearchItem) -> std::cmp::Ordering {
    let by_id_desc = right.id().cmp(&left.id());
    match sort {
        SearchSort::Relevance => right
            .score()
            .cmp(&left.score())
            .then_with(|| cmp_instant_desc(left.updated(), right.updated()))
            .then_with(|| by_id_desc),
        SearchSort::Updated => cmp_instant_desc(left.updated(), right.updated())
            .then_with(|| right.score().cmp(&left.score()))
            .then_with(|| by_id_desc),
        SearchSort::Created => cmp_instant_desc(left.created(), right.created())
            .then_with(|| cmp_instant_desc(left.updated(), right.updated()))
            .then_with(|| by_id_desc),
        SearchSort::Priority => left
            .priority_rank()
            .cmp(&right.priority_rank())
            .then_with(|| cmp_instant_desc(left.updated(), right.updated()))
            .then_with(|| right.score().cmp(&left.score()))
            .then_with(|| by_id_desc),
    }
}

fn retain_best(items: &mut Vec<SearchItem>, keep: usize, sort: SearchSort) {
    if items.len() > keep {
        items.sort_by(|a, b| cmp_search_items(sort, a, b));
        items.truncate(keep);
    }
}

fn score_bonuses(
    row: &SearchIssue,
    title_lower: &str,
    normalized: &str,
    tokens: &[QueryToken],
) -> i64 {
    let words = title_words(title_lower);
    let mut bonus: i64 = 0;
    for token in tokens {
        if words.contains(&token.text) {
            bonus += 10;
        }
    }
    let begins_with_phrase = (!normalized.is_empty() && title_lower.starts_with(normalized))
        || tokens
            .iter()
            .filter(|token| token.quoted)
            .any(|token| title_lower.starts_with(&token.text));
    if begins_with_phrase {
        bonus += 30;
    }
    if !matches!(row.status.as_str(), "done" | "cancelled") {
        bonus += 10;
    }
    bonus
}

fn other_type_score(
    public_text_lower: &str,
    title_lower: &str,
    normalized: &str,
    tokens: &[QueryToken],
) -> i64 {
    let mut score: i64 = 0;
    if !normalized.is_empty() && public_text_lower.contains(normalized) {
        score += 90;
    }
    for token in tokens {
        if public_text_lower.contains(&token.text) {
            score += 20;
        }
    }
    if !normalized.is_empty() && title_lower.starts_with(normalized) {
        score += 80;
    }
    score
}

async fn read_project_names(
    store: &Store,
    cid: Uuid,
    ids: &[Uuid],
) -> StoreResult<BTreeMap<Uuid, String>> {
    let mut out: BTreeMap<Uuid, String> = BTreeMap::new();
    for chunk in ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT id, name FROM projects WHERE company_id = ? AND id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            out.insert(
                parse_search_uuid(&req_text(row, "id")?)?,
                req_text(row, "name")?,
            );
        }
    }
    Ok(out)
}

fn scope_as_str(scope: SearchScope) -> &'static str {
    match scope {
        SearchScope::All => "all",
        SearchScope::Issues => "issues",
        SearchScope::Comments => "comments",
        SearchScope::Documents => "documents",
        SearchScope::Artifacts => "artifacts",
        SearchScope::Agents => "agents",
        SearchScope::Projects => "projects",
    }
}

fn extract_scope_as_str(scope: ExtractScope) -> &'static str {
    match scope {
        ExtractScope::All => "all",
        ExtractScope::Issues => "issues",
        ExtractScope::Comments => "comments",
        ExtractScope::Documents => "documents",
    }
}

fn issue_href(prefix: &str, row: &SearchIssue) -> String {
    let segment = row
        .identifier
        .as_deref()
        .filter(|text| !text.is_empty())
        .unwrap_or(&row.id);
    format!(
        "/{}/issues/{}",
        encode_segment(prefix),
        encode_segment(segment)
    )
}

#[allow(clippy::too_many_arguments)]
fn build_issue_snippets(
    row: &SearchIssue,
    sources: &SearchSources,
    tokens: &[QueryToken],
    identifier_kind: u8,
    context_first: bool,
) -> (Vec<SnippetPiece>, Option<String>) {
    let mut pieces: Vec<(SnippetPiece, Option<String>)> = Vec::new();
    if identifier_kind > 0
        && let Some(identifier) = &row.identifier
    {
        let spans: Vec<(usize, usize)> = tokens
            .iter()
            .flat_map(|token| token_spans_in(identifier, token))
            .collect();
        let mut highlights: Vec<(usize, usize)> = spans
            .iter()
            .map(|(start, end)| {
                (
                    utf16_offset_at_byte(identifier, *start),
                    utf16_offset_at_byte(identifier, *end),
                )
            })
            .collect();
        highlights.sort();
        pieces.push((
            SnippetPiece {
                field: "identifier".to_owned(),
                label: "Identifier".to_owned(),
                text: identifier.clone(),
                highlights,
                coverage: tokens.len(),
                source_order: 0,
            },
            None,
        ));
    }
    if let Some(piece) = build_snippet(&row.title, tokens, "title", "Title", 1) {
        pieces.push((piece, None));
    }
    if let Some(description) = &row.description
        && let Some(piece) = build_snippet(description, tokens, "description", "Description", 2)
    {
        pieces.push((piece, None));
    }
    let mut best_comment: Option<(SnippetPiece, String)> = None;
    for comment in &sources.comments {
        if let Some(piece) = build_snippet(&comment.body, tokens, "comment", "Comment", 3) {
            let replace = match &best_comment {
                None => true,
                Some((best, _)) => piece.coverage > best.coverage,
            };
            if replace {
                best_comment = Some((piece, format!("#comment-{}", comment.id)));
            }
        }
    }
    if let Some((piece, anchor)) = best_comment {
        pieces.push((piece, Some(anchor)));
    }
    let mut best_document: Option<(SnippetPiece, String)> = None;
    for document in &sources.documents {
        let title_text = document.title.clone().unwrap_or_default();
        let title_piece = if title_text.is_empty() {
            None
        } else {
            build_snippet(&title_text, tokens, "document", "Document", 4)
        };
        let candidate = match title_piece {
            Some(piece) => Some(piece),
            None => build_snippet(&document.body, tokens, "document", "Document", 4),
        };
        if let Some(piece) = candidate {
            let replace = match &best_document {
                None => true,
                Some((best, _)) => piece.coverage > best.coverage,
            };
            if replace {
                best_document = Some((
                    piece,
                    format!("#document-{}", encode_segment(&document.key)),
                ));
            }
        }
    }
    if let Some((piece, anchor)) = best_document {
        pieces.push((piece, Some(anchor)));
    }

    let chosen: Vec<(SnippetPiece, Option<String>)> = if context_first {
        let mut context: Vec<(SnippetPiece, Option<String>)> = pieces
            .iter()
            .filter(|(piece, _)| piece.field == "comment" || piece.field == "document")
            .cloned()
            .collect();
        context.sort_by(|a, b| {
            b.0.coverage
                .cmp(&a.0.coverage)
                .then_with(|| a.0.source_order.cmp(&b.0.source_order))
        });
        let mut rest: Vec<(SnippetPiece, Option<String>)> = pieces
            .iter()
            .filter(|(piece, _)| piece.field != "comment" && piece.field != "document")
            .cloned()
            .collect();
        rest.sort_by_key(|(piece, _)| piece.source_order);
        context.extend(rest);
        context.into_iter().take(2).collect()
    } else {
        let mut ordered = pieces;
        ordered.sort_by_key(|(piece, _)| piece.source_order);
        ordered.into_iter().take(2).collect()
    };
    let anchor = chosen.first().and_then(|(_, anchor)| anchor.clone());
    let snippets = chosen.into_iter().map(|(piece, _)| piece).collect();
    (snippets, anchor)
}

async fn search_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid_raw).await?;
    resolve_search_scope(&state, &actor, cid).await?;
    let pairs = query_pairs(raw_query.as_deref().unwrap_or_default());
    let query = parse_search_query(&pairs)?;
    let now = paperclip_domain::now();
    let effective_assignee_user = resolve_assignee_user(&actor, query.assignee_user_id.as_deref())?;
    let admission = consume_search_hit(cid, &actor)?;
    if let Some(retry) = admission.retry_after_seconds {
        return Ok(rate_limit_response(retry));
    }
    let value = run_search(
        &state,
        &actor,
        cid,
        &query,
        effective_assignee_user.as_deref(),
        now,
    )
    .await?;
    Ok(success_response(value, admission.remaining))
}

#[allow(clippy::too_many_arguments)]
async fn run_search(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    query: &SearchQuery,
    effective_assignee_user: Option<&str>,
    now: OffsetDateTime,
) -> Result<Value, ApiError> {
    let store = &state.store;
    let prefix = store
        .get_company(cid)
        .await
        .map(|company| {
            if company.issue_prefix.trim().is_empty() {
                "company".to_owned()
            } else {
                company.issue_prefix.clone()
            }
        })
        .map_err(|_| internal_error())?;
    let normalized = normalize_query(&query.q);
    let tokens = tokenize_query(&normalized);
    let browse = tokens.is_empty() && normalized.is_empty();
    let filter_active = !query.statuses.is_empty()
        || !query.display_statuses.is_empty()
        || !query.priorities.is_empty()
        || query.assignee_agent_id.is_some()
        || query.assignee_user_id.is_some()
        || query.project_id.is_some()
        || query.label_id.is_some()
        || query.updated_within.is_some()
        || query.updated_after.is_some();
    let within_cutoff = query
        .updated_within
        .map(|(amount, unit)| now - within_duration(amount, unit));
    let keep = query.offset + query.limit + 1;
    let is_agent = matches!(actor, Actor::Agent { .. });

    let mut items: Vec<SearchItem> = Vec::new();
    let mut fallback_items: Vec<EmittedIssue> = Vec::new();
    let mut memos: Vec<ApprovedMemo> = Vec::new();
    let mut issue_count: u64 = 0;
    let mut comment_count: u64 = 0;
    let mut document_count: u64 = 0;
    let mut artifact_count: u64 = 0;
    let mut agent_count: u64 = 0;
    let mut project_count: u64 = 0;
    let mut emitted_issue_count: u64 = 0;
    let mut facet_status: BTreeMap<String, u64> = BTreeMap::new();
    let mut facet_display: BTreeMap<String, u64> = BTreeMap::new();
    let mut facet_priority: BTreeMap<String, u64> = BTreeMap::new();
    let mut facet_agent: BTreeMap<String, u64> = BTreeMap::new();
    let mut facet_user: BTreeMap<String, u64> = BTreeMap::new();
    let mut facet_project: BTreeMap<String, u64> = BTreeMap::new();
    let mut facet_label: BTreeMap<String, u64> = BTreeMap::new();
    let mut facet_within: [u64; 4] = [0; 4];
    let projects = readable_projects(store, actor, cid).await?;

    let typo_token: Option<&QueryToken> =
        if tokens.len() == 1 && !tokens[0].quoted && tokens[0].text.chars().count() >= 5 {
            tokens.first()
        } else {
            None
        };

    let mut cursor: Option<Uuid> = None;
    loop {
        let page = read_search_issues(store, cid, cursor)
            .await
            .map_err(|_| internal_error())?;
        if page.is_empty() {
            break;
        }
        cursor = page.last().and_then(|row| Uuid::parse_str(&row.id).ok());
        let readable = readable_search_issues(state, actor, cid, &page).await?;
        let approved: Vec<SearchIssue> = page
            .into_iter()
            .filter(|row| Uuid::parse_str(&row.id).is_ok_and(|id| readable.contains(&id)))
            .collect();
        let approved_ids: Vec<Uuid> = approved
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        // Only words are looked for in comments and documents.
        let mut sources = match browse {
            true => BTreeMap::new(),
            false => read_search_sources(store, cid, &approved_ids)
                .await
                .map_err(|_| internal_error())?,
        };
        retain_agent_readable_sources(&mut sources, is_agent);
        let signals = read_search_signals(store, cid, &approved_ids)
            .await
            .map_err(|_| internal_error())?;

        let labels = store.labels_of_tasks(&approved_ids).await?;

        for row in &approved {
            let Ok(id) = Uuid::parse_str(&row.id) else {
                continue;
            };
            let labels = labels.get(&id).map(Vec::as_slice).unwrap_or_default();
            let labels: Vec<&str> = labels.iter().filter_map(|one| one["id"].as_str()).collect();
            let mut redacted = row.clone();
            // The filter, the counts and the results all read this copy.
            if !names_readable_project(&projects, row.project_id.as_deref()) {
                redacted.project_id = None;
            }
            redacted.title = paperclip_domain::redaction::redact_text(&row.title);
            redacted.description = row
                .description
                .as_ref()
                .map(|text| paperclip_domain::redaction::redact_text(text));
            let signal = signals.get(&id).cloned().unwrap_or_default();
            let display = display_status_of(&redacted, Some(&signal));
            let updated_instant = parse_rfc3339(&redacted.updated_at);
            let filters = FilterPass {
                status_display: (query.statuses.is_empty()
                    || query.statuses.contains(&redacted.status))
                    && (query.display_statuses.is_empty()
                        || query.display_statuses.contains(&display)),
                priority: query.priorities.is_empty()
                    || query.priorities.contains(&redacted.priority),
                assignee_agent: match &query.assignee_agent_id {
                    None => true,
                    Some(AssigneeAgentFilter::Person(agent_id)) => {
                        redacted.assignee_agent_id.as_deref() == Some(agent_id.to_string().as_str())
                    }
                    Some(AssigneeAgentFilter::Unassigned) => {
                        redacted.assignee_agent_id.is_none() && redacted.assignee_user_id.is_none()
                    }
                },
                assignee_user: match effective_assignee_user {
                    None => true,
                    Some(user) => redacted.assignee_user_id.as_deref() == Some(user),
                },
                project: query.project_id.is_none_or(|project| {
                    redacted
                        .project_id
                        .as_deref()
                        .and_then(|text| Uuid::parse_str(text).ok())
                        == Some(project)
                }),
                label: query
                    .label_id
                    .is_none_or(|label| labels.contains(&label.to_string().as_str())),
                updated_within: within_cutoff
                    .is_none_or(|cutoff| updated_instant.is_some_and(|instant| instant >= cutoff)),
                updated_after: query
                    .updated_after
                    .is_none_or(|after| updated_instant.is_some_and(|instant| instant >= after)),
            };
            let empty_sources = SearchSources::default();
            let row_sources = sources.get(&id).unwrap_or(&empty_sources);
            let title_hits = token_hits_in(&redacted.title, &tokens);
            let desc_hits: Vec<bool> = match &redacted.description {
                Some(text) => token_hits_in(text, &tokens),
                None => vec![false; tokens.len()],
            };
            let mut direct_hits = vec![false; tokens.len()];
            let mut comment_hits = vec![false; tokens.len()];
            let mut document_hits = vec![false; tokens.len()];
            for index in 0..tokens.len() {
                direct_hits[index] = title_hits[index] || desc_hits[index];
                comment_hits[index] = row_sources
                    .comments
                    .iter()
                    .any(|comment| !token_spans_in(&comment.body, &tokens[index]).is_empty());
                document_hits[index] = row_sources.documents.iter().any(|document| {
                    !token_spans_in(&document.body, &tokens[index]).is_empty()
                        || document
                            .title
                            .as_ref()
                            .is_some_and(|title| !token_spans_in(title, &tokens[index]).is_empty())
                });
            }
            let identifier_kind = identifier_match_kind(redacted.identifier.as_deref(), &tokens);
            let direct_full = all_covered(&direct_hits);
            let comment_full = all_covered(&comment_hits);
            let document_full = all_covered(&document_hits);
            let combined_full = (0..tokens.len())
                .all(|index| direct_hits[index] || comment_hits[index] || document_hits[index])
                && !tokens.is_empty();
            let comment_any = comment_hits.iter().any(|hit| *hit);
            let document_any = document_hits.iter().any(|hit| *hit);
            let memo = ApprovedMemo {
                row: redacted.clone(),
                display: display.clone(),
                identifier_kind,
                direct_full,
                comment_full,
                document_full,
                combined_full,
                comment_any,
                document_any,
                filters,
                updated_instant,
            };
            memos.push(memo.clone());

            if !(tokens.is_empty() && !filter_active) {
                let facet_scope_match = if browse {
                    true
                } else {
                    match query.scope {
                        SearchScope::Issues => identifier_kind > 0 || direct_full,
                        SearchScope::Comments => {
                            comment_any && (combined_full || identifier_kind > 0)
                        }
                        SearchScope::Documents => {
                            document_any && (combined_full || identifier_kind > 0)
                        }
                        _ => identifier_kind > 0 || combined_full,
                    }
                };
                if facet_scope_match {
                    if filters.all_except(Some(IssueFilterField::StatusDisplay)) {
                        *facet_status.entry(redacted.status.clone()).or_default() += 1;
                        *facet_display.entry(display.clone()).or_default() += 1;
                    }
                    if filters.all_except(Some(IssueFilterField::Priority)) {
                        *facet_priority.entry(redacted.priority.clone()).or_default() += 1;
                    }
                    if filters.all_except(Some(IssueFilterField::AssigneeAgent))
                        && let Some(agent) = &redacted.assignee_agent_id
                    {
                        *facet_agent.entry(agent.clone()).or_default() += 1;
                    }
                    if filters.all_except(Some(IssueFilterField::AssigneeUser))
                        && let Some(user) = &redacted.assignee_user_id
                    {
                        *facet_user.entry(user.clone()).or_default() += 1;
                    }
                    if filters.all_except(Some(IssueFilterField::Project))
                        && let Some(project) = &redacted.project_id
                    {
                        *facet_project.entry(project.clone()).or_default() += 1;
                    }
                    if filters.all_except(Some(IssueFilterField::Label)) {
                        for label in &labels {
                            *facet_label.entry((*label).to_owned()).or_default() += 1;
                        }
                    }
                    if filters.all_except(Some(IssueFilterField::TimeBoth))
                        && let Some(instant) = updated_instant
                    {
                        let windows = [
                            TimeDuration::hours(24),
                            TimeDuration::days(7),
                            TimeDuration::days(30),
                            TimeDuration::days(90),
                        ];
                        for (index, window) in windows.iter().enumerate() {
                            if instant >= now - *window {
                                facet_within[index] += 1;
                            }
                        }
                    }
                }
            }

            if browse {
                if filter_active
                    && matches!(query.scope, SearchScope::All | SearchScope::Issues)
                    && filters.all()
                {
                    issue_count += 1;
                    emitted_issue_count += 1;
                    items.push(SearchItem::Issue(Box::new(EmittedIssue {
                        row: redacted.clone(),
                        display: display.clone(),
                        signal: signal.clone(),
                        score: 0,
                        snippets: Vec::new(),
                        anchor: None,
                        created_instant: parse_rfc3339(&redacted.created_at),
                        updated_instant,
                    })));
                    retain_best(&mut items, keep, query.sort);
                }
            } else {
                if filters.all() {
                    if matches!(query.scope, SearchScope::All | SearchScope::Issues)
                        && (identifier_kind > 0 || direct_full)
                    {
                        issue_count += 1;
                    }
                    if matches!(query.scope, SearchScope::All | SearchScope::Comments)
                        && comment_full
                    {
                        comment_count += 1;
                    }
                    if matches!(query.scope, SearchScope::All | SearchScope::Documents)
                        && document_full
                    {
                        document_count += 1;
                    }
                }
                let emitted = filters.all()
                    && match query.scope {
                        SearchScope::All => identifier_kind > 0 || combined_full,
                        SearchScope::Issues => identifier_kind > 0 || direct_full,
                        SearchScope::Comments => {
                            comment_any && (combined_full || identifier_kind > 0)
                        }
                        SearchScope::Documents => {
                            document_any && (combined_full || identifier_kind > 0)
                        }
                        _ => false,
                    };
                if emitted {
                    emitted_issue_count += 1;
                    let title_lower = collapse_whitespace(&redacted.title.to_lowercase());
                    let mut score: i64 = if identifier_kind == 2 {
                        8000
                    } else if identifier_kind == 1 {
                        7000
                    } else if title_lower == normalized
                        || (tokens.len() == 1 && title_lower == tokens[0].text)
                    {
                        6000
                    } else if ((!normalized.is_empty() && title_lower.contains(&normalized))
                        || tokens
                            .iter()
                            .filter(|token| token.quoted)
                            .any(|token| title_lower.contains(&token.text)))
                        && all_covered(&title_hits)
                    {
                        5000
                    } else if all_covered(&title_hits) {
                        4000
                    } else if direct_full {
                        3000
                    } else if comment_full || document_full {
                        2000
                    } else {
                        0
                    };
                    score += score_bonuses(&redacted, &title_lower, &normalized, &tokens);
                    let context_first = !(direct_full || identifier_kind > 0);
                    let (mut snippets, anchor) = build_issue_snippets(
                        &redacted,
                        row_sources,
                        &tokens,
                        identifier_kind,
                        context_first,
                    );
                    if snippets.is_empty() {
                        snippets.push(SnippetPiece {
                            field: "title".to_owned(),
                            label: "Title".to_owned(),
                            text: collapse_whitespace(&redacted.title),
                            highlights: Vec::new(),
                            coverage: 0,
                            source_order: 1,
                        });
                    }
                    items.push(SearchItem::Issue(Box::new(EmittedIssue {
                        row: redacted.clone(),
                        display: display.clone(),
                        signal: signal.clone(),
                        score,
                        snippets,
                        anchor,
                        created_instant: parse_rfc3339(&redacted.created_at),
                        updated_instant,
                    })));
                    retain_best(&mut items, keep, query.sort);
                } else if let Some(token) = typo_token
                    && matches!(query.scope, SearchScope::All | SearchScope::Issues)
                    && filters.all()
                {
                    let words = title_words(&collapse_whitespace(&redacted.title.to_lowercase()));
                    if words
                        .iter()
                        .any(|word| word != &token.text && within_one_edit(word, &token.text))
                    {
                        let mut score: i64 = 1000;
                        score += score_bonuses(
                            &redacted,
                            &collapse_whitespace(&redacted.title.to_lowercase()),
                            &normalized,
                            &tokens,
                        );
                        fallback_items.push(EmittedIssue {
                            row: redacted.clone(),
                            display: display.clone(),
                            signal: signal.clone(),
                            score,
                            snippets: vec![SnippetPiece {
                                field: "title".to_owned(),
                                label: "Title".to_owned(),
                                text: collapse_whitespace(&redacted.title),
                                highlights: Vec::new(),
                                coverage: 0,
                                source_order: 1,
                            }],
                            anchor: None,
                            created_instant: parse_rfc3339(&redacted.created_at),
                            updated_instant,
                        });
                    }
                }

                if matches!(query.scope, SearchScope::All | SearchScope::Artifacts)
                    && !normalized.is_empty()
                    && filters.all()
                {
                    for document in &row_sources.documents {
                        let agent_touched = document.created_by_agent_id.is_some()
                            || document.updated_by_agent_id.is_some();
                        if !agent_touched
                            || matches!(
                                document.key.as_str(),
                                "continuation-summary" | "pipeline-case-body"
                            )
                        {
                            continue;
                        }
                        let doc_title_lower =
                            document.title.as_deref().unwrap_or_default().to_lowercase();
                        let doc_body_lower = document.body.to_lowercase();
                        let identifier_lower = redacted
                            .identifier
                            .as_deref()
                            .unwrap_or_default()
                            .to_lowercase();
                        let issue_title_lower = redacted.title.to_lowercase();
                        let phrase_hit = doc_title_lower.contains(&normalized)
                            || doc_body_lower.contains(&normalized)
                            || (!identifier_lower.is_empty()
                                && identifier_lower.contains(&normalized))
                            || issue_title_lower.contains(&normalized);
                        if !phrase_hit {
                            continue;
                        }
                        artifact_count += 1;
                        let public_text = format!(
                            "{} {} {} {}",
                            doc_title_lower, doc_body_lower, identifier_lower, issue_title_lower
                        );
                        let score =
                            other_type_score(&public_text, &doc_title_lower, &normalized, &tokens);
                        let snippet =
                            build_snippet(&document.body, &tokens, "artifact", "Artifact", 0)
                                .or_else(|| {
                                    document.title.as_deref().and_then(|title| {
                                        build_snippet(title, &tokens, "artifact", "Artifact", 0)
                                    })
                                });
                        items.push(SearchItem::Artifact(Box::new(EmittedArtifact {
                            document: document.clone(),
                            issue: redacted.clone(),
                            score,
                            snippets: snippet.into_iter().collect(),
                        })));
                        retain_best(&mut items, keep, query.sort);
                    }
                }
            }
        }
        if cursor.is_none() {
            break;
        }
    }

    if emitted_issue_count == 0 && !fallback_items.is_empty() {
        issue_count += fallback_items.len() as u64;
        emitted_issue_count += fallback_items.len() as u64;
        items.extend(
            fallback_items
                .into_iter()
                .map(|item| SearchItem::Issue(Box::new(item))),
        );
    }

    if !filter_active
        && matches!(query.scope, SearchScope::All | SearchScope::Agents)
        && !tokens.is_empty()
    {
        let mut agent_cursor: Option<Uuid> = None;
        loop {
            let page = read_search_agents(store, cid, agent_cursor)
                .await
                .map_err(|_| internal_error())?;
            if page.is_empty() {
                break;
            }
            agent_cursor = page.last().and_then(|row| Uuid::parse_str(&row.id).ok());
            for agent in &page {
                let name_text = agent.name.clone().unwrap_or_default();
                let role_text = agent.role.clone().unwrap_or_default();
                let capabilities_text = paperclip_domain::redaction::redact_text(
                    agent.capabilities.as_deref().unwrap_or_default(),
                );
                let fields = [&name_text, &role_text, &capabilities_text];
                let any_hit = fields.iter().any(|text| {
                    tokens
                        .iter()
                        .any(|token| !token_spans_in(text, token).is_empty())
                }) || fields
                    .iter()
                    .any(|text| text.to_lowercase().contains(&normalized));
                if !any_hit {
                    continue;
                }
                agent_count += 1;
                let public_text = fields
                    .iter()
                    .map(|text| text.to_lowercase())
                    .collect::<Vec<_>>()
                    .join(" ");
                let score = other_type_score(
                    &public_text,
                    &name_text.to_lowercase(),
                    &normalized,
                    &tokens,
                );
                let snippet = fields
                    .iter()
                    .find_map(|text| build_snippet(text, &tokens, "agent", "Agent", 0))
                    .into_iter()
                    .collect::<Vec<_>>();
                let title = if name_text.is_empty() {
                    agent.id.clone()
                } else {
                    name_text.clone()
                };
                items.push(SearchItem::Ready {
                    value: json!({
                        "id": agent.id,
                        "type": "agent",
                        "score": score,
                        "title": title,
                        "href": format!("/{}/agents/{}", encode_segment(&prefix), encode_segment(&agent.id)),
                        "matchedFields": ["agent"],
                        "sourceLabel": "Agent",
                        "snippet": snippet.first().map(|piece| piece.text.clone()),
                        "snippets": snippet.iter().map(snippet_json).collect::<Vec<_>>(),
                        "issue": null,
                        "artifact": null,
                        "updatedAt": rfc3339_json(&agent.updated_at),
                        "previewImageUrl": null,
                    }),
                    score,
                    updated: parse_rfc3339(&agent.updated_at),
                    created: parse_rfc3339(&agent.created_at),
                    priority_rank: 4,
                    id: agent.id.clone(),
                });
                retain_best(&mut items, keep, query.sort);
            }
            if agent_cursor.is_none() {
                break;
            }
        }
    }

    if !filter_active
        && matches!(query.scope, SearchScope::All | SearchScope::Projects)
        && !tokens.is_empty()
    {
        let mut project_cursor: Option<Uuid> = None;
        loop {
            let page = read_search_projects(store, cid, project_cursor)
                .await
                .map_err(|_| internal_error())?;
            if page.is_empty() {
                break;
            }
            project_cursor = page.last().and_then(|row| Uuid::parse_str(&row.id).ok());
            let page_ids: Vec<Uuid> = page
                .iter()
                .filter_map(|row| Uuid::parse_str(&row.id).ok())
                .collect();
            let readable_projects =
                crate::services::skill_access::readable_project_ids(store, actor, cid, &page_ids)
                    .await
                    .map_err(ApiError::from)?;
            for project in &page {
                let Ok(project_id) = Uuid::parse_str(&project.id) else {
                    continue;
                };
                if !readable_projects.contains(&project_id) {
                    continue;
                }
                let name_text = paperclip_domain::redaction::redact_text(&project.name);
                let desc_text = paperclip_domain::redaction::redact_text(
                    project.description.as_deref().unwrap_or_default(),
                );
                let fields = [&name_text, &desc_text];
                let any_hit = fields.iter().any(|text| {
                    tokens
                        .iter()
                        .any(|token| !token_spans_in(text, token).is_empty())
                }) || fields
                    .iter()
                    .any(|text| text.to_lowercase().contains(&normalized));
                if !any_hit {
                    continue;
                }
                project_count += 1;
                let public_text = fields
                    .iter()
                    .map(|text| text.to_lowercase())
                    .collect::<Vec<_>>()
                    .join(" ");
                let score = other_type_score(
                    &public_text,
                    &name_text.to_lowercase(),
                    &normalized,
                    &tokens,
                );
                let snippet = fields
                    .iter()
                    .find_map(|text| build_snippet(text, &tokens, "project", "Project", 0))
                    .into_iter()
                    .collect::<Vec<_>>();
                items.push(SearchItem::Ready {
                    value: json!({
                        "id": project.id,
                        "type": "project",
                        "score": score,
                        "title": name_text,
                        "href": format!("/{}/projects/{}", encode_segment(&prefix), encode_segment(&project.id)),
                        "matchedFields": ["project"],
                        "sourceLabel": "Project",
                        "snippet": snippet.first().map(|piece| piece.text.clone()),
                        "snippets": snippet.iter().map(snippet_json).collect::<Vec<_>>(),
                        "issue": null,
                        "artifact": null,
                        "updatedAt": rfc3339_json(&project.updated_at),
                        "previewImageUrl": null,
                    }),
                    score,
                    updated: parse_rfc3339(&project.updated_at),
                    created: parse_rfc3339(&project.created_at),
                    priority_rank: 4,
                    id: project.id.clone(),
                });
                retain_best(&mut items, keep, query.sort);
            }
            if project_cursor.is_none() {
                break;
            }
        }
    }

    items.sort_by(|a, b| cmp_search_items(query.sort, a, b));
    let total_emitted = emitted_issue_count + artifact_count + agent_count + project_count;
    let has_more = total_emitted > (query.offset + query.limit) as u64;
    let page_slice: Vec<SearchItem> = items
        .into_iter()
        .skip(query.offset)
        .take(query.limit)
        .collect();

    let page_issue_roots: Vec<SearchIssue> = page_slice
        .iter()
        .filter_map(|item| match item {
            SearchItem::Issue(issue) => Some(issue.row.clone()),
            _ => None,
        })
        .collect();
    let glyph_map = build_page_glyphs(state, actor, cid, &page_issue_roots).await?;

    let artifact_project_ids: Vec<Uuid> = page_slice
        .iter()
        .filter_map(|item| match item {
            SearchItem::Artifact(artifact) => artifact
                .issue
                .project_id
                .as_deref()
                .and_then(|text| Uuid::parse_str(text).ok()),
            _ => None,
        })
        .collect();
    let project_names = read_project_names(store, cid, &artifact_project_ids)
        .await
        .map_err(|_| internal_error())?;

    let mut results: Vec<Value> = Vec::with_capacity(page_slice.len());
    for item in &page_slice {
        results.push(render_search_item(
            item,
            &prefix,
            &glyph_map,
            &project_names,
        ));
    }

    let zero_results = if total_emitted == 0 && filter_active {
        Some(build_zero_results(query, &memos, &tokens))
    } else {
        None
    };

    let facet_counts = |map: &BTreeMap<String, u64>| -> Value {
        let mut object = serde_json::Map::new();
        for (key, count) in map {
            object.insert(key.clone(), json!(count));
        }
        Value::Object(object)
    };
    let (within_json, facets_empty) = if tokens.is_empty() && !filter_active {
        (json!({}), true)
    } else {
        (
            json!({
                "24h": facet_within[0],
                "7d": facet_within[1],
                "30d": facet_within[2],
                "90d": facet_within[3],
            }),
            false,
        )
    };
    let empty_object = || json!({});
    Ok(json!({
        "query": query.q,
        "normalizedQuery": normalized,
        "scope": scope_as_str(query.scope),
        "sort": query.sort.as_str(),
        "limit": query.limit,
        "offset": query.offset,
        "results": results,
        "countsByType": {
            "issue": issue_count,
            "comment": comment_count,
            "document": document_count,
            "artifact": artifact_count,
            "agent": agent_count,
            "project": project_count,
        },
        "filterOptionCounts": {
            "status": if facets_empty { empty_object() } else { facet_counts(&facet_status) },
            "displayStatus": if facets_empty { empty_object() } else { facet_counts(&facet_display) },
            "priority": if facets_empty { empty_object() } else { facet_counts(&facet_priority) },
            "assigneeAgentId": if facets_empty { empty_object() } else { facet_counts(&facet_agent) },
            "assigneeUserId": if facets_empty { empty_object() } else { facet_counts(&facet_user) },
            "projectId": if facets_empty { empty_object() } else { facet_counts(&facet_project) },
            "labelId": if facets_empty { empty_object() } else { facet_counts(&facet_label) },
            "updatedWithin": within_json,
        },
        "zeroResults": zero_results,
        "hasMore": has_more,
    }))
}

fn snippet_json(piece: &SnippetPiece) -> Value {
    json!({
        "field": piece.field,
        "label": piece.label,
        "text": piece.text,
        "highlights": piece
            .highlights
            .iter()
            .map(|(start, end)| json!({"start": start, "end": end}))
            .collect::<Vec<_>>(),
    })
}

async fn build_page_glyphs(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    roots: &[SearchIssue],
) -> Result<BTreeMap<Uuid, Option<SearchGlyph>>, ApiError> {
    let mut out: BTreeMap<Uuid, Option<SearchGlyph>> = BTreeMap::new();
    let blocked: Vec<SearchIssue> = roots
        .iter()
        .filter(|row| row.status == "blocked")
        .cloned()
        .collect();
    if blocked.is_empty() {
        return Ok(out);
    }
    let store = &state.store;
    let root_ids: Vec<Uuid> = blocked
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.id).ok())
        .collect();
    let edges = read_blocker_edges(store, cid, &root_ids)
        .await
        .map_err(|_| internal_error())?;
    let blocker_ids: BTreeSet<Uuid> = edges.values().flatten().copied().collect();
    let blocker_vec: Vec<Uuid> = blocker_ids.iter().copied().collect();
    let blocker_rows = read_search_issues_by_ids(store, cid, &blocker_vec)
        .await
        .map_err(|_| internal_error())?;
    let child_rows = read_search_issue_children(store, cid, &blocker_vec)
        .await
        .map_err(|_| internal_error())?;
    let mut universe: Vec<SearchIssue> = blocker_rows.clone();
    universe.extend(child_rows.iter().cloned());
    universe.extend(blocked.iter().cloned());
    let readable = readable_search_issues(state, actor, cid, &universe).await?;
    let mut rows_map: BTreeMap<Uuid, SearchIssue> = BTreeMap::new();
    for row in &universe {
        if let Ok(id) = Uuid::parse_str(&row.id) {
            rows_map.insert(id, row.clone());
        }
    }
    let signal_ids: Vec<Uuid> = rows_map.keys().copied().collect();
    let signals = read_search_signals(store, cid, &signal_ids)
        .await
        .map_err(|_| internal_error())?;
    let mut children: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    // Children map needs parent ids; reload minimal parent links.
    let child_links = read_child_links(store, cid, &blocker_vec)
        .await
        .map_err(|_| internal_error())?;
    for (parent, child) in child_links {
        children.entry(parent).or_default().push(child);
    }
    for root in &blocked {
        let glyph = build_search_glyph(root, &edges, &rows_map, &signals, &readable, &children);
        if let Ok(id) = Uuid::parse_str(&root.id) {
            out.insert(id, glyph);
        }
    }
    Ok(out)
}

async fn read_child_links(
    store: &Store,
    cid: Uuid,
    parent_ids: &[Uuid],
) -> StoreResult<Vec<(Uuid, Uuid)>> {
    let mut out = Vec::new();
    for chunk in parent_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT id, parent_id FROM issues \
             WHERE company_id = ? AND parent_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            if let (Ok(child), Some(parent_text)) = (
                Uuid::parse_str(&req_text(row, "id")?),
                opt_text(row, "parent_id")?,
            ) && let Ok(parent) = Uuid::parse_str(&parent_text)
            {
                out.push((parent, child));
            }
        }
    }
    Ok(out)
}

fn render_search_item(
    item: &SearchItem,
    prefix: &str,
    glyph_map: &BTreeMap<Uuid, Option<SearchGlyph>>,
    project_names: &BTreeMap<Uuid, String>,
) -> Value {
    match item {
        SearchItem::Issue(issue) => {
            let row = &issue.row;
            let id = Uuid::parse_str(&row.id).unwrap_or(Uuid::nil());
            let glyph = glyph_map.get(&id).and_then(|glyph| glyph.as_ref());
            let unresolved = glyph.map_or(0, |glyph| glyph.unresolved);
            let external =
                external_conversation_state(row, Some(&issue.signal), &issue.display, unresolved);
            let title = match &row.identifier {
                Some(identifier) if !identifier.is_empty() => {
                    format!("{identifier} {}", row.title)
                }
                _ => row.title.clone(),
            };
            let mut matched_fields: Vec<String> = Vec::new();
            for piece in &issue.snippets {
                if !matched_fields.contains(&piece.field) {
                    matched_fields.push(piece.field.clone());
                }
            }
            let href = format!(
                "{}{}",
                issue_href(prefix, row),
                issue.anchor.as_deref().unwrap_or_default()
            );
            json!({
                "id": row.id,
                "type": "issue",
                "score": issue.score,
                "title": title,
                "href": href,
                "matchedFields": matched_fields,
                "sourceLabel": issue.snippets.first().map(|piece| piece.label.clone()),
                "snippet": issue.snippets.first().map(|piece| piece.text.clone()),
                "snippets": issue.snippets.iter().map(snippet_json).collect::<Vec<_>>(),
                "issue": {
                    "id": row.id,
                    "identifier": row.identifier,
                    "title": row.title,
                    "status": row.status,
                    "displayStatus": issue.display,
                    "externalConversationState": external,
                    "blockerAttention": glyph.map(SearchGlyph::to_json),
                    "priority": row.priority,
                    "assigneeAgentId": row.assignee_agent_id,
                    "assigneeUserId": row.assignee_user_id,
                    "projectId": row.project_id,
                    "updatedAt": rfc3339_json(&row.updated_at),
                },
                "artifact": null,
                "updatedAt": rfc3339_json(&row.updated_at),
                "previewImageUrl": null,
            })
        }
        SearchItem::Artifact(artifact) => {
            let document = &artifact.document;
            let issue = &artifact.issue;
            let artifact_id = format!("document:{}", document.document_id);
            let project_id_parsed = issue
                .project_id
                .as_deref()
                .and_then(|text| Uuid::parse_str(text).ok());
            let project_name = project_id_parsed
                .and_then(|id| project_names.get(&id))
                .cloned();
            json!({
                "id": artifact_id,
                "type": "artifact",
                "score": artifact.score,
                "title": document.title.clone().unwrap_or_else(|| document.key.clone()),
                "href": format!("{}#document-{}", issue_href(prefix, issue), encode_segment(&document.key)),
                "matchedFields": ["artifact"],
                "sourceLabel": "Artifact",
                "snippet": artifact.snippets.first().map(|piece| piece.text.clone()),
                "snippets": artifact.snippets.iter().map(snippet_json).collect::<Vec<_>>(),
                "issue": null,
                "artifact": {
                    "id": artifact_id,
                    "source": "document",
                    "mediaKind": "document",
                    "issueId": issue.id,
                    "issueIdentifier": issue.identifier.clone().unwrap_or_else(|| issue.id.clone()),
                    "issueTitle": issue.title,
                    "projectId": issue.project_id,
                    "projectName": project_name,
                    "updatedAt": rfc3339_json(&document.updated_at),
                },
                "updatedAt": rfc3339_json(&document.updated_at),
                "previewImageUrl": null,
            })
        }
        SearchItem::Ready { value, .. } => value.clone(),
    }
}

fn build_zero_results(query: &SearchQuery, memos: &[ApprovedMemo], tokens: &[QueryToken]) -> Value {
    let browse = tokens.is_empty();
    let scope_match = |memo: &ApprovedMemo| -> bool {
        if browse {
            return true;
        }
        match query.scope {
            SearchScope::Issues => memo.identifier_kind > 0 || memo.direct_full,
            SearchScope::Comments => {
                memo.comment_any && (memo.combined_full || memo.identifier_kind > 0)
            }
            SearchScope::Documents => {
                memo.document_any && (memo.combined_full || memo.identifier_kind > 0)
            }
            _ => memo.identifier_kind > 0 || memo.combined_full,
        }
    };
    let unfiltered_total = memos.iter().filter(|memo| scope_match(memo)).count() as u64;

    #[derive(Clone)]
    struct Suggestion {
        filter: &'static str,
        values: Vec<Value>,
        result_count: u64,
        order: usize,
    }
    let count_except = |field: IssueFilterField| -> u64 {
        memos
            .iter()
            .filter(|memo| scope_match(memo) && memo.filters.all_except(Some(field)))
            .count() as u64
    };
    let mut suggestions: Vec<Suggestion> = Vec::new();
    let mut order = 0usize;
    if !query.statuses.is_empty() || !query.display_statuses.is_empty() {
        let mut values: Vec<Value> = query
            .statuses
            .iter()
            .chain(query.display_statuses.iter())
            .map(|value| json!(value))
            .collect();
        values.dedup();
        suggestions.push(Suggestion {
            filter: "status",
            values,
            result_count: count_except(IssueFilterField::StatusDisplay),
            order,
        });
        order += 1;
    }
    if !query.priorities.is_empty() {
        suggestions.push(Suggestion {
            filter: "priority",
            values: query.priorities.iter().map(|value| json!(value)).collect(),
            result_count: count_except(IssueFilterField::Priority),
            order,
        });
        order += 1;
    }
    if let Some(agent_filter) = &query.assignee_agent_id {
        let value = match agent_filter {
            AssigneeAgentFilter::Person(agent_id) => json!(agent_id.to_string()),
            AssigneeAgentFilter::Unassigned => json!("null"),
        };
        suggestions.push(Suggestion {
            filter: "assigneeAgentId",
            values: vec![value],
            result_count: count_except(IssueFilterField::AssigneeAgent),
            order,
        });
        order += 1;
    }
    if let Some(user) = &query.assignee_user_id {
        suggestions.push(Suggestion {
            filter: "assigneeUserId",
            values: vec![json!(user)],
            result_count: count_except(IssueFilterField::AssigneeUser),
            order,
        });
        order += 1;
    }
    if let Some(project_id) = query.project_id {
        suggestions.push(Suggestion {
            filter: "projectId",
            values: vec![json!(project_id.to_string())],
            result_count: count_except(IssueFilterField::Project),
            order,
        });
        order += 1;
    }
    if let Some(label_id) = query.label_id {
        suggestions.push(Suggestion {
            filter: "labelId",
            values: vec![json!(label_id.to_string())],
            result_count: count_except(IssueFilterField::Label),
            order,
        });
        order += 1;
    }
    if let Some((amount, unit)) = query.updated_within {
        suggestions.push(Suggestion {
            filter: "updatedWithin",
            values: vec![json!(format!("{amount}{unit}"))],
            result_count: count_except(IssueFilterField::UpdatedWithin),
            order,
        });
        order += 1;
    }
    if let Some(after) = query.updated_after {
        suggestions.push(Suggestion {
            filter: "updatedAfter",
            values: vec![json!(format_rfc3339_millis(after))],
            result_count: count_except(IssueFilterField::UpdatedAfter),
            order,
        });
    }
    suggestions.sort_by(|a, b| {
        b.result_count
            .cmp(&a.result_count)
            .then_with(|| a.order.cmp(&b.order))
    });
    json!({
        "unfilteredTotal": unfiltered_total,
        "loosenSuggestions": suggestions
            .iter()
            .map(|suggestion| json!({
                "filter": suggestion.filter,
                "values": suggestion.values,
                "resultCount": suggestion.result_count,
                "additionalCount": suggestion.result_count,
            }))
            .collect::<Vec<_>>(),
    })
}

fn lower_with_map(text: &str) -> (String, Vec<(usize, usize, usize)>) {
    let mut lower = String::with_capacity(text.len());
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    for (orig_start, ch) in text.char_indices() {
        let lowered: String = ch.to_lowercase().collect();
        spans.push((lower.len(), lowered.len(), orig_start));
        lower.push_str(&lowered);
    }
    (lower, spans)
}

fn map_lower_span(
    spans: &[(usize, usize, usize)],
    text_len: usize,
    start: usize,
    end: usize,
) -> (usize, usize) {
    let orig_start = spans
        .iter()
        .find(|(lower_start, lower_len, _)| {
            start >= *lower_start && start < lower_start + lower_len
        })
        .map(|(_, _, orig)| *orig)
        .unwrap_or(text_len);
    if end == 0 {
        return (orig_start, orig_start);
    }
    let mut orig_end = text_len;
    for (index, (lower_start, lower_len, orig)) in spans.iter().enumerate() {
        if end > *lower_start && end - 1 < lower_start + lower_len {
            orig_end = spans
                .get(index + 1)
                .map(|(_, _, next_orig)| *next_orig)
                .unwrap_or(text_len);
            let _ = orig;
            break;
        }
    }
    (orig_start.min(text_len), orig_end.min(text_len))
}

fn find_literal_spans(text: &str, term_lower: &str, word_start_only: bool) -> Vec<(usize, usize)> {
    if term_lower.is_empty() {
        return Vec::new();
    }
    let (lower, spans) = lower_with_map(text);
    let mut out = Vec::new();
    let mut search_from = 0usize;
    while search_from + term_lower.len() <= lower.len() {
        let Some(found) = lower[search_from..].find(term_lower) else {
            break;
        };
        let start = search_from + found;
        let end = start + term_lower.len();
        let preceding_ok = if word_start_only {
            lower[..start]
                .chars()
                .last()
                .is_none_or(|ch| !ch.is_alphanumeric())
        } else {
            true
        };
        if preceding_ok {
            out.push(map_lower_span(&spans, text.len(), start, end));
            search_from = end;
        } else {
            search_from = start
                + lower[start..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(1);
        }
    }
    out
}

fn token_word_start_only(token: &QueryToken) -> bool {
    token.text.chars().count() <= 3
}

fn token_spans_in(text: &str, token: &QueryToken) -> Vec<(usize, usize)> {
    find_literal_spans(text, &token.text, token_word_start_only(token))
}

const STOP_WORDS: [&str; 10] = [
    "a", "an", "the", "and", "of", "to", "for", "in", "on", "with",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueryToken {
    text: String,
    quoted: bool,
}

fn tokenize_query(normalized: &str) -> Vec<QueryToken> {
    let chars: Vec<char> = normalized.chars().collect();
    let mut tokens: Vec<QueryToken> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        if chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let phrase: String = chars[start..i].iter().collect::<String>().trim().to_owned();
            if i < chars.len() {
                i += 1;
            }
            if !phrase.is_empty() {
                tokens.push(QueryToken {
                    text: phrase,
                    quoted: true,
                });
            }
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '"' {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if !word.is_empty() {
                tokens.push(QueryToken {
                    text: word,
                    quoted: false,
                });
            }
        }
    }
    let filtered: Vec<QueryToken> = tokens
        .iter()
        .filter(|token| token.quoted || !STOP_WORDS.contains(&token.text.as_str()))
        .cloned()
        .collect();
    let source = if filtered.is_empty() {
        tokens
    } else {
        filtered
    };
    let mut deduped: Vec<QueryToken> = Vec::new();
    for token in source {
        if !deduped.contains(&token) {
            deduped.push(token);
        }
        if deduped.len() >= 8 {
            break;
        }
    }
    deduped
}

fn normalize_query(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn normalize_identifier(value: &str) -> Option<String> {
    let text = value.trim().to_lowercase();
    let digit_start = text
        .char_indices()
        .find(|(_, ch)| ch.is_ascii_digit())
        .map(|(index, _)| index)?;
    let head = text[..digit_start].trim_end_matches(['-', ' ']);
    let tail = &text[digit_start..];
    if head.is_empty() || !head.chars().all(|ch| ch.is_alphabetic()) {
        return None;
    }
    if tail.is_empty() || !tail.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let digits = {
        let stripped = tail.trim_start_matches('0');
        if stripped.is_empty() { "0" } else { stripped }
    };
    Some(format!("{head}-{digits}"))
}

fn identifier_match_kind(row_identifier: Option<&str>, tokens: &[QueryToken]) -> u8 {
    let Some(identifier) = row_identifier else {
        return 0;
    };
    let Some(normalized_id) = normalize_identifier(identifier) else {
        return 0;
    };
    let mut kind: u8 = 0;
    for token in tokens {
        let Some(normalized_token) = normalize_identifier(&token.text) else {
            continue;
        };
        if normalized_token == normalized_id {
            return 2;
        }
        if normalized_id.starts_with(&normalized_token) {
            kind = 1;
        }
    }
    kind
}

fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn strip_markup(text: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            kept.push(line.to_owned());
        }
    }
    let joined = kept.join("\n");
    let mut out = String::with_capacity(joined.len());
    let chars: Vec<char> = joined.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '[' || (chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[') {
            let label_start = if chars[i] == '!' { i + 2 } else { i + 1 };
            let mut j = label_start;
            while j + 1 < chars.len() && !(chars[j] == ']' && chars[j + 1] == '(') {
                j += 1;
            }
            if j + 1 < chars.len() {
                let mut k = j + 2;
                while k < chars.len() && chars[k] != ')' {
                    k += 1;
                }
                if k < chars.len() {
                    for ch in &chars[label_start..j] {
                        out.push(*ch);
                    }
                    i = k + 1;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        } else if chars[i] == '`' || chars[i] == '*' {
            i += 1;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Utf16Map {
    chars: Vec<char>,
    offsets: Vec<usize>,
    total: usize,
}

fn utf16_map(text: &str) -> Utf16Map {
    let mut chars = Vec::new();
    let mut offsets = Vec::new();
    let mut total = 0usize;
    for ch in text.chars() {
        offsets.push(total);
        total += ch.len_utf16();
        chars.push(ch);
    }
    Utf16Map {
        chars,
        offsets,
        total,
    }
}

fn char_index_at_u16(map: &Utf16Map, target: usize) -> usize {
    for (index, offset) in map.offsets.iter().enumerate() {
        if *offset >= target {
            return index;
        }
    }
    map.chars.len()
}

fn slice_u16_range(map: &Utf16Map, start: usize, end: usize) -> String {
    let from = char_index_at_u16(map, start);
    let mut to = char_index_at_u16(map, end);
    if end >= map.total {
        to = map.chars.len();
    }
    if from >= to {
        return String::new();
    }
    map.chars[from..to].iter().collect()
}

fn utf16_offset_at_byte(text: &str, byte_pos: usize) -> usize {
    text[..byte_pos.min(text.len())].encode_utf16().count()
}

#[derive(Debug, Clone)]
struct SnippetPiece {
    field: String,
    label: String,
    text: String,
    highlights: Vec<(usize, usize)>,
    coverage: usize,
    source_order: usize,
}

fn build_snippet(
    raw_text: &str,
    tokens: &[QueryToken],
    field: &str,
    label: &str,
    source_order: usize,
) -> Option<SnippetPiece> {
    if tokens.is_empty() {
        return None;
    }
    let collapsed = collapse_whitespace(&strip_markup(raw_text));
    if collapsed.is_empty() {
        return None;
    }
    let mut all_spans: Vec<(usize, usize)> = Vec::new();
    let mut covered_tokens: HashSet<usize> = HashSet::new();
    for (index, token) in tokens.iter().enumerate() {
        let spans = token_spans_in(&collapsed, token);
        if !spans.is_empty() {
            covered_tokens.insert(index);
            all_spans.extend(spans);
        }
    }
    if all_spans.is_empty() {
        return None;
    }
    let map = utf16_map(&collapsed);
    let mut u16_spans: Vec<(usize, usize)> = all_spans
        .iter()
        .map(|(start, end)| {
            (
                utf16_offset_at_byte(&collapsed, *start),
                utf16_offset_at_byte(&collapsed, *end),
            )
        })
        .collect();
    u16_spans.sort();
    let first_start = u16_spans.first().map(|(start, _)| *start).unwrap_or(0);
    let first_end = u16_spans
        .iter()
        .filter(|(start, _)| *start == first_start)
        .map(|(_, end)| *end)
        .max()
        .unwrap_or(first_start);
    let window_start = first_start.saturating_sub(80);
    let window_end = (window_start + 240)
        .min(map.total)
        .max(first_end.min(map.total));
    let window_text = slice_u16_range(&map, window_start, window_end);
    if window_text.is_empty() {
        return None;
    }
    let left_cut = window_start > 0;
    let right_cut = window_end < map.total;
    let shift = if left_cut { 3 } else { 0 };
    let mut highlights: Vec<(usize, usize)> = Vec::new();
    for (start, end) in &u16_spans {
        let clipped_start = (*start).max(window_start);
        let clipped_end = (*end).min(window_end);
        if clipped_start < clipped_end {
            highlights.push((
                clipped_start - window_start + shift,
                clipped_end - window_start + shift,
            ));
        }
    }
    highlights.sort();
    let mut deduped: Vec<(usize, usize)> = Vec::new();
    for span in highlights {
        if deduped.last().is_some_and(|last| span.0 < last.1) {
            continue;
        }
        deduped.push(span);
    }
    let mut text_out = String::new();
    if left_cut {
        text_out.push_str("...");
    }
    text_out.push_str(&window_text);
    if right_cut {
        text_out.push_str("...");
    }
    Some(SnippetPiece {
        field: field.to_owned(),
        label: label.to_owned(),
        text: text_out,
        highlights: deduped,
        coverage: covered_tokens.len(),
        source_order,
    })
}

fn within_one_edit(a: &str, b: &str) -> bool {
    let left: Vec<char> = a.chars().collect();
    let right: Vec<char> = b.chars().collect();
    let len_diff = (left.len() as i64 - right.len() as i64).abs();
    if len_diff > 1 {
        return false;
    }
    if left == right {
        return true;
    }
    if left.len() == right.len() {
        let diffs: Vec<usize> = (0..left.len())
            .filter(|index| left[*index] != right[*index])
            .collect();
        if diffs.len() == 1 {
            return true;
        }
        if diffs.len() == 2 {
            let first = diffs[0];
            let second = diffs[1];
            return second == first + 1
                && left[first] == right[second]
                && left[second] == right[first];
        }
        return false;
    }
    let (shorter, longer) = if left.len() < right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    let mut i = 0usize;
    let mut j = 0usize;
    let mut skipped = false;
    while i < shorter.len() && j < longer.len() {
        if shorter[i] == longer[j] {
            i += 1;
            j += 1;
        } else if !skipped {
            skipped = true;
            j += 1;
        } else {
            return false;
        }
    }
    true
}

fn title_words(title_lower: &str) -> HashSet<String> {
    title_lower
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct SearchIssue {
    id: String,
    identifier: Option<String>,
    title: String,
    description: Option<String>,
    status: String,
    priority: String,
    assignee_agent_id: Option<String>,
    assignee_user_id: Option<String>,
    project_id: Option<String>,
    visibility: String,
    origin_kind: Option<String>,
    origin_id: Option<String>,
    responsible_user_id: Option<String>,
    /// Only this person reads it, and its agent.
    personal_to: Option<String>,
    execution_run_id: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct SearchComment {
    id: String,
    body: String,
    source_trust: Option<String>,
    created_at: String,
}

#[derive(Debug, Clone)]
struct SearchDocument {
    key: String,
    document_id: String,
    title: Option<String>,
    body: String,
    source_trust: Option<String>,
    created_by_agent_id: Option<String>,
    updated_by_agent_id: Option<String>,
    updated_at: String,
}

#[derive(Debug, Clone, Default)]
struct SearchSources {
    comments: Vec<SearchComment>,
    documents: Vec<SearchDocument>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct SearchAgent {
    id: String,
    name: Option<String>,
    capabilities: Option<String>,
    role: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct SearchProject {
    id: String,
    name: String,
    description: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Clone, Default)]
struct SearchSignals {
    live_work: bool,
    scheduled_retry: bool,
    pending_interaction: bool,
    external: Option<ExternalConversation>,
}

#[derive(Debug, Clone)]
struct ExternalConversation {
    state: String,
    provider: String,
    endpoint_id: String,
}

fn opt_text(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<Option<String>> {
    Ok(row.try_get::<Option<String>, _>(name)?)
}

fn req_text(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<String> {
    Ok(row.try_get::<String, _>(name)?)
}

fn parse_rfc3339(text: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
}

fn format_rfc3339_millis(value: OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .unwrap_or_default()
}

fn rfc3339_json(text: &str) -> Value {
    match parse_rfc3339(text) {
        Some(instant) => json!(format_rfc3339_millis(instant)),
        None => Value::String(text.to_owned()),
    }
}

const SEARCH_ISSUE_COLUMNS: &str = "id, identifier, title, description, status, priority, \
    assignee_agent_id, assignee_user_id, project_id, visibility, \
    origin_kind, origin_id, \
    responsible_user_id, personal_to, execution_run_id, created_at, updated_at";

fn search_issue_from(row: &sqlx::any::AnyRow) -> StoreResult<SearchIssue> {
    Ok(SearchIssue {
        id: req_text(row, "id")?,
        identifier: opt_text(row, "identifier")?,
        title: req_text(row, "title")?,
        description: opt_text(row, "description")?,
        status: req_text(row, "status")?,
        priority: req_text(row, "priority")?,
        assignee_agent_id: opt_text(row, "assignee_agent_id")?,
        assignee_user_id: opt_text(row, "assignee_user_id")?,
        project_id: opt_text(row, "project_id")?,
        visibility: req_text(row, "visibility")?,
        origin_kind: opt_text(row, "origin_kind")?,
        origin_id: opt_text(row, "origin_id")?,
        responsible_user_id: opt_text(row, "responsible_user_id")?,
        personal_to: opt_text(row, "personal_to")?,
        execution_run_id: opt_text(row, "execution_run_id")?,
        created_at: req_text(row, "created_at")?,
        updated_at: req_text(row, "updated_at")?,
    })
}

async fn read_search_issues(
    store: &Store,
    cid: Uuid,
    after_id: Option<Uuid>,
) -> StoreResult<Vec<SearchIssue>> {
    let mut sql = format!(
        "SELECT {SEARCH_ISSUE_COLUMNS} FROM issues \
         WHERE company_id = ? AND hidden_at IS NULL"
    );
    if after_id.is_some() {
        sql.push_str(" AND id > ?");
    }
    sql.push_str(" ORDER BY id ASC LIMIT 200");
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
    if let Some(after_id) = after_id {
        query = query.bind(after_id.to_string());
    }
    let rows = query.fetch_all(store.pool()).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(search_issue_from(row)?);
    }
    Ok(out)
}

async fn read_search_issues_by_ids(
    store: &Store,
    cid: Uuid,
    ids: &[Uuid],
) -> StoreResult<Vec<SearchIssue>> {
    let mut out = Vec::new();
    for chunk in ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT {SEARCH_ISSUE_COLUMNS} FROM issues \
             WHERE company_id = ? AND hidden_at IS NULL AND id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            out.push(search_issue_from(row)?);
        }
    }
    Ok(out)
}

async fn read_search_issue_children(
    store: &Store,
    cid: Uuid,
    parent_ids: &[Uuid],
) -> StoreResult<Vec<SearchIssue>> {
    let mut out = Vec::new();
    for chunk in parent_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT {SEARCH_ISSUE_COLUMNS} FROM issues \
             WHERE company_id = ? AND hidden_at IS NULL \
               AND parent_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            out.push(search_issue_from(row)?);
        }
    }
    Ok(out)
}

const DASHBOARD_ORIGINS: [&str; 5] = [
    "responsibility_dashboard",
    "responsibility_bar",
    "responsibility_status_update",
    "automation_conversation",
    "onboarding_chat",
];

async fn delegated_searchable_set(
    state: &AppState,
    cid: Uuid,
    user_id: &str,
    ids: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, ApiError> {
    state
        .store
        .readable_tree_issues(
            cid,
            &paperclip_db::tree_control::TreeControlActor {
                user_id: user_id.to_owned(),
                instance_admin: false,
            },
            ids,
        )
        .await
        .map_err(ApiError::from)
}

fn dashboard_owner(row: &SearchIssue) -> Option<&str> {
    let owner = row.personal_to.as_ref();
    owner
        .or(row.responsible_user_id.as_ref())
        .map(String::as_str)
}

async fn readable_search_issues(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    rows: &[SearchIssue],
) -> Result<BTreeSet<Uuid>, ApiError> {
    let mut id_set: BTreeSet<Uuid> = BTreeSet::new();
    for row in rows {
        if let Ok(id) = Uuid::parse_str(&row.id) {
            id_set.insert(id);
        }
    }
    match actor {
        Actor::Board { .. } => {
            let Some(tree_actor) = crate::routes_tree_control::tree_board_actor(actor) else {
                return Err(internal_error());
            };
            let base = state
                .store
                .readable_tree_issues(cid, &tree_actor, &id_set)
                .await
                .map_err(ApiError::from)?;
            let board_user = board_user_id(actor);
            let mut out = base.clone();
            let mut delegated_cache: HashMap<String, BTreeSet<Uuid>> = HashMap::new();
            for row in rows {
                let Ok(id) = Uuid::parse_str(&row.id) else {
                    continue;
                };
                if !base.contains(&id) {
                    continue;
                }
                let is_dashboard = row
                    .origin_kind
                    .as_deref()
                    .is_some_and(|kind| DASHBOARD_ORIGINS.contains(&kind));
                if is_dashboard && dashboard_owner(row) != Some(board_user.as_str()) {
                    out.remove(&id);
                    continue;
                }
                if let Some(delegated) = &row.responsible_user_id
                    && delegated != "local-board"
                {
                    let set = match delegated_cache.get(delegated) {
                        Some(set) => set.clone(),
                        None => {
                            let set =
                                delegated_searchable_set(state, cid, delegated, &id_set).await?;
                            delegated_cache.insert(delegated.clone(), set.clone());
                            set
                        }
                    };
                    if !set.contains(&id) {
                        out.remove(&id);
                    }
                }
            }
            Ok(out)
        }
        Actor::Agent { agent_id, .. } => {
            let scope = read_scope(actor).ok_or_else(internal_error)?;
            let base = state
                .store
                .readable_issue_ids(cid, &scope, &id_set)
                .await
                .map_err(ApiError::from)?;
            let agent_text = agent_id.to_string();
            let mut out = BTreeSet::new();
            for row in rows {
                let Ok(id) = Uuid::parse_str(&row.id) else {
                    continue;
                };
                if !base.contains(&id) {
                    continue;
                }
                let is_dashboard = row
                    .origin_kind
                    .as_deref()
                    .is_some_and(|kind| DASHBOARD_ORIGINS.contains(&kind));
                if is_dashboard && row.assignee_agent_id.as_deref() != Some(agent_text.as_str()) {
                    continue;
                }
                out.insert(id);
            }
            Ok(out)
        }
        Actor::None => Ok(BTreeSet::new()),
    }
}

async fn read_search_sources(
    store: &Store,
    cid: Uuid,
    allowed: &[Uuid],
) -> StoreResult<BTreeMap<Uuid, SearchSources>> {
    let mut out: BTreeMap<Uuid, SearchSources> = BTreeMap::new();
    let cid_text = cid.to_string();
    for chunk in allowed.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let comment_sql = format!(
            "SELECT id, issue_id, body, source_trust, created_at FROM issue_comments \
             WHERE company_id = ? AND deleted_at IS NULL \
               AND issue_id IN ({placeholders}) \
             ORDER BY created_at ASC, id ASC"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(comment_sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            let issue_id = Uuid::parse_str(&req_text(row, "issue_id")?)
                .map_err(|_| StoreError::InvalidData("issue_id".into(), String::new()))?;
            out.entry(issue_id)
                .or_default()
                .comments
                .push(SearchComment {
                    id: req_text(row, "id")?,
                    body: paperclip_domain::redaction::redact_text(&req_text(row, "body")?),
                    source_trust: opt_text(row, "source_trust")?,
                    created_at: req_text(row, "created_at")?,
                });
        }
        let document_sql = format!(
            "SELECT d.issue_id AS issue_id, d.key AS key, \
                    d.document_id AS document_id, doc.title AS title, \
                    doc.latest_body AS body, doc.source_trust AS source_trust, \
                    doc.created_by_agent_id AS created_by_agent_id, \
                    doc.updated_by_agent_id AS updated_by_agent_id, \
                    doc.updated_at AS updated_at \
             FROM issue_documents d \
             JOIN documents doc ON doc.id = d.document_id \
             WHERE d.company_id = ? AND doc.company_id = ? \
               AND d.issue_id IN ({placeholders}) \
             ORDER BY d.key ASC, d.document_id ASC"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(document_sql))
            .bind(&cid_text)
            .bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            let issue_id = Uuid::parse_str(&req_text(row, "issue_id")?)
                .map_err(|_| StoreError::InvalidData("issue_id".into(), String::new()))?;
            out.entry(issue_id)
                .or_default()
                .documents
                .push(SearchDocument {
                    key: req_text(row, "key")?,
                    document_id: req_text(row, "document_id")?,
                    title: opt_text(row, "title")?
                        .map(|title| paperclip_domain::redaction::redact_text(&title)),
                    body: paperclip_domain::redaction::redact_text(&req_text(row, "body")?),
                    source_trust: opt_text(row, "source_trust")?,
                    created_by_agent_id: opt_text(row, "created_by_agent_id")?,
                    updated_by_agent_id: opt_text(row, "updated_by_agent_id")?,
                    updated_at: req_text(row, "updated_at")?,
                });
        }
    }
    Ok(out)
}

fn trust_allows_agent_read(trust_text: &Option<String>) -> bool {
    match trust_text {
        None => true,
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(value) => !crate::services::trust_preset::is_low_trust_quarantined(Some(&value)),
            Err(_) => false,
        },
    }
}

fn retain_agent_readable_sources(
    sources: &mut BTreeMap<Uuid, SearchSources>,
    actor_is_agent: bool,
) {
    if !actor_is_agent {
        return;
    }
    for entry in sources.values_mut() {
        entry
            .comments
            .retain(|comment| trust_allows_agent_read(&comment.source_trust));
        entry
            .documents
            .retain(|document| trust_allows_agent_read(&document.source_trust));
    }
}

async fn read_search_agents(
    store: &Store,
    cid: Uuid,
    after_id: Option<Uuid>,
) -> StoreResult<Vec<SearchAgent>> {
    let mut sql = "SELECT id, name, capabilities, role, created_at, updated_at FROM agents \
                   WHERE company_id = ?"
        .to_owned();
    if after_id.is_some() {
        sql.push_str(" AND id > ?");
    }
    sql.push_str(" ORDER BY id ASC LIMIT 200");
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
    if let Some(after_id) = after_id {
        query = query.bind(after_id.to_string());
    }
    let rows = query.fetch_all(store.pool()).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(SearchAgent {
            id: req_text(row, "id")?,
            name: opt_text(row, "name")?,
            capabilities: opt_text(row, "capabilities")?,
            role: opt_text(row, "role")?,
            created_at: req_text(row, "created_at")?,
            updated_at: req_text(row, "updated_at")?,
        });
    }
    Ok(out)
}

async fn read_search_projects(
    store: &Store,
    cid: Uuid,
    after_id: Option<Uuid>,
) -> StoreResult<Vec<SearchProject>> {
    let mut sql = "SELECT id, name, description, created_at, updated_at FROM projects \
                   WHERE company_id = ? AND archived_at IS NULL"
        .to_owned();
    if after_id.is_some() {
        sql.push_str(" AND id > ?");
    }
    sql.push_str(" ORDER BY id ASC LIMIT 200");
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
    if let Some(after_id) = after_id {
        query = query.bind(after_id.to_string());
    }
    let rows = query.fetch_all(store.pool()).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(SearchProject {
            id: req_text(row, "id")?,
            name: req_text(row, "name")?,
            description: opt_text(row, "description")?,
            created_at: req_text(row, "created_at")?,
            updated_at: req_text(row, "updated_at")?,
        });
    }
    Ok(out)
}

fn parse_search_uuid(text: &str) -> StoreResult<Uuid> {
    Uuid::parse_str(text).map_err(|_| StoreError::InvalidData("issue_id".into(), text.to_owned()))
}

async fn read_search_signals(
    store: &Store,
    cid: Uuid,
    issue_ids: &[Uuid],
) -> StoreResult<BTreeMap<Uuid, SearchSignals>> {
    let mut out: BTreeMap<Uuid, SearchSignals> = BTreeMap::new();
    let cid_text = cid.to_string();
    for chunk in issue_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let live_sql = format!(
            "SELECT issue_id, status FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id IN ({placeholders}) \
               AND status IN ('queued', 'running', 'scheduled_retry')"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(live_sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            let entry = out
                .entry(parse_search_uuid(&req_text(row, "issue_id")?)?)
                .or_default();
            if req_text(row, "status")? == "scheduled_retry" {
                entry.scheduled_retry = true;
            } else {
                entry.live_work = true;
            }
        }
        let interaction_sql = format!(
            "SELECT issue_id FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id IN ({placeholders}) AND status = 'pending' \
               AND kind NOT IN ('suggest_routine', 'propose_responsibility_bar', \
                 'propose_automation', 'propose_dashboard_changes')"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(interaction_sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            out.entry(parse_search_uuid(&req_text(row, "issue_id")?)?)
                .or_default()
                .pending_interaction = true;
        }
    }
    for id in issue_ids {
        let rows = sqlx::query(
            "SELECT c.state AS state, e.provider AS provider, e.id AS endpoint_id \
             FROM chat_conversations c \
             JOIN chat_endpoints e ON e.id = c.endpoint_id \
             JOIN issues i ON i.id = c.issue_id \
             WHERE c.company_id = ? AND c.issue_id = ? AND e.company_id = ? \
               AND e.assigned_agent_id = i.assignee_agent_id \
               AND e.status IN ('active', 'verifying') \
               AND c.state IN ('active', 'waiting') \
             ORDER BY c.created_at DESC, c.id DESC LIMIT 1",
        )
        .bind(&cid_text)
        .bind(id.to_string())
        .bind(&cid_text)
        .fetch_all(store.pool())
        .await?;
        if let Some(row) = rows.first() {
            out.entry(*id).or_default().external = Some(ExternalConversation {
                state: req_text(row, "state")?,
                provider: req_text(row, "provider")?,
                endpoint_id: req_text(row, "endpoint_id")?,
            });
        }
    }
    Ok(out)
}

fn display_status_of(row: &SearchIssue, signal: Option<&SearchSignals>) -> String {
    if row.status == "in_progress"
        && row.assignee_agent_id.is_some()
        && row.assignee_user_id.is_none()
    {
        return match signal {
            Some(sig) if sig.live_work => "in_progress".to_owned(),
            Some(sig) if sig.pending_interaction => "in_review".to_owned(),
            _ => "todo".to_owned(),
        };
    }
    row.status.clone()
}

fn external_conversation_state(
    row: &SearchIssue,
    signal: Option<&SearchSignals>,
    display: &str,
    glyph_unresolved: u64,
) -> Value {
    let Some(external) = signal.and_then(|sig| sig.external.as_ref()) else {
        return Value::Null;
    };
    let provider_ok = external.provider == "slack"
        || (external.provider == "speko"
            && row.origin_id.as_deref() == Some(external.endpoint_id.as_str()));
    if !provider_ok {
        return Value::Null;
    }
    let waiting = external.state == "waiting"
        && display == "in_review"
        && row.execution_run_id.is_none()
        && !signal.is_some_and(|sig| sig.pending_interaction)
        && !signal.is_some_and(|sig| sig.live_work)
        && glyph_unresolved == 0;
    if waiting {
        Value::String("waiting".to_owned())
    } else {
        Value::String("active".to_owned())
    }
}

async fn read_blocker_edges(
    store: &Store,
    cid: Uuid,
    blocked_ids: &[Uuid],
) -> StoreResult<BTreeMap<Uuid, Vec<Uuid>>> {
    let mut out: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    let cid_text = cid.to_string();
    for chunk in blocked_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT related_issue_id AS issue_id, issue_id AS blocker_id \
             FROM issue_relations \
             WHERE company_id = ? AND type = 'blocks' \
               AND related_issue_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            let issue_id = parse_search_uuid(&req_text(row, "issue_id")?)?;
            let blocker_id = parse_search_uuid(&req_text(row, "blocker_id")?)?;
            out.entry(issue_id).or_default().push(blocker_id);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct SearchGlyph {
    state: &'static str,
    reason: Option<&'static str>,
    unresolved: u64,
    covered: u64,
    stalled: u64,
    attention: u64,
    sample: Option<String>,
    sample_stalled: Option<String>,
}

impl SearchGlyph {
    fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "reason": self.reason,
            "unresolvedBlockerCount": self.unresolved,
            "coveredBlockerCount": self.covered,
            "stalledBlockerCount": self.stalled,
            "attentionBlockerCount": self.attention,
            "sampleBlockerIdentifier": self.sample,
            "sampleStalledBlockerIdentifier": self.sample_stalled,
        })
    }
}

fn build_search_glyph(
    root: &SearchIssue,
    edges: &BTreeMap<Uuid, Vec<Uuid>>,
    rows: &BTreeMap<Uuid, SearchIssue>,
    signals: &BTreeMap<Uuid, SearchSignals>,
    readable: &BTreeSet<Uuid>,
    children: &BTreeMap<Uuid, Vec<Uuid>>,
) -> Option<SearchGlyph> {
    if root.status != "blocked" {
        return None;
    }
    let root_id = Uuid::parse_str(&root.id).ok()?;
    let visible_blockers: Vec<Uuid> = edges
        .get(&root_id)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|blocker| {
            readable.contains(blocker) && rows.get(blocker).is_some_and(|row| row.status != "done")
        })
        .collect();
    let root_live = signals
        .get(&root_id)
        .is_some_and(|sig| sig.live_work || sig.scheduled_retry || sig.pending_interaction);
    if visible_blockers.is_empty() {
        return Some(SearchGlyph {
            state: if root_live {
                "covered"
            } else {
                "needs_attention"
            },
            reason: None,
            unresolved: 0,
            covered: 0,
            stalled: 0,
            attention: 0,
            sample: None,
            sample_stalled: None,
        });
    }
    let mut covered = 0u64;
    let mut stalled = 0u64;
    let mut attention = 0u64;
    let mut covered_direct: Vec<bool> = Vec::new();
    let mut attention_blockers: Vec<Uuid> = Vec::new();
    let mut stalled_blockers: Vec<Uuid> = Vec::new();
    let mut covered_blockers: Vec<Uuid> = Vec::new();
    for blocker in &visible_blockers {
        let Some(blocker_row) = rows.get(blocker) else {
            continue;
        };
        let sig = signals.get(blocker);
        let self_covered = blocker_row.assignee_user_id.is_some()
            || sig.is_some_and(|sig| sig.pending_interaction)
            || sig.is_some_and(|sig| sig.live_work);
        if self_covered {
            covered += 1;
            covered_direct.push(true);
            covered_blockers.push(*blocker);
            continue;
        }
        let child_live = children.get(blocker).is_some_and(|kids| {
            kids.iter().any(|kid| {
                readable.contains(kid) && signals.get(kid).is_some_and(|sig| sig.live_work)
            })
        });
        if child_live {
            covered += 1;
            covered_direct.push(false);
            covered_blockers.push(*blocker);
        } else if blocker_row.status == "in_review" {
            stalled += 1;
            stalled_blockers.push(*blocker);
        } else {
            attention += 1;
            attention_blockers.push(*blocker);
        }
    }
    let unresolved = covered + stalled + attention;
    let (state, reason) = if attention > 0 {
        ("needs_attention", Some("attention_required"))
    } else if stalled > 0 {
        ("stalled", Some("stalled_review"))
    } else if covered_direct.iter().all(|direct| *direct) {
        ("covered", Some("active_child"))
    } else {
        ("covered", Some("active_dependency"))
    };
    let sample_from = |blockers: &[Uuid]| -> Option<String> {
        blockers
            .iter()
            .min()
            .and_then(|id| rows.get(id))
            .and_then(|row| row.identifier.clone())
    };
    let sample = if attention > 0 {
        sample_from(&attention_blockers)
    } else if stalled > 0 {
        sample_from(&stalled_blockers)
    } else {
        sample_from(&covered_blockers)
    };
    let sample_stalled = if state == "stalled" {
        sample.clone()
    } else {
        None
    };
    Some(SearchGlyph {
        state,
        reason,
        unresolved,
        covered,
        stalled,
        attention,
        sample,
        sample_stalled,
    })
}

fn excerpt_for_hit(text: &str, byte_start: usize, byte_end: usize) -> (String, bool) {
    let collapsed_whole = collapse_whitespace(text);
    if utf16_len(text) <= 180 {
        return (collapsed_whole, false);
    }
    let map = utf16_map(text);
    let hit_start = utf16_offset_at_byte(text, byte_start);
    let hit_end = utf16_offset_at_byte(text, byte_end);
    let hit_len = hit_end.saturating_sub(hit_start);
    let mut window_start = hit_start.saturating_sub((180usize.saturating_sub(hit_len)) / 2);
    if window_start + 180 > map.total {
        window_start = map.total.saturating_sub(180);
    }
    let window_end = (window_start + 180).min(map.total);
    let window_text = slice_u16_range(&map, window_start, window_end);
    let left_cut = window_start > 0;
    let right_cut = window_end < map.total;
    let mut out = String::new();
    if left_cut {
        out.push('…');
    }
    out.push_str(&collapse_whitespace(&window_text));
    if right_cut {
        out.push('…');
    }
    (out, left_cut || right_cut)
}

fn strip_url_token(token: &str) -> &str {
    let mut value = token;
    while let Some(last) = value.chars().last() {
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
            value = &value[..value.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    while let Some(last) = value.chars().last() {
        let (open, close) = match last {
            ')' => ('(', ')'),
            ']' => ('[', ']'),
            '}' => ('{', '}'),
            _ => break,
        };
        let closes = value.matches(close).count();
        let opens = value.matches(open).count();
        if closes > opens {
            value = &value[..value.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    value
}

fn url_token_qualifies(token: &str) -> bool {
    let lower = token.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.") {
        return token.len() > lower.find('.').map(|index| index + 1).unwrap_or(0);
    }
    let Some(slash) = token.find('/') else {
        return false;
    };
    let host = &token[..slash];
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for (index, label) in labels.iter().enumerate() {
        if label.is_empty()
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return false;
        }
        let _ = index;
    }
    let last = labels[labels.len() - 1];
    last.len() >= 2 && last.bytes().all(|byte| byte.is_ascii_alphabetic())
}

fn scan_url_tokens(text: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let ch = text[index..].chars().next().unwrap_or(' ');
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '`') {
            index += ch.len_utf8();
            continue;
        }
        let start = index;
        while index < bytes.len() {
            let next = text[index..].chars().next().unwrap_or(' ');
            if next.is_whitespace() || matches!(next, '<' | '>' | '"' | '\'' | '`') {
                break;
            }
            index += next.len_utf8();
        }
        let token = &text[start..index];
        if url_token_qualifies(token) {
            let stripped = strip_url_token(token);
            if !stripped.is_empty() {
                out.push((start, start + stripped.len(), stripped.to_owned()));
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
struct ExtractMatch {
    value: String,
    field: &'static str,
    label: String,
    excerpt: String,
    excerpt_truncated: bool,
    source: Value,
}

#[derive(Debug, Clone)]
struct EmittedExtract {
    row: SearchIssue,
    matches: Vec<ExtractMatch>,
    matches_truncated: bool,
    updated_instant: Option<OffsetDateTime>,
}

#[allow(clippy::too_many_arguments)]
fn collect_literal_matches(
    text: &str,
    contains_lower: &str,
    field: &'static str,
    label: String,
    source: Value,
    cap: usize,
    out: &mut Vec<ExtractMatch>,
    truncated: &mut bool,
) {
    for (start, end) in find_literal_spans(text, contains_lower, false) {
        if out.len() >= cap {
            *truncated = true;
            return;
        }
        let (excerpt, excerpt_truncated) = excerpt_for_hit(text, start, end);
        out.push(ExtractMatch {
            value: text[start..end].to_owned(),
            field,
            label: label.clone(),
            excerpt,
            excerpt_truncated,
            source: source.clone(),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_url_matches(
    text: &str,
    contains_lower: &str,
    field: &'static str,
    label: String,
    source: Value,
    cap: usize,
    seen_lower: &mut HashSet<String>,
    out: &mut Vec<ExtractMatch>,
    truncated: &mut bool,
) {
    for (start, end, value) in scan_url_tokens(text) {
        let value_lower = value.to_lowercase();
        if !value_lower.contains(contains_lower) {
            continue;
        }
        if !seen_lower.insert(value_lower) {
            continue;
        }
        if out.len() >= cap {
            *truncated = true;
            return;
        }
        let (excerpt, excerpt_truncated) = excerpt_for_hit(text, start, end);
        out.push(ExtractMatch {
            value,
            field,
            label: label.clone(),
            excerpt,
            excerpt_truncated,
            source: source.clone(),
        });
    }
}

async fn extract_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid_raw).await?;
    resolve_search_scope(&state, &actor, cid).await?;
    let pairs = query_pairs(raw_query.as_deref().unwrap_or_default());
    let query = parse_extract_query(&pairs)?;
    let now = paperclip_domain::now();
    let admission = consume_search_hit(cid, &actor)?;
    if let Some(retry) = admission.retry_after_seconds {
        return Ok(rate_limit_response(retry));
    }
    let value = run_extract(&state, &actor, cid, &query, now).await?;
    Ok(success_response(value, admission.remaining))
}

async fn run_extract(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    query: &ExtractQuery,
    now: OffsetDateTime,
) -> Result<Value, ApiError> {
    let store = &state.store;
    let is_agent = matches!(actor, Actor::Agent { .. });
    let within_cutoff = query
        .updated_within
        .map(|(amount, unit)| now - within_duration(amount, unit));
    let keep = query.offset + query.limit + 1;
    let contains_lower = query.contains.trim().to_lowercase();
    let mut items: Vec<EmittedExtract> = Vec::new();

    let mut cursor: Option<Uuid> = None;
    loop {
        let page = read_search_issues(store, cid, cursor)
            .await
            .map_err(|_| internal_error())?;
        if page.is_empty() {
            break;
        }
        cursor = page.last().and_then(|row| Uuid::parse_str(&row.id).ok());
        let readable = readable_search_issues(state, actor, cid, &page).await?;
        let approved: Vec<SearchIssue> = page
            .into_iter()
            .filter(|row| Uuid::parse_str(&row.id).is_ok_and(|id| readable.contains(&id)))
            .collect();
        let approved_ids: Vec<Uuid> = approved
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        let mut sources = read_search_sources(store, cid, &approved_ids)
            .await
            .map_err(|_| internal_error())?;
        retain_agent_readable_sources(&mut sources, is_agent);
        let empty_sources = SearchSources::default();

        for row in &approved {
            if !query.statuses.is_empty() && !query.statuses.contains(&row.status) {
                continue;
            }
            let updated_instant = parse_rfc3339(&row.updated_at);
            if let Some(cutoff) = within_cutoff
                && !updated_instant.is_some_and(|instant| instant >= cutoff)
            {
                continue;
            }
            if let Some(after) = query.updated_after
                && !updated_instant.is_some_and(|instant| instant >= after)
            {
                continue;
            }
            let Ok(id) = Uuid::parse_str(&row.id) else {
                continue;
            };
            let mut redacted = row.clone();
            redacted.title = paperclip_domain::redaction::redact_text(&row.title);
            redacted.description = row
                .description
                .as_ref()
                .map(|text| paperclip_domain::redaction::redact_text(text));
            let row_sources = sources.get(&id).unwrap_or(&empty_sources);
            let issue_source = json!({
                "type": "issue",
                "issueId": row.id,
                "commentId": null,
                "documentId": null,
                "documentKey": null,
            });
            let mut matches: Vec<ExtractMatch> = Vec::new();
            let mut truncated = false;
            let mut seen_lower: HashSet<String> = HashSet::new();
            let visit_issue_texts = matches!(query.scope, ExtractScope::All | ExtractScope::Issues);
            let visit_comments = matches!(query.scope, ExtractScope::All | ExtractScope::Comments);
            let visit_documents =
                matches!(query.scope, ExtractScope::All | ExtractScope::Documents);

            if visit_issue_texts {
                if query.kind_is_url {
                    collect_url_matches(
                        &redacted.title,
                        &contains_lower,
                        "title",
                        "Issue title".to_owned(),
                        issue_source.clone(),
                        query.matches_per_issue,
                        &mut seen_lower,
                        &mut matches,
                        &mut truncated,
                    );
                    if !truncated && let Some(description) = &redacted.description {
                        collect_url_matches(
                            description,
                            &contains_lower,
                            "description",
                            "Issue description".to_owned(),
                            issue_source.clone(),
                            query.matches_per_issue,
                            &mut seen_lower,
                            &mut matches,
                            &mut truncated,
                        );
                    }
                } else {
                    collect_literal_matches(
                        &redacted.title,
                        &contains_lower,
                        "title",
                        "Issue title".to_owned(),
                        issue_source.clone(),
                        query.matches_per_issue,
                        &mut matches,
                        &mut truncated,
                    );
                    if !truncated && let Some(description) = &redacted.description {
                        collect_literal_matches(
                            description,
                            &contains_lower,
                            "description",
                            "Issue description".to_owned(),
                            issue_source.clone(),
                            query.matches_per_issue,
                            &mut matches,
                            &mut truncated,
                        );
                    }
                }
            }
            if visit_comments && !truncated {
                for comment in &row_sources.comments {
                    let source = json!({
                        "type": "comment",
                        "issueId": row.id,
                        "commentId": comment.id,
                        "documentId": null,
                        "documentKey": null,
                    });
                    if query.kind_is_url {
                        collect_url_matches(
                            &comment.body,
                            &contains_lower,
                            "comment",
                            "Comment".to_owned(),
                            source,
                            query.matches_per_issue,
                            &mut seen_lower,
                            &mut matches,
                            &mut truncated,
                        );
                    } else {
                        collect_literal_matches(
                            &comment.body,
                            &contains_lower,
                            "comment",
                            "Comment".to_owned(),
                            source,
                            query.matches_per_issue,
                            &mut matches,
                            &mut truncated,
                        );
                    }
                    if truncated {
                        break;
                    }
                }
            }
            if visit_documents && !truncated {
                for document in &row_sources.documents {
                    let source = json!({
                        "type": "document",
                        "issueId": row.id,
                        "commentId": null,
                        "documentId": document.document_id,
                        "documentKey": document.key,
                    });
                    let title_text = document.title.clone().unwrap_or_default();
                    if query.kind_is_url {
                        if !title_text.is_empty() {
                            collect_url_matches(
                                &title_text,
                                &contains_lower,
                                "document_title",
                                format!("Document title ({})", document.key),
                                source.clone(),
                                query.matches_per_issue,
                                &mut seen_lower,
                                &mut matches,
                                &mut truncated,
                            );
                        }
                        if !truncated {
                            collect_url_matches(
                                &document.body,
                                &contains_lower,
                                "document_body",
                                format!("Document ({})", document.key),
                                source,
                                query.matches_per_issue,
                                &mut seen_lower,
                                &mut matches,
                                &mut truncated,
                            );
                        }
                    } else {
                        if !title_text.is_empty() {
                            collect_literal_matches(
                                &title_text,
                                &contains_lower,
                                "document_title",
                                format!("Document title ({})", document.key),
                                source.clone(),
                                query.matches_per_issue,
                                &mut matches,
                                &mut truncated,
                            );
                        }
                        if !truncated {
                            collect_literal_matches(
                                &document.body,
                                &contains_lower,
                                "document_body",
                                format!("Document ({})", document.key),
                                source,
                                query.matches_per_issue,
                                &mut matches,
                                &mut truncated,
                            );
                        }
                    }
                    if truncated {
                        break;
                    }
                }
            }
            if matches.is_empty() {
                continue;
            }
            items.push(EmittedExtract {
                row: redacted,
                matches,
                matches_truncated: truncated,
                updated_instant,
            });
            if items.len() > keep {
                items.sort_by(|a, b| {
                    cmp_instant_desc(a.updated_instant, b.updated_instant)
                        .then_with(|| b.row.id.cmp(&a.row.id))
                });
                items.truncate(keep);
            }
        }
        if cursor.is_none() {
            break;
        }
    }

    items.sort_by(|a, b| {
        cmp_instant_desc(a.updated_instant, b.updated_instant).then_with(|| b.row.id.cmp(&a.row.id))
    });
    let total = items.len();
    let has_more = total > query.offset + query.limit;
    let page: Vec<EmittedExtract> = items
        .into_iter()
        .skip(query.offset)
        .take(query.limit)
        .collect();
    let page_truncated = page.iter().any(|item| item.matches_truncated);
    let results: Vec<Value> = page
        .iter()
        .map(|item| {
            json!({
                "issueId": item.row.id,
                "identifier": item.row.identifier,
                "title": item.row.title,
                "status": item.row.status,
                "assigneeAgentId": item.row.assignee_agent_id,
                "updatedAt": rfc3339_json(&item.row.updated_at),
                "matches": item
                    .matches
                    .iter()
                    .map(|entry| json!({
                        "value": entry.value,
                        "field": entry.field,
                        "label": entry.label,
                        "excerpt": entry.excerpt,
                        "excerptTruncated": entry.excerpt_truncated,
                        "source": entry.source,
                    }))
                    .collect::<Vec<_>>(),
                "matchesTruncated": item.matches_truncated,
            })
        })
        .collect();
    Ok(json!({
        "contains": query.contains,
        "kind": if query.kind_is_url { "url" } else { "literal" },
        "scope": extract_scope_as_str(query.scope),
        "limit": query.limit,
        "offset": query.offset,
        "matchesPerIssue": query.matches_per_issue,
        "results": results,
        "hasMore": has_more,
        "truncated": has_more || page_truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-company-search-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn memory_state() -> AppState {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        AppState::new(store, local_config())
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company("Acme", prefix)
            .await
            .expect("company")
            .id
    }

    async fn sql_exec(state: &AppState, sql: &'static str, binds: Vec<String>) {
        let mut query = sqlx::query(sql);
        for bind in &binds {
            query = query.bind(bind);
        }
        query.execute(state.store.pool()).await.expect("sql exec");
    }

    async fn seed_membership(state: &AppState, cid: Uuid, user_id: Uuid) {
        sql_exec(
            state,
            "INSERT INTO company_memberships \
                 (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, 'active', 'member', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                user_id.to_string(),
            ],
        )
        .await;
    }

    fn board_actor(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn seeded_board_actor(state: &AppState, cid: Uuid) -> (Uuid, Actor) {
        let user = state
            .store
            .create_user("Member", &format!("m{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        seed_membership(state, cid, user.id).await;
        (user.id, board_actor(user.id, cid))
    }

    async fn seeded_admin_actor(state: &AppState) -> Actor {
        let user = state
            .store
            .create_user("Admin", &format!("a{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        Actor::Board {
            user_id: user.id,
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn local_board_actor() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: crate::auth::BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(agent_id: Uuid, cid: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn decode(result: Result<Response, ApiError>) -> (StatusCode, Value, String) {
        let response = match result {
            Ok(resp) => resp,
            Err(err) => err.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, value, text)
    }

    async fn call_search(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        query: &str,
    ) -> (StatusCode, Value, String) {
        decode(
            search_handler(
                State(state.clone()),
                actor,
                Path(cid.to_string()),
                RawQuery(Some(query.to_owned())),
            )
            .await,
        )
        .await
    }

    async fn call_extract(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        query: &str,
    ) -> (StatusCode, Value, String) {
        decode(
            extract_handler(
                State(state.clone()),
                actor,
                Path(cid.to_string()),
                RawQuery(Some(query.to_owned())),
            )
            .await,
        )
        .await
    }

    async fn seed_agent(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent")
            .id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_issue_in(
        state: &AppState,
        cid: Uuid,
        title: &str,
        description: Option<&str>,
        parent_id: Option<Uuid>,
        project_id: Option<Uuid>,
        assignee_agent_id: Option<Uuid>,
        assignee_user_id: Option<&str>,
    ) -> Uuid {
        let issue = state
            .store
            .create_issue(
                cid,
                NewIssue {
                    project_id,
                    goal_id: None,
                    parent_id,
                    title: title.to_owned(),
                    description: description.map(str::to_owned),
                    priority: IssuePriority::Medium,
                    assignee_agent_id,
                    assignee_user_id: assignee_user_id.map(str::to_owned),
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        issue.id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, title: &str) -> Uuid {
        seed_issue_in(state, cid, title, None, None, None, None, None).await
    }

    async fn set_status(state: &AppState, issue_id: Uuid, status: &str) {
        sql_exec(
            state,
            "UPDATE issues SET status = ? WHERE id = ?",
            vec![status.to_owned(), issue_id.to_string()],
        )
        .await;
    }

    async fn set_updated(state: &AppState, issue_id: Uuid, at: &str) {
        sql_exec(
            state,
            "UPDATE issues SET updated_at = ? WHERE id = ?",
            vec![at.to_owned(), issue_id.to_string()],
        )
        .await;
    }

    async fn seed_comment(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        body: &str,
        source_trust: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, body, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![
                id.to_string(),
                cid.to_string(),
                issue_id.to_string(),
                body.to_owned(),
                source_trust.unwrap_or_default().to_owned(),
            ],
        )
        .await;
        id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_document(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        key: &str,
        title: &str,
        body: &str,
        created_by_agent_id: Option<Uuid>,
        source_trust: Option<&str>,
    ) -> Uuid {
        let document_id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO documents \
                 (id, company_id, title, latest_body, source_trust, created_by_agent_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![
                document_id.to_string(),
                cid.to_string(),
                title.to_owned(),
                body.to_owned(),
                source_trust.unwrap_or_default().to_owned(),
                created_by_agent_id
                    .map(|id| id.to_string())
                    .unwrap_or_default(),
            ],
        )
        .await;
        sql_exec(
            state,
            "INSERT INTO issue_documents \
                 (id, company_id, issue_id, document_id, key, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                issue_id.to_string(),
                document_id.to_string(),
                key.to_owned(),
            ],
        )
        .await;
        document_id
    }

    #[tokio::test]
    async fn search_rights_hide_other_companies() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let own_agent = seed_agent(&state, cid, "own").await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;
        let low_agent = seed_agent(&state, cid, "low").await;
        let root = seed_issue(&state, cid, "Alpha root").await;
        let policy = json!({
            "authorizationPolicy": {
                "trustPreset": "low_trust_review",
                "trustBoundary": {
                    "mode": "low_trust_review",
                    "companyId": cid.to_string(),
                    "rootIssueId": root.to_string(),
                },
            }
        });
        sql_exec(
            &state,
            "UPDATE agents SET permissions = ? WHERE id = ?",
            vec![policy.to_string(), low_agent.to_string()],
        )
        .await;
        let (_viewer_id, viewer) = seeded_board_actor(&state, cid).await;
        let (_member_id, member) = seeded_board_actor(&state, cid).await;
        let admin = seeded_admin_actor(&state).await;

        let actors: Vec<(Actor, StatusCode, Option<&str>)> = vec![
            (
                Actor::None,
                StatusCode::UNAUTHORIZED,
                Some("authentication required"),
            ),
            (agent_actor(own_agent, cid), StatusCode::OK, None),
            (
                agent_actor(foreign_agent, other_cid),
                StatusCode::NOT_FOUND,
                Some("resource not found"),
            ),
            (
                agent_actor(low_agent, cid),
                StatusCode::FORBIDDEN,
                Some(SEARCH_BOUNDARY_ERROR),
            ),
            (viewer, StatusCode::OK, None),
            (member, StatusCode::OK, None),
            (admin, StatusCode::OK, None),
            (local_board_actor(), StatusCode::OK, None),
        ];
        for (actor, expected_status, expected_error) in actors {
            let (status, body, _) = call_search(&state, actor.clone(), cid, "q=alpha").await;
            assert_eq!(status, expected_status, "search {body}");
            if let Some(error) = expected_error {
                assert_eq!(body["error"], error);
            }
            let (status, body, _) = call_extract(&state, actor, cid, "contains=alpha").await;
            assert_eq!(status, expected_status, "extract {body}");
            if let Some(error) = expected_error {
                assert_eq!(body["error"], error);
            }
        }

        let app = crate::app(state.clone());
        let mut req = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/companies/{cid}/search?q=alpha"))
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(6)));
        let response = app.oneshot(req).await.expect("oneshot");
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn search_me_uses_authenticated_user() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (user_b, actor_b) = seeded_board_actor(&state, cid).await;
        let own = seed_issue_in(
            &state,
            cid,
            "Alpha own task",
            None,
            None,
            None,
            None,
            Some(&user_a.to_string()),
        )
        .await;
        seed_issue_in(
            &state,
            cid,
            "Alpha other task",
            None,
            None,
            None,
            None,
            Some(&user_b.to_string()),
        )
        .await;

        let (status, body, _) = call_search(&state, actor_a, cid, "assigneeUserId=me").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["id"], own.to_string());

        let (status, body, _) = call_search(&state, actor_b, cid, "assigneeUserId=me").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 1);
        assert_ne!(results[0]["id"], own.to_string());

        let agent = seed_agent(&state, cid, "worker").await;
        let (status, body, _) =
            call_search(&state, agent_actor(agent, cid), cid, "assigneeUserId=me").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "assigneeUserId=me requires board authentication"
        );
    }

    #[tokio::test]
    async fn extract_validates_inputs() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user, actor) = seeded_board_actor(&state, cid).await;
        let long = "x".repeat(201);
        let cases: Vec<(String, &str)> = vec![
            (String::new(), "contains must be at least 2 characters"),
            (
                "contains=a".to_owned(),
                "contains must be at least 2 characters",
            ),
            (
                format!("contains={long}"),
                "contains must be at most 200 characters",
            ),
            (
                "contains=ab&kind=banana".to_owned(),
                "kind must be literal or url",
            ),
            (
                "contains=ab&scope=banana".to_owned(),
                "scope must be all, issues, comments, or documents",
            ),
            (
                "contains=ab&limit=banana".to_owned(),
                "limit must be an integer",
            ),
            (
                "contains=ab&limit=0".to_owned(),
                "limit must be between 1 and 200",
            ),
            (
                "contains=ab&offset=5001".to_owned(),
                "offset must be between 0 and 5000",
            ),
            (
                "contains=ab&updatedWithin=7d&updatedAfter=2026-01-01".to_owned(),
                "updatedWithin and updatedAfter cannot be used together",
            ),
        ];
        for (query, expected) in cases {
            let (status, body, _) = call_extract(&state, actor.clone(), cid, &query).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query} -> {body}");
            assert_eq!(body["error"], expected, "{query}");
        }
    }

    #[tokio::test]
    async fn search_validates_and_paginates() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user, actor) = seeded_board_actor(&state, cid).await;

        let bad_cases: Vec<(&str, &str)> = vec![
            (
                "sort=banana",
                "sort must be relevance, updated, created, or priority",
            ),
            ("projectId=banana", "projectId must be a UUID"),
            ("status=banana", "status contains an unsupported value"),
        ];
        for (query, expected) in bad_cases {
            let (status, body, _) = call_search(&state, actor.clone(), cid, query).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query} -> {body}");
            assert_eq!(body["error"], expected, "{query}");
        }

        let first = seed_issue(&state, cid, "Alpha one").await;
        set_status(&state, first, "todo").await;
        set_updated(&state, first, "2026-01-03T00:00:00.000Z").await;
        let second = seed_issue(&state, cid, "Beta alpha").await;
        set_status(&state, second, "in_progress").await;
        set_updated(&state, second, "2026-01-05T00:00:00.000Z").await;
        let third = seed_issue(&state, cid, "Gamma alpha").await;
        set_status(&state, third, "done").await;
        set_updated(&state, third, "2026-01-04T00:00:00.000Z").await;

        let (status, body, _) =
            call_search(&state, actor.clone(), cid, "q=alpha&limit=2&offset=0").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["id"], first.to_string());
        assert_eq!(results[1]["id"], second.to_string());
        assert_eq!(body["hasMore"], true);
        assert_eq!(body["countsByType"]["issue"], 3);
        assert_eq!(body["filterOptionCounts"]["status"]["todo"], 1);
        assert_eq!(body["filterOptionCounts"]["status"]["in_progress"], 1);
        assert_eq!(body["filterOptionCounts"]["status"]["done"], 1);
        assert!(body["filterOptionCounts"]["updatedWithin"]["24h"].is_number());

        let (status, body, _) =
            call_search(&state, actor.clone(), cid, "q=alpha&limit=2&offset=2").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["id"], third.to_string());
        assert_eq!(body["hasMore"], false);

        let (status, body, _) =
            call_search(&state, actor.clone(), cid, "q=alpha&status=todo").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["id"], first.to_string());
        assert_eq!(body["filterOptionCounts"]["status"]["done"], 1);
        assert_eq!(body["filterOptionCounts"]["displayStatus"]["todo"], 1);

        let store = &state.store;
        let label = store.create_label(cid, "Bug", "#112233").await.unwrap();
        let label = label["id"].as_str().unwrap();
        sqlx::query(
            "INSERT INTO issue_labels (issue_id, label_id, company_id, created_at) \
             VALUES (?, ?, ?, '2026-01-01T00:00:00.000Z')",
        )
        .bind(second.to_string())
        .bind(label.to_owned())
        .bind(cid.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        let labelled = format!("q=alpha&labelId={label}");
        let (_, body, _) = call_search(&state, actor, cid, &labelled).await;
        let results = body["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{body}");
        assert_eq!(results[0]["id"], second.to_string());
        assert_eq!(body["filterOptionCounts"]["labelId"][label], 1);
    }

    #[tokio::test]
    async fn private_material_never_contributes() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let (_user, actor) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;

        let foreign = seed_issue(&state, other_cid, "quokka foreign").await;
        let private = seed_issue(&state, cid, "quokka private").await;
        sql_exec(
            &state,
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            vec![private.to_string()],
        )
        .await;
        let hidden = seed_issue(&state, cid, "quokka hidden").await;
        sql_exec(
            &state,
            "UPDATE issues SET hidden_at = '2026-01-01T00:00:00.000Z' WHERE id = ?",
            vec![hidden.to_string()],
        )
        .await;
        let project = state
            .store
            .create_project(cid, None, "Secret project", None)
            .await
            .expect("project");
        sql_exec(
            &state,
            "UPDATE projects SET visibility = 'private' WHERE id = ?",
            vec![project.id.to_string()],
        )
        .await;
        let project_issue = seed_issue_in(
            &state,
            cid,
            "quokka project",
            None,
            None,
            Some(project.id),
            None,
            None,
        )
        .await;
        let visible = seed_issue(&state, cid, "Plain visible").await;
        seed_document(
            &state,
            cid,
            visible,
            "plan",
            "Notes",
            "quokka artifact body",
            Some(agent),
            None,
        )
        .await;
        seed_document(
            &state,
            cid,
            private,
            "plan",
            "Secret notes",
            "quokka secret body",
            Some(agent),
            None,
        )
        .await;
        let visible_plain = seed_issue(&state, cid, "Plain topic").await;
        seed_comment(
            &state,
            cid,
            visible_plain,
            "quokka secret comment",
            Some(r#"{"preset":"low_trust_review","disposition":"quarantined"}"#),
        )
        .await;

        let (status, body, text) = call_search(&state, actor.clone(), cid, "q=quokka").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["countsByType"]["issue"], 0);
        assert!(!text.contains("quokka foreign"));
        assert!(!text.contains("quokka private"));
        assert!(!text.contains("quokka hidden"));
        assert!(!text.contains("quokka project"));
        assert!(!text.contains(&foreign.to_string()));
        assert!(!text.contains(&private.to_string()));
        assert!(!text.contains(&hidden.to_string()));
        assert!(!text.contains(&project_issue.to_string()));

        let (status, body, _) =
            call_search(&state, actor.clone(), cid, "q=quokka&scope=artifacts").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["type"], "artifact");
        assert_eq!(results[0]["artifact"]["issueId"], visible.to_string());

        let (status, body, _) = call_search(
            &state,
            agent_actor(agent, cid),
            cid,
            "q=quokka&scope=comments",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["countsByType"]["comment"], 0);
        assert_eq!(body["results"].as_array().expect("results").len(), 0);

        let (status, body, _) = call_search(&state, actor, cid, "q=quokka&scope=comments").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["countsByType"]["comment"], 1);
    }

    fn result_by_id<'a>(results: &'a [Value], id: &str) -> &'a Value {
        results
            .iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("result {id} missing from {results:?}"))
    }

    #[tokio::test]
    async fn search_ranks_and_combines_sources() {
        let state = memory_state().await;
        let cid = seed_company(&state, "PAP").await;
        let (_user, actor) = seeded_board_actor(&state, cid).await;

        let exact_id_issue = seed_issue(&state, cid, "Unrelated topic").await;
        sql_exec(
            &state,
            "UPDATE issues SET identifier = 'PAP-42' WHERE id = ?",
            vec![exact_id_issue.to_string()],
        )
        .await;
        let phrase_issue = seed_issue(&state, cid, "Quarterly Budget Review").await;
        let shuffled_issue = seed_issue(&state, cid, "Budget Quarterly Outlook").await;
        let comment_issue = seed_issue(&state, cid, "Plain topic").await;
        let comment_id =
            seed_comment(&state, cid, comment_issue, "zebra quorum meeting", None).await;
        let typo_issue = seed_issue(&state, cid, "Handling invoices today").await;
        let wildcard_issue = seed_issue(&state, cid, "100% coverage_score plan").await;
        let emoji_issue = seed_issue(&state, cid, "🚀Launch zebra").await;

        let (status, body, _) = call_search(&state, actor.clone(), cid, "q=PAP-42").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        let top = result_by_id(results, &exact_id_issue.to_string());
        assert!(top["score"].as_i64().unwrap_or(0) >= 8000, "{top}");
        assert_eq!(top["href"], "/PAP/issues/PAP-42");

        let (status, body, _) =
            call_search(&state, actor.clone(), cid, "q=%22quarterly%20budget%22").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert!(
            result_by_id(results, &phrase_issue.to_string())["score"]
                .as_i64()
                .unwrap_or(0)
                >= 5000
        );

        let (status, body, _) = call_search(&state, actor.clone(), cid, "q=budget+quarterly").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        let phrase_score = result_by_id(results, &phrase_issue.to_string())["score"]
            .as_i64()
            .unwrap_or(0);
        let shuffled_score = result_by_id(results, &shuffled_issue.to_string())["score"]
            .as_i64()
            .unwrap_or(0);
        assert!(
            shuffled_score > phrase_score,
            "{phrase_score} {shuffled_score}"
        );

        let (status, body, _) = call_search(&state, actor.clone(), cid, "q=zebra+quorum").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        let comment_result = result_by_id(results, &comment_issue.to_string());
        let score = comment_result["score"].as_i64().unwrap_or(0);
        assert!((2000..3000).contains(&score), "{comment_result}");
        assert_eq!(comment_result["snippets"][0]["field"], "comment");
        assert!(
            comment_result["href"]
                .as_str()
                .unwrap_or_default()
                .ends_with(&format!("#comment-{comment_id}")),
            "{comment_result}"
        );

        let (status, body, _) = call_search(&state, actor.clone(), cid, "q=invoicse").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["id"], typo_issue.to_string());
        assert!(results[0]["score"].as_i64().unwrap_or(0) >= 1000);

        let (status, body, _) = call_search(&state, actor.clone(), cid, "q=100%25").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert!(
            results
                .iter()
                .any(|item| item["id"] == wildcard_issue.to_string())
        );

        let (status, body, _) = call_search(&state, actor.clone(), cid, "q=coverage_score").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert!(
            results
                .iter()
                .any(|item| item["id"] == wildcard_issue.to_string())
        );

        let (status, body, _) = call_search(&state, actor, cid, "q=zebra").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        let emoji_result = result_by_id(results, &emoji_issue.to_string());
        let title_snippet = emoji_result["snippets"]
            .as_array()
            .expect("snippets")
            .iter()
            .find(|piece| piece["field"] == "title")
            .expect("title snippet");
        assert_eq!(title_snippet["text"], "🚀Launch zebra");
        assert_eq!(title_snippet["highlights"][0]["start"], 9);
        assert_eq!(title_snippet["highlights"][0]["end"], 14);
    }

    #[tokio::test]
    async fn extract_deduplicates_and_caps_urls() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user, actor) = seeded_board_actor(&state, cid).await;
        let issue = seed_issue_in(
            &state,
            cid,
            "Link https://example.com/path.",
            Some("Mirror https://example.com/path again"),
            None,
            None,
            None,
            None,
        )
        .await;
        seed_comment(
            &state,
            cid,
            issue,
            "second https://other.dev/x, plus www.site.org/page and https://example.org/other today",
            None,
        )
        .await;
        seed_document(
            &state,
            cid,
            issue,
            "plan",
            "Doc",
            "https://example.com/path",
            None,
            None,
        )
        .await;

        let (status, body, _) =
            call_extract(&state, actor.clone(), cid, "contains=example.com&kind=url").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 1);
        let matches = results[0]["matches"].as_array().expect("matches");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["value"], "https://example.com/path");
        assert_eq!(matches[0]["field"], "title");
        assert_eq!(results[0]["matchesTruncated"], false);
        assert_eq!(body["truncated"], false);

        let (status, body, _) =
            call_extract(&state, actor.clone(), cid, "contains=other.dev&kind=url").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let matches = body["results"][0]["matches"].as_array().expect("matches");
        assert_eq!(matches[0]["value"], "https://other.dev/x");
        assert_eq!(matches[0]["field"], "comment");

        let (status, body, _) =
            call_extract(&state, actor.clone(), cid, "contains=site.org&kind=url").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let matches = body["results"][0]["matches"].as_array().expect("matches");
        assert_eq!(matches[0]["value"], "www.site.org/page");

        let (status, body, _) = call_extract(
            &state,
            actor.clone(),
            cid,
            "contains=example&kind=url&matchesPerIssue=1",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results[0]["matches"].as_array().expect("matches").len(), 1);
        assert_eq!(results[0]["matchesTruncated"], true);
        assert_eq!(body["truncated"], true);

        let (status, body, _) =
            call_extract(&state, actor.clone(), cid, "contains=EXAMPLE&kind=literal").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let matches = body["results"][0]["matches"].as_array().expect("matches");
        assert!(
            matches.iter().any(|entry| entry["value"]
                .as_str()
                .unwrap_or_default()
                .eq_ignore_ascii_case("example")),
            "{matches:?}"
        );
    }

    #[tokio::test]
    async fn budget_is_shared_and_slides() {
        let cid = Uuid::new_v4();
        let mut buckets: HashMap<(Uuid, bool, String), VecDeque<Instant>> = HashMap::new();
        let key = (cid, false, "user-x".to_owned());
        let start = Instant::now();
        for _ in 0..60 {
            let admission = consume_search_limit(&mut buckets, key.clone(), start);
            assert!(admission.retry_after_seconds.is_none());
        }
        let denied = consume_search_limit(&mut buckets, key.clone(), start);
        assert_eq!(denied.remaining, 0);
        assert!(denied.retry_after_seconds.unwrap_or(0) >= 1);
        let other = consume_search_limit(&mut buckets, (cid, true, "agent-y".to_owned()), start);
        assert!(other.retry_after_seconds.is_none());
        let later = start + Duration::from_secs(61);
        let admitted = consume_search_limit(&mut buckets, key, later);
        assert!(admitted.retry_after_seconds.is_none());

        let state = memory_state().await;
        let company = seed_company(&state, "AC").await;
        let (_user, actor) = seeded_board_actor(&state, company).await;
        for _ in 0..3 {
            let (status, _, _) = call_search(&state, actor.clone(), company, "sort=banana").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        for _ in 0..30 {
            let (status, body, _) = call_search(&state, actor.clone(), company, "q=x").await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        for _ in 0..30 {
            let (status, body, _) =
                call_extract(&state, actor.clone(), company, "contains=ab").await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, body, _) = call_search(&state, actor, company, "q=x").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["error"], "Search rate limit exceeded");
        assert!(body["retryAfterSeconds"].as_u64().unwrap_or(0) >= 1);
    }

    #[tokio::test]
    async fn repeat_search_uses_live_content() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user, actor) = seeded_board_actor(&state, cid).await;
        let issue = seed_issue(&state, cid, "Plain topic").await;
        let comment_id = seed_comment(&state, cid, issue, "willow tree grows", None).await;
        let document_id = seed_document(
            &state,
            cid,
            issue,
            "plan",
            "Plan",
            "willow document body",
            None,
            None,
        )
        .await;

        let (status, body1, _) =
            call_search(&state, actor.clone(), cid, "q=willow&scope=comments").await;
        assert_eq!(status, StatusCode::OK, "{body1}");
        let (status, body2, _) =
            call_search(&state, actor.clone(), cid, "q=willow&scope=comments").await;
        assert_eq!(status, StatusCode::OK, "{body2}");
        assert_eq!(body1, body2);
        assert_eq!(body1["results"].as_array().expect("results").len(), 1);

        sql_exec(
            &state,
            "UPDATE issue_comments SET body = 'birch tree grows' WHERE id = ?",
            vec![comment_id.to_string()],
        )
        .await;
        let (status, body, _) =
            call_search(&state, actor.clone(), cid, "q=willow&scope=comments").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["results"].as_array().expect("results").len(), 0);
        let (status, body, _) =
            call_search(&state, actor.clone(), cid, "q=birch&scope=comments").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["results"].as_array().expect("results");
        assert_eq!(results.len(), 1);
        assert!(
            results[0]["snippet"]
                .as_str()
                .unwrap_or_default()
                .contains("birch")
        );

        let (status, body, _) = call_extract(&state, actor.clone(), cid, "contains=willow").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["results"].as_array().expect("results").len(), 1);
        sql_exec(
            &state,
            "UPDATE documents SET latest_body = 'oak document body' WHERE id = ?",
            vec![document_id.to_string()],
        )
        .await;
        let (status, body, _) = call_extract(&state, actor.clone(), cid, "contains=willow").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["results"].as_array().expect("results").len(), 0);
        let (status, body, _) = call_extract(&state, actor, cid, "contains=oak").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["results"].as_array().expect("results").len(), 1);
    }
}
