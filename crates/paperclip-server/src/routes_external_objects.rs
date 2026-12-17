//! External objects linked to issues (W2-11): cached provider
//! snapshots and their mention provenance. Read routes project stored
//! snapshots and perform no network calls; provider resolution and
//! refresh writes belong to W2-11b.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::StreamExt;
use paperclip_db::StoreError;
use paperclip_db::StoreResult;
use paperclip_db::external_objects::{
    ExternalMentionInput, ExternalRefreshActor, ExternalRefreshClaim, ExternalRefreshOutcome,
    ExternalSource,
};
use paperclip_db::tree_control::TreeControlActor;
use paperclip_domain::{HeartbeatRunStatus, Issue, IssueStatus};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::{ApiError, ApiResult};
use crate::routes_issues::board_user_id;
use crate::routes_tree_control::tree_board_actor;
use crate::services::authorization::{DecideAction, DecideActor, DecideResource, decide};
use crate::services::external_object_refresh::{
    ExternalTransport, ReqwestTransport, resolve_external_object_with,
};
use crate::services::trust_preset::{
    IssueTrustContext, SourceTrustActor, is_low_trust_quarantined, resolve_actor_source_trust_state,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/issues/{id}/external-objects",
            get(list_external_objects),
        )
        .route(
            "/api/issues/{id}/external-object-summary",
            get(get_external_object_summary),
        )
        .route(
            "/api/companies/{companyId}/issues/external-object-summaries",
            post(get_external_object_summaries),
        )
        .route(
            "/api/issues/{id}/external-objects/refresh",
            post(refresh_external_objects),
        )
}

const MAX_URL_BYTES: usize = 2048;
const MAX_URLS_PER_SOURCE: usize = 50;
const MAX_BATCH_IDS: usize = 1000;
const SAFE_INTEGER_MAX: u64 = 9_007_199_254_740_991;

fn column_text(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<String> {
    row.try_get::<String, _>(name)
        .map_err(|err| StoreError::InvalidData(name.to_owned(), err.to_string()))
}

fn column_opt_text(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<Option<String>> {
    row.try_get::<Option<String>, _>(name)
        .map_err(|err| StoreError::InvalidData(name.to_owned(), err.to_string()))
}

fn column_opt_uuid(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<Option<Uuid>> {
    match column_opt_text(row, name)? {
        Some(text) => Uuid::parse_str(&text)
            .map(Some)
            .map_err(|err| StoreError::InvalidData(name.to_owned(), err.to_string())),
        None => Ok(None),
    }
}

/// Detect external links in one source text. Quarantined low-trust
/// sources yield nothing. Accepted URLs are canonicalized (query and
/// fragment stripped, credentials refused, host lowercased, default
/// port dropped) and deduped by canonical identity hash, first wins.
pub(crate) fn detect_external_links(
    text: &str,
    trust: Option<&Value>,
) -> Vec<ExternalMentionInput> {
    if is_low_trust_quarantined(trust) {
        return Vec::new();
    }
    let stripped = crate::issue_references::strip_markdown_code(text);
    let mut accepted: Vec<ExternalMentionInput> = Vec::new();
    let mut seen_hashes: BTreeSet<String> = BTreeSet::new();
    let bytes = stripped.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && accepted.len() < MAX_URLS_PER_SOURCE {
        let Some(token) = scan_url_token(&stripped, index) else {
            index += 1;
            continue;
        };
        let token_end = index + token.len();
        let trimmed = crate::issue_references::trim_trailing_punctuation(token);
        if let Some(input) = canonicalize_token(trimmed)
            && seen_hashes.insert(input.canonical_hash.clone())
        {
            accepted.push(input);
        }
        index = token_end.max(index + 1);
    }
    accepted
}

/// Find an `http(s)://` token starting at or after `start`, ending at
/// whitespace or an angle bracket or parenthesis. Returns the token
/// slice and leaves trimming to the caller.
fn scan_url_token(text: &str, start: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let window = &bytes[i..];
        let scheme_len = if window.len() >= 8 && window[..8].eq_ignore_ascii_case(b"https://") {
            Some(8)
        } else if window.len() >= 7 && window[..7].eq_ignore_ascii_case(b"http://") {
            Some(7)
        } else {
            None
        };
        if let Some(scheme_len) = scheme_len {
            let mut end = i + scheme_len;
            while end < bytes.len() {
                let byte = bytes[end];
                if byte.is_ascii_whitespace() || matches!(byte, b'<' | b'>' | b'(' | b')') {
                    break;
                }
                end += 1;
            }
            return Some(&text[i..end]);
        }
        i += 1;
    }
    None
}

fn canonicalize_token(token: &str) -> Option<ExternalMentionInput> {
    if token.len() > MAX_URL_BYTES
        || crate::issue_references::parse_issue_reference_href(token).is_some()
    {
        return None;
    }
    let url = reqwest::Url::parse(token).ok()?;
    let scheme = url.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let host_port = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.clone(),
    };
    let path = if url.path().is_empty() {
        "/".to_owned()
    } else {
        url.path().to_owned()
    };
    if paperclip_domain::redaction::redact_text(&path) != path {
        return None;
    }
    let identity = json!({"host": host_port, "path": path, "scheme": scheme});
    if let Some(github) = github_input(&scheme, &host, url.port(), &path) {
        return Some(github);
    }
    let hash = sha256_hex(&serde_json::to_string(&identity).ok()?);
    let canonical_url = format!("{scheme}://{host_port}{path}");
    Some(ExternalMentionInput {
        canonical_url: canonical_url.clone(),
        canonical_identity: identity,
        canonical_hash: hash.clone(),
        provider_key: "url".to_owned(),
        detector_key: "generic-url".to_owned(),
        object_type: "link".to_owned(),
        external_id: hash,
        display_key: None,
        icon_key: None,
        display_title: canonical_url,
        confidence: "possible".to_owned(),
    })
}

fn github_input(
    scheme: &str,
    host: &str,
    port: Option<u16>,
    path: &str,
) -> Option<ExternalMentionInput> {
    if scheme != "https" || port.is_some() {
        return None;
    }
    if host != "github.com" && host != "www.github.com" {
        return None;
    }
    let segments: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if segments.len() != 4 {
        return None;
    }
    let (owner, repo, kind, number) = (segments[0], segments[1], segments[2], segments[3]);
    if kind != "pull" && kind != "issues" {
        return None;
    }
    for part in [owner, repo] {
        if part == "." || part == ".." || part.is_empty() {
            return None;
        }
        if !part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return None;
        }
    }
    if number.is_empty()
        || number.starts_with('0')
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let parsed: u64 = number.parse().ok()?;
    if parsed == 0 || parsed > SAFE_INTEGER_MAX {
        return None;
    }
    let owner_lc = owner.to_ascii_lowercase();
    let repo_lc = repo.to_ascii_lowercase();
    let normalized_path = format!("/{owner_lc}/{repo_lc}/{kind}/{number}");
    let identity = json!({
        "host": "github.com",
        "path": normalized_path,
        "scheme": "https",
    });
    let hash = sha256_hex(&serde_json::to_string(&identity).ok()?);
    Some(ExternalMentionInput {
        canonical_url: format!("https://github.com{normalized_path}"),
        canonical_identity: identity,
        canonical_hash: hash,
        provider_key: "github".to_owned(),
        detector_key: "github".to_owned(),
        object_type: if kind == "pull" {
            "pull_request".to_owned()
        } else {
            "issue".to_owned()
        },
        external_id: format!("{owner_lc}/{repo_lc}#{kind}/{number}"),
        display_key: Some(
            if kind == "pull" {
                "GitHub Pull Request"
            } else {
                "GitHub Issue"
            }
            .to_owned(),
        ),
        icon_key: Some("github".to_owned()),
        display_title: format!("{owner_lc}/{repo_lc}#{number}"),
        confidence: "exact".to_owned(),
    })
}

/// Whether external objects are enabled by the experimental flag.
/// An absent settings row reads as disabled.
pub(crate) async fn external_objects_enabled(state: &AppState) -> Result<bool, ApiError> {
    state
        .store
        .external_objects_enabled()
        .await
        .map_err(ApiError::from)
}

/// Best-effort source sync for write hooks: skipped entirely while the
/// feature is disabled, and failures warn with kind and IDs only so
/// the originating mutation still succeeds.
pub(crate) async fn sync_external_source_safely(
    state: &AppState,
    cid: Uuid,
    issue: Uuid,
    source: ExternalSource,
) {
    let (kind, record_id) = match source {
        ExternalSource::Title => ("title", None),
        ExternalSource::Description => ("description", None),
        ExternalSource::Comment(id) => ("comment", Some(id)),
        ExternalSource::Document(id) => ("document", Some(id)),
    };
    match state.store.external_objects_enabled().await {
        Ok(true) => {}
        Ok(false) => return,
        Err(err) => {
            tracing::warn!(
                company_id = %cid,
                issue_id = %issue,
                source_kind = kind,
                source_record_id = ?record_id,
                error = %err,
                "external object enabled check failed; skipping sync"
            );
            return;
        }
    }
    if let Err(err) = state
        .store
        .sync_external_object_source(cid, issue, source, |text, trust| {
            detect_external_links(text, trust)
        })
        .await
    {
        tracing::warn!(
            company_id = %cid,
            issue_id = %issue,
            source_kind = kind,
            source_record_id = ?record_id,
            error = %err,
            "external object source sync failed"
        );
    }
}

struct ExternalIssueRow {
    id: Uuid,
    project_id: Option<Uuid>,
    visibility: String,
    created_by_agent_id: Option<String>,
    assignee_agent_id: Option<String>,
    conversation_agent_id: Option<String>,
    conversation_user_id: Option<String>,
}

fn external_issue_from(row: &sqlx::any::AnyRow) -> StoreResult<ExternalIssueRow> {
    Ok(ExternalIssueRow {
        id: Uuid::parse_str(&column_text(row, "id")?)
            .map_err(|err| StoreError::InvalidData("id".to_owned(), err.to_string()))?,
        project_id: column_opt_uuid(row, "project_id")?,
        visibility: column_text(row, "visibility")?,
        created_by_agent_id: column_opt_text(row, "created_by_agent_id")?,
        assignee_agent_id: column_opt_text(row, "assignee_agent_id")?,
        conversation_agent_id: column_opt_text(row, "conversation_agent_id")?,
        conversation_user_id: column_opt_text(row, "conversation_user_id")?,
    })
}

async fn load_external_issue_rows(
    state: &AppState,
    cid: Uuid,
    ids: &BTreeSet<Uuid>,
) -> Result<Vec<ExternalIssueRow>, ApiError> {
    let mut rows = Vec::new();
    let ordered: Vec<Uuid> = ids.iter().copied().collect();
    for chunk in ordered.chunks(200) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            "SELECT id, project_id, visibility, created_by_agent_id, \
                    assignee_agent_id, conversation_agent_id, \
                    conversation_user_id \
             FROM issues WHERE company_id = ? AND id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let fetched = query
            .fetch_all(state.store.pool())
            .await
            .map_err(|err| ApiError::from(StoreError::Database(err)))?;
        for row in &fetched {
            rows.push(external_issue_from(row)?);
        }
    }
    Ok(rows)
}

fn normalized_responsible(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "local-board" {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Intersect requested IDs with the issues this actor may read in the
/// company: board tree visibility (plus personal-conversation owner)
/// for board actors; project authorization, open/private rules,
/// conversation matching and the low-trust run boundary for agents.
async fn readable_external_ids(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    ids: BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, ApiError> {
    if ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let rows = load_external_issue_rows(state, cid, &ids).await?;
    match actor {
        Actor::Board { .. } => {
            let Some(board) = tree_board_actor(actor) else {
                return Err(ApiError::forbidden("board access required"));
            };
            let base = state
                .store
                .readable_tree_issues(cid, &board, &ids)
                .await
                .map_err(ApiError::from)?;
            let board_user = board_user_id(actor);
            Ok(rows
                .into_iter()
                .filter(|row| base.contains(&row.id))
                .filter(|row| match &row.conversation_user_id {
                    Some(owner) => owner == &board_user,
                    None => true,
                })
                .map(|row| row.id)
                .collect())
        }
        Actor::Agent {
            agent_id,
            responsible_user_id,
            run_id,
            ..
        } => {
            let responsible = normalized_responsible(responsible_user_id);
            let agent_text = agent_id.to_string();
            let mut project_allowed: HashMap<Option<Uuid>, bool> = HashMap::new();
            let mut readable: BTreeSet<Uuid> = BTreeSet::new();
            for row in &rows {
                if !agent_row_visible(
                    state,
                    cid,
                    row,
                    *agent_id,
                    &agent_text,
                    responsible.as_deref(),
                    *run_id,
                    &mut project_allowed,
                )
                .await?
                {
                    continue;
                }
                readable.insert(row.id);
            }
            Ok(readable)
        }
        Actor::None => Ok(BTreeSet::new()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn agent_row_visible(
    state: &AppState,
    cid: Uuid,
    row: &ExternalIssueRow,
    agent_id: Uuid,
    agent_text: &str,
    responsible: Option<&str>,
    run_id: Option<Uuid>,
    project_allowed: &mut HashMap<Option<Uuid>, bool>,
) -> Result<bool, ApiError> {
    if let Some(conversation_agent) = &row.conversation_agent_id {
        if conversation_agent != agent_text {
            return Ok(false);
        }
        if row.conversation_user_id.is_some() && row.conversation_user_id.as_deref() != responsible
        {
            return Ok(false);
        }
    }
    let allowed = match project_allowed.get(&row.project_id) {
        Some(allowed) => *allowed,
        None => {
            let inputs = state
                .store
                .load_authorization_inputs(cid, "agent", agent_text, responsible, row.project_id)
                .await
                .map_err(ApiError::from)?;
            let actor = DecideActor::Agent {
                agent_id: agent_text.to_owned(),
                company_id: cid,
                on_behalf_of_user_id: responsible.map(str::to_owned),
            };
            let resource = DecideResource::Project {
                company_id: cid,
                project_id: row.project_id,
            };
            let decision = decide(&actor, DecideAction::ProjectRead, &resource, &inputs);
            project_allowed.insert(row.project_id, decision.allowed);
            decision.allowed
        }
    };
    if !allowed {
        return Ok(false);
    }
    if row.visibility == "private" {
        let in_scope = match responsible {
            Some(user) => {
                let tree_actor = TreeControlActor {
                    user_id: user.to_owned(),
                    instance_admin: false,
                };
                state
                    .store
                    .readable_tree_issues(cid, &tree_actor, &BTreeSet::from([row.id]))
                    .await
                    .map_err(ApiError::from)?
                    .contains(&row.id)
            }
            None => false,
        };
        let is_assignee_or_creator = row.assignee_agent_id.as_deref() == Some(agent_text)
            || row.created_by_agent_id.as_deref() == Some(agent_text);
        if !in_scope && !is_assignee_or_creator {
            return Ok(false);
        }
    }
    let context = IssueTrustContext {
        issue_id: row.id,
        company_id: cid,
        project_id: row.project_id,
    };
    let trust_actor = SourceTrustActor {
        agent_id: Some(agent_id),
        run_id,
    };
    if resolve_actor_source_trust_state(&state.store, &context, &trust_actor)
        .await
        .is_err()
    {
        return Ok(false);
    }
    Ok(true)
}

fn concealed_issue() -> ApiError {
    ApiError::not_found("Issue not found")
}

/// Load one issue by trimmed, uppercased reference for the
/// external-object reads. Missing, foreign-company and unreadable
/// issues share one concealed 404; anonymous callers get 401.
pub(crate) async fn issue_for_external_objects(
    state: &AppState,
    actor: &Actor,
    reference: &str,
) -> Result<Issue, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue = state
        .store
        .get_issue_by_ref(&reference.trim().to_ascii_uppercase())
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => concealed_issue(),
            other => ApiError::from(other),
        })?;
    if !actor.can_access_company(issue.company_id) {
        return Err(concealed_issue());
    }
    let readable =
        readable_external_ids(state, actor, issue.company_id, BTreeSet::from([issue.id])).await?;
    if !readable.contains(&issue.id) {
        return Err(concealed_issue());
    }
    Ok(issue)
}

fn empty_summary() -> Value {
    summarize_objects(&[])
}

fn severity_rank(tone: &str) -> i32 {
    match tone {
        "neutral" | "muted" => 0,
        "success" => 1,
        "info" => 2,
        "warning" => 3,
        "danger" => 4,
        _ => 0,
    }
}

fn summarize_objects(objects: &[Value]) -> Value {
    let mut by_status_category: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_liveness: BTreeMap<String, usize> = BTreeMap::new();
    let mut highest_severity = "neutral".to_owned();
    let mut projected: Vec<Value> = Vec::with_capacity(objects.len());
    for object in objects {
        let text_field = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let status_category = text_field("statusCategory");
        let liveness = text_field("liveness");
        *by_status_category.entry(status_category).or_default() += 1;
        *by_liveness.entry(liveness.clone()).or_default() += 1;
        let effective_tone: String = match liveness.as_str() {
            "auth_required" | "unreachable" => "danger".to_owned(),
            "rate_limited" | "stale" => "warning".to_owned(),
            _ => {
                let tone = text_field("statusTone");
                if tone.is_empty() {
                    "neutral".to_owned()
                } else {
                    tone
                }
            }
        };
        if severity_rank(&effective_tone) > severity_rank(&highest_severity) {
            highest_severity = effective_tone;
        }
        projected.push(json!({
            "id": object.get("id").cloned().unwrap_or(Value::Null),
            "providerKey": object.get("providerKey").cloned().unwrap_or(Value::Null),
            "objectType": object.get("objectType").cloned().unwrap_or(Value::Null),
            "displayKey": object.get("displayKey").cloned().unwrap_or(Value::Null),
            "iconKey": object.get("iconKey").cloned().unwrap_or(Value::Null),
            "displayTitle": object.get("displayTitle").cloned().unwrap_or(Value::Null),
            "statusIconKey": object.get("statusIconKey").cloned().unwrap_or(Value::Null),
            "statusCategory": object.get("statusCategory").cloned().unwrap_or(Value::Null),
            "statusTone": object.get("statusTone").cloned().unwrap_or(Value::Null),
            "liveness": object.get("liveness").cloned().unwrap_or(Value::Null),
            "isTerminal": object.get("isTerminal").cloned().unwrap_or(Value::Null),
        }));
    }
    let count = |map: &BTreeMap<String, usize>, key: &str| map.get(key).copied().unwrap_or(0);
    json!({
        "total": objects.len(),
        "byStatusCategory": by_status_category,
        "byLiveness": by_liveness,
        "highestSeverity": highest_severity,
        "staleCount": count(&by_liveness, "stale"),
        "authRequiredCount": count(&by_liveness, "auth_required"),
        "unreachableCount": count(&by_liveness, "unreachable"),
        "objects": projected,
    })
}

fn summary_for_groups(groups: &[Value]) -> Value {
    let objects: Vec<Value> = groups
        .iter()
        .filter_map(|group| group.get("object"))
        .filter(|object| !object.is_null())
        .cloned()
        .collect();
    summarize_objects(&objects)
}

/// `GET /api/issues/{id}/external-objects`
async fn list_external_objects(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let issue = issue_for_external_objects(&state, &actor, &id).await?;
    if !external_objects_enabled(&state).await? {
        return Ok(Json(json!([])).into_response());
    }
    let groups = state
        .store
        .list_external_object_groups(
            issue.company_id,
            &BTreeSet::from([issue.id]),
            paperclip_domain::now(),
        )
        .await
        .map_err(ApiError::from)?;
    let items = groups.get(&issue.id).cloned().unwrap_or_default();
    Ok(Json(items).into_response())
}

/// `GET /api/issues/{id}/external-object-summary`
async fn get_external_object_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let issue = issue_for_external_objects(&state, &actor, &id).await?;
    if !external_objects_enabled(&state).await? {
        return Ok(Json(empty_summary()).into_response());
    }
    let groups = state
        .store
        .list_external_object_groups(
            issue.company_id,
            &BTreeSet::from([issue.id]),
            paperclip_domain::now(),
        )
        .await
        .map_err(ApiError::from)?;
    let summary = match groups.get(&issue.id) {
        Some(issue_groups) => summary_for_groups(issue_groups),
        None => empty_summary(),
    };
    Ok(Json(summary).into_response())
}

fn is_hyphenated_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && [8usize, 13, 18, 23]
            .iter()
            .all(|index| bytes[*index] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| [8usize, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
}

fn parse_batch_body(body: Result<Json<Value>, JsonRejection>) -> ApiResult<BTreeSet<Uuid>> {
    let Json(value) = body.map_err(|err| match err {
        JsonRejection::JsonSyntaxError(_) => ApiError::bad_request("Invalid JSON body"),
        _ => ApiError::bad_request("Validation error"),
    })?;
    let invalid = || ApiError::bad_request("Validation error");
    let object = value.as_object().ok_or_else(invalid)?;
    if object.len() != 1 {
        return Err(invalid());
    }
    let raw_ids = object
        .get("issueIds")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if raw_ids.len() > MAX_BATCH_IDS {
        return Err(invalid());
    }
    let mut ids = BTreeSet::new();
    for raw in raw_ids {
        let text = raw.as_str().ok_or_else(invalid)?;
        if !is_hyphenated_uuid(text) {
            return Err(invalid());
        }
        let parsed = Uuid::parse_str(text).map_err(|_| invalid())?;
        ids.insert(parsed);
    }
    Ok(ids)
}

/// `POST /api/companies/{companyId}/issues/external-object-summaries`
async fn get_external_object_summaries(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let cid = Uuid::parse_str(&company_id).map_err(|_| ApiError::resource_not_found())?;
    if !actor.can_access_company(cid) {
        return Err(ApiError::resource_not_found());
    }
    state
        .store
        .get_company(cid)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::resource_not_found(),
            other => ApiError::from(other),
        })?;
    let requested = parse_batch_body(body)?;
    if !external_objects_enabled(&state).await? {
        return Ok(Json(json!({"summaries": {}})).into_response());
    }
    let readable = readable_external_ids(&state, &actor, cid, requested).await?;
    if readable.is_empty() {
        return Ok(Json(json!({"summaries": {}})).into_response());
    }
    let groups = state
        .store
        .list_external_object_groups(cid, &readable, paperclip_domain::now())
        .await
        .map_err(ApiError::from)?;
    let mut summaries = serde_json::Map::new();
    for (issue_id, issue_groups) in &groups {
        let summary = summary_for_groups(issue_groups);
        if summary["total"].as_u64().unwrap_or(0) > 0 {
            summaries.insert(issue_id.to_string(), summary);
        }
    }
    Ok(Json(json!({"summaries": summaries})).into_response())
}

fn checkout_conflict_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "Issue checkout conflict",
            "details": {"code": "issue_write_assignee_run_lock"},
        })),
    )
        .into_response()
}

async fn agent_checkout_valid(
    state: &AppState,
    issue: &Issue,
    agent_id: Uuid,
    run_id: Uuid,
) -> Result<bool, ApiError> {
    let run = match state.store.get_run(run_id).await {
        Ok(run) => run,
        Err(StoreError::NotFound(_)) => return Ok(false),
        Err(other) => return Err(ApiError::from(other)),
    };
    if run.company_id != issue.company_id || run.agent_id != agent_id {
        return Ok(false);
    }
    if run.status != HeartbeatRunStatus::Running {
        return Ok(false);
    }
    let linked = run.issue_id == Some(issue.id) || issue.checkout_run_id == Some(run_id);
    if !linked || issue.checkout_run_id != Some(run_id) {
        return Ok(false);
    }
    if issue
        .execution_run_id
        .is_some_and(|execution| execution != run_id)
    {
        return Ok(false);
    }
    Ok(true)
}

fn parse_refresh_body(body: Result<Json<Value>, JsonRejection>) -> ApiResult<Option<Vec<Uuid>>> {
    let Json(value) = body.map_err(|err| match err {
        JsonRejection::JsonSyntaxError(_) => ApiError::bad_request("Invalid JSON body"),
        _ => ApiError::bad_request("Validation error"),
    })?;
    let invalid = || ApiError::bad_request("Validation error");
    let object = value.as_object().ok_or_else(invalid)?;
    if object.is_empty() {
        return Ok(None);
    }
    if object.len() != 1 {
        return Err(invalid());
    }
    let raw_ids = object
        .get("objectIds")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if raw_ids.len() > 50 {
        return Err(invalid());
    }
    let mut ids: Vec<Uuid> = Vec::new();
    for raw in raw_ids {
        let text = raw.as_str().ok_or_else(invalid)?;
        if !is_hyphenated_uuid(text) {
            return Err(invalid());
        }
        let parsed = Uuid::parse_str(text).map_err(|_| invalid())?;
        if !ids.contains(&parsed) {
            ids.push(parsed);
        }
    }
    Ok(Some(ids))
}

enum RefreshItem {
    Entry(Value),
    Skip,
    AuthorityChanged,
    Failed(ApiError),
}

/// `POST /api/issues/{id}/external-objects/refresh`
async fn refresh_external_objects(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    refresh_with_transport::<ReqwestTransport>(&state, actor, id, body, None).await
}

async fn refresh_with_transport<T: ExternalTransport + ?Sized>(
    state: &AppState,
    actor: Actor,
    reference: String,
    body: Result<Json<Value>, JsonRejection>,
    transport: Option<&T>,
) -> Result<Response, ApiError> {
    let issue = issue_for_external_objects(state, &actor, &reference).await?;
    actor.require_company(issue.company_id)?;
    let (log_actor_type, log_actor_id, log_agent_id, log_run_id, responsible_owned) = match &actor {
        Actor::Board { .. } => ("user", board_user_id(&actor), None, None, None),
        Actor::Agent {
            agent_id,
            responsible_user_id,
            run_id,
            ..
        } => (
            "agent",
            agent_id.to_string(),
            Some(*agent_id),
            *run_id,
            normalized_responsible(responsible_user_id),
        ),
        Actor::None => {
            return Err(ApiError::unauthorized("authentication required"));
        }
    };
    if let Actor::Agent {
        agent_id, run_id, ..
    } = &actor
    {
        let context = IssueTrustContext {
            issue_id: issue.id,
            company_id: issue.company_id,
            project_id: issue.project_id,
        };
        let trust_actor = SourceTrustActor {
            agent_id: Some(*agent_id),
            run_id: *run_id,
        };
        let trusted = matches!(
            resolve_actor_source_trust_state(&state.store, &context, &trust_actor).await,
            Ok(state) if state.stamp().is_none()
        );
        if !trusted {
            return Err(ApiError::forbidden(
                "Agent cannot refresh external objects in this trust context",
            ));
        }
        match issue.assignee_agent_id {
            None => {
                if let Some(human) = &issue.assignee_user_id
                    && responsible_owned.as_deref() != Some(human.as_str())
                {
                    return Err(ApiError::forbidden(
                        "Agent cannot mutate another person's issue",
                    ));
                }
            }
            Some(assignee) if assignee != *agent_id => {
                if issue.status == IssueStatus::InProgress {
                    return Ok(checkout_conflict_response());
                }
                return Err(ApiError::forbidden(
                    "Agent cannot mutate another agent's issue",
                ));
            }
            Some(_) => {
                if issue.status == IssueStatus::InProgress {
                    let Some(run_id) = *run_id else {
                        return Err(ApiError::unauthorized("Agent run id required"));
                    };
                    if !agent_checkout_valid(state, &issue, *agent_id, run_id).await? {
                        return Ok(checkout_conflict_response());
                    }
                }
            }
        }
    }
    let selection = parse_refresh_body(body)?;
    let mut refreshed: Vec<Value> = Vec::new();
    if external_objects_enabled(state).await? {
        let sources = state
            .store
            .list_external_source_records(issue.company_id, issue.id)
            .await
            .map_err(ApiError::from)?;
        for source in sources {
            sync_external_source_safely(state, issue.company_id, issue.id, source).await;
        }
        let groups = state
            .store
            .list_external_object_groups(
                issue.company_id,
                &BTreeSet::from([issue.id]),
                paperclip_domain::now(),
            )
            .await
            .map_err(ApiError::from)?;
        let mut ordered_ids: Vec<Uuid> = Vec::new();
        if let Some(issue_groups) = groups.get(&issue.id) {
            for group in issue_groups {
                if let Some(text) = group["object"]["id"].as_str()
                    && let Ok(parsed) = Uuid::parse_str(text)
                    && !ordered_ids.contains(&parsed)
                {
                    ordered_ids.push(parsed);
                }
            }
        }
        let selected: Vec<Uuid> = match &selection {
            Some(wanted) => ordered_ids
                .into_iter()
                .filter(|id| wanted.contains(id))
                .take(50)
                .collect(),
            None => ordered_ids.into_iter().take(50).collect(),
        };
        let cid = issue.company_id;
        let issue_id = issue.id;
        let actor_id_owned = log_actor_id.clone();
        let futures = selected.into_iter().map(|object_id| {
            let state = state.clone();
            let actor_id_owned = actor_id_owned.clone();
            let responsible_owned = responsible_owned.clone();
            async move {
                let refresh_actor = ExternalRefreshActor {
                    actor_id: &actor_id_owned,
                    agent_id: log_agent_id,
                    run_id: log_run_id,
                    responsible_user_id: responsible_owned.as_deref(),
                };
                let claim = state
                    .store
                    .claim_external_refresh(
                        cid,
                        issue_id,
                        object_id,
                        paperclip_domain::now(),
                        &refresh_actor,
                    )
                    .await;
                match claim {
                    Err(err) => RefreshItem::Failed(ApiError::from(err)),
                    Ok(ExternalRefreshClaim::Gone) => RefreshItem::Skip,
                    Ok(ExternalRefreshClaim::AgentAuthorityChanged) => {
                        RefreshItem::AuthorityChanged
                    }
                    Ok(ExternalRefreshClaim::Backoff(object)) => RefreshItem::Entry(json!({
                        "object": object,
                        "refreshed": false,
                        "reason": "backoff",
                    })),
                    Ok(ExternalRefreshClaim::InProgress(object)) => RefreshItem::Entry(json!({
                        "object": object,
                        "refreshed": false,
                        "reason": "refresh_in_progress",
                    })),
                    Ok(ExternalRefreshClaim::Claimed { object, token }) => {
                        let outcome = match transport {
                            Some(transport) => {
                                resolve_external_object_with(&state, cid, &object, transport).await
                            }
                            None => {
                                crate::services::external_object_refresh::resolve_external_object(
                                    &state, cid, &object,
                                )
                                .await
                            }
                        };
                        let completed = state
                            .store
                            .complete_external_refresh(
                                cid,
                                issue_id,
                                object_id,
                                token,
                                paperclip_domain::now(),
                                &outcome,
                                &refresh_actor,
                            )
                            .await;
                        match completed {
                            Err(err) => RefreshItem::Failed(ApiError::from(err)),
                            Ok(None) => RefreshItem::Skip,
                            Ok(Some((current, false))) => RefreshItem::Entry(json!({
                                "object": current,
                                "refreshed": false,
                                "reason": "refresh_superseded",
                            })),
                            Ok(Some((current, true))) => {
                                let (applied, reason) = match &outcome {
                                    ExternalRefreshOutcome::NoResolver => (false, "no_resolver"),
                                    ExternalRefreshOutcome::Resolved(_) => (true, "resolved"),
                                    ExternalRefreshOutcome::Failed { liveness, .. } => {
                                        (true, *liveness)
                                    }
                                };
                                RefreshItem::Entry(json!({
                                    "object": current,
                                    "refreshed": applied,
                                    "reason": reason,
                                }))
                            }
                        }
                    }
                }
            }
        });
        let outcomes: Vec<RefreshItem> = futures::stream::iter(futures).buffered(4).collect().await;
        for item in outcomes {
            match item {
                RefreshItem::Entry(entry) => refreshed.push(entry),
                RefreshItem::Skip => {}
                RefreshItem::AuthorityChanged => return Ok(checkout_conflict_response()),
                RefreshItem::Failed(err) => return Err(err),
            }
        }
    }
    let returned_ids: Vec<Value> = refreshed
        .iter()
        .filter_map(|entry| entry["object"]["id"].as_str().map(Value::from))
        .collect();
    let _ = state
        .store
        .log_activity(
            issue.company_id,
            log_actor_type,
            &log_actor_id,
            "external_object.refresh_requested",
            "issue",
            &issue.id.to_string(),
            log_agent_id,
            log_run_id,
            &json!({
                "issueId": issue.id.to_string(),
                "objectIds": returned_ids,
            }),
        )
        .await;
    Ok(Json(json!({"refreshed": refreshed})).into_response())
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

    const BASE: &str = "2026-01-01T00:00:00.000Z";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-external-objects-test-{}-{}",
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

    async fn sql_exec(state: &AppState, sql: &'static str, binds: Vec<Option<String>>) {
        let mut query = sqlx::query(sql);
        for bind in &binds {
            query = query.bind(bind);
        }
        query.execute(state.store.pool()).await.expect("sql exec");
    }

    async fn sql_scalar(state: &AppState, sql: &'static str) -> String {
        let value: Option<String> = sqlx::query_scalar(sql)
            .fetch_one(state.store.pool())
            .await
            .expect("sql scalar");
        value.unwrap_or_default()
    }

    async fn enable_flag(state: &AppState) {
        sql_exec(
            state,
            "UPDATE instance_settings \
             SET experimental_json = '{\"enableExternalObjects\":true}' \
             WHERE singleton_key = 'default'",
            vec![],
        )
        .await;
    }

    async fn seed_membership(state: &AppState, cid: Uuid, user_id: Uuid) {
        sql_exec(
            state,
            "INSERT INTO company_memberships \
                 (id, company_id, principal_type, principal_id, status, \
                  membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, 'active', 'member', ?, ?)",
            vec![
                Some(Uuid::new_v4().to_string()),
                Some(cid.to_string()),
                Some(user_id.to_string()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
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

    fn viewer_actor(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![cid],
            read_only: true,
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

    async fn seeded_board_actor(state: &AppState, cid: Uuid, label: &str) -> (Uuid, Actor) {
        let user = state
            .store
            .create_user(label, &format!("{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        seed_membership(state, cid, user.id).await;
        (user.id, board_actor(user.id, cid))
    }

    async fn seed_agent(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &serde_json::json!({}),
                None,
                false,
            )
            .await
            .expect("agent")
            .id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, title: &str, assignee: Option<Uuid>) -> Uuid {
        let issue = state
            .store
            .create_issue(
                cid,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: assignee,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        sql_exec(
            state,
            "UPDATE issues SET visibility = 'open', status = 'todo' WHERE id = ?",
            vec![Some(issue.id.to_string())],
        )
        .await;
        issue.id
    }

    struct SeededObject {
        provider: &'static str,
        object_type: &'static str,
        external_id: String,
        hash: String,
        category: &'static str,
        tone: &'static str,
        liveness: &'static str,
        terminal: bool,
        next_refresh: Option<&'static str>,
    }

    async fn insert_object(state: &AppState, cid: Uuid, seed: &SeededObject) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO external_objects \
                 (id, company_id, provider_key, object_type, external_id, \
                  canonical_identity_hash, status_category, status_tone, \
                  liveness, is_terminal, next_refresh_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                Some(id.to_string()),
                Some(cid.to_string()),
                Some(seed.provider.to_owned()),
                Some(seed.object_type.to_owned()),
                Some(seed.external_id.clone()),
                Some(seed.hash.clone()),
                Some(seed.category.to_owned()),
                Some(seed.tone.to_owned()),
                Some(seed.liveness.to_owned()),
                Some(if seed.terminal { "1" } else { "0" }.to_owned()),
                seed.next_refresh.map(str::to_owned),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        id
    }

    // One argument per inserted column. A seed struct would only rename the same list.
    #[allow(clippy::too_many_arguments)]
    async fn insert_mention(
        state: &AppState,
        cid: Uuid,
        issue: Uuid,
        kind: &str,
        record_id: Option<Uuid>,
        document_key: Option<&str>,
        object_id: Option<Uuid>,
        hash: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO external_object_mentions \
                 (id, company_id, source_issue_id, source_kind, \
                  source_record_id, document_key, canonical_identity_hash, \
                  object_id, confidence, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'exact', ?, ?)",
            vec![
                Some(id.to_string()),
                Some(cid.to_string()),
                Some(issue.to_string()),
                Some(kind.to_owned()),
                record_id.map(|value| value.to_string()),
                document_key.map(str::to_owned),
                Some(hash.to_owned()),
                object_id.map(|value| value.to_string()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        id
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

    async fn call_list(
        state: &AppState,
        actor: Actor,
        reference: &str,
    ) -> (StatusCode, Value, String) {
        decode(list_external_objects(State(state.clone()), actor, Path(reference.to_owned())).await)
            .await
    }

    async fn call_summary(
        state: &AppState,
        actor: Actor,
        reference: &str,
    ) -> (StatusCode, Value, String) {
        decode(
            get_external_object_summary(State(state.clone()), actor, Path(reference.to_owned()))
                .await,
        )
        .await
    }

    async fn call_batch(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        body: Result<Json<Value>, JsonRejection>,
    ) -> (StatusCode, Value, String) {
        decode(
            get_external_object_summaries(State(state.clone()), actor, Path(cid.to_string()), body)
                .await,
        )
        .await
    }

    use crate::services::external_object_refresh::{
        ExternalTransport, TransportBodyTooLarge, TransportFailure, TransportFuture,
        TransportResponse,
    };
    use std::collections::VecDeque;
    use std::sync::Mutex;

    type RecordedCall = (String, Vec<(String, String)>);

    struct FakeTransport {
        responses: Mutex<VecDeque<Result<TransportResponse, TransportFailure>>>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl FakeTransport {
        fn new(responses: Vec<Result<TransportResponse, TransportFailure>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().expect("calls").len()
        }

        fn sent_authorization(&self, needle: &str) -> bool {
            self.calls
                .lock()
                .expect("calls")
                .iter()
                .any(|(_, headers)| {
                    headers.iter().any(|(name, value)| {
                        name.eq_ignore_ascii_case("authorization") && value.contains(needle)
                    })
                })
        }

        fn sent_any_authorization(&self) -> bool {
            self.calls
                .lock()
                .expect("calls")
                .iter()
                .any(|(_, headers)| {
                    headers
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                })
        }
    }

    impl ExternalTransport for FakeTransport {
        fn get<'a>(
            &'a self,
            url: &'a reqwest::Url,
            headers: &'a [(String, String)],
            _timeout: std::time::Duration,
        ) -> TransportFuture<'a> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .expect("calls")
                    .push((url.to_string(), headers.to_vec()));
                self.responses
                    .lock()
                    .expect("responses")
                    .pop_front()
                    .unwrap_or(Err(TransportFailure::Failed))
            })
        }
    }

    fn scripted(
        status: u16,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<TransportResponse, TransportFailure> {
        Ok(TransportResponse {
            status,
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body: Ok(body.as_bytes().to_vec()),
        })
    }

    fn oversize_scripted(status: u16) -> Result<TransportResponse, TransportFailure> {
        Ok(TransportResponse {
            status,
            headers: Vec::new(),
            body: Err(TransportBodyTooLarge),
        })
    }

    fn pr_body(state: &str) -> String {
        json!({
            "state": state,
            "title": "The title",
            "updated_at": "2026-01-02T03:04:05Z",
            "user": {"login": "octo"},
        })
        .to_string()
    }

    fn fmt_rel(secs: i64) -> String {
        let moment = paperclip_domain::now() + time::Duration::seconds(secs);
        moment
            .format(&time::format_description::well_known::Rfc3339)
            .expect("rfc3339")
    }

    async fn seed_github_link(
        state: &AppState,
        cid: Uuid,
        issue: Uuid,
        external_id: &str,
        hash: &str,
        next_refresh: Option<String>,
    ) -> Uuid {
        let object_id = Uuid::new_v4();
        let object_type = if external_id.contains("#pull/") {
            "pull_request"
        } else {
            "issue"
        };
        sql_exec(
            state,
            "INSERT INTO external_objects \
                 (id, company_id, provider_key, object_type, external_id, \
                  canonical_identity_hash, status_category, status_tone, \
                  liveness, is_terminal, next_refresh_at, created_at, updated_at) \
             VALUES (?, ?, 'github', ?, ?, ?, 'unknown', 'neutral', \
                     'unknown', 0, ?, ?, ?)",
            vec![
                Some(object_id.to_string()),
                Some(cid.to_string()),
                Some(object_type.to_owned()),
                Some(external_id.to_owned()),
                Some(hash.to_owned()),
                next_refresh,
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        insert_mention(
            state,
            cid,
            issue,
            "title",
            None,
            None,
            Some(object_id),
            hash,
        )
        .await;
        object_id
    }

    async fn seed_run(
        state: &AppState,
        cid: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        status: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, scope_kind, issue_id, status, \
                  invocation_source, started_at, finished_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, ?, 'manual', ?, ?, ?, ?)",
            vec![
                Some(id.to_string()),
                Some(cid.to_string()),
                Some(agent_id.to_string()),
                issue_id.map(|value| value.to_string()),
                Some(status.to_owned()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        id
    }

    fn agent_actor_run(agent_id: Uuid, cid: Uuid, run_id: Option<Uuid>) -> Actor {
        Actor::Agent {
            agent_id,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id,
            relayed_human_user_id: None,
        }
    }

    async fn call_refresh(
        state: &AppState,
        actor: Actor,
        reference: &str,
        body: Result<Json<Value>, JsonRejection>,
        transport: &FakeTransport,
    ) -> (StatusCode, Value, String) {
        decode(
            refresh_with_transport(state, actor, reference.to_owned(), body, Some(transport)).await,
        )
        .await
    }

    async fn activity_count(state: &AppState, action: &str) -> String {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM activity_log WHERE action = ?")
            .bind(action.to_owned())
            .fetch_one(state.store.pool())
            .await
            .expect("activity count");
        count.to_string()
    }

    async fn current_object(state: &AppState, actor: Actor, issue: &str) -> (StatusCode, Value) {
        let (status, groups, _text) = call_list(state, actor, issue).await;
        let object = groups[0]["object"].clone();
        (status, object)
    }

    async fn http(
        app: &axum::Router,
        method: Method,
        uri: &str,
        raw_body: Option<&str>,
    ) -> (StatusCode, Value, String) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost");
        if raw_body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let mut req = builder
            .body(match raw_body {
                Some(text) => Body::from(text.to_owned()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(7)));
        let response = app.clone().oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, value, text)
    }

    #[tokio::test]
    async fn external_groups_track_real_sources() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, actor) = seeded_board_actor(&state, cid, "Owner").await;
        enable_flag(&state).await;
        let app = crate::app(state.clone());

        let (status, created, text) = http(
            &app,
            Method::POST,
            &format!("/api/companies/{cid}/issues"),
            Some(
                &json!({
                    "title": "Fix https://github.com/Owner/Repo/pull/7 thing",
                    "description": "See https://github.com/Owner/Repo/pull/7 and https://example.com/a/b?token=secret#frag",
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let issue_id = created["id"].as_str().expect("issue id").to_owned();
        let issue_uuid = Uuid::parse_str(&issue_id).expect("issue uuid");

        let (status, comment, text) = http(
            &app,
            Method::POST,
            &format!("/api/issues/{issue_id}/comments"),
            Some(&json!({"body": "mirror https://github.com/Owner/Repo/pull/7"}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let comment_id = comment["id"].as_str().expect("comment id").to_owned();

        let (status, _doc, text) = http(
            &app,
            Method::PUT,
            &format!("/api/issues/{issue_id}/documents/plan"),
            Some(
                &json!({"format": "markdown", "body": "docs https://example.com/a/b"}).to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{text}");

        let (status, groups, text) = call_list(&state, actor.clone(), &issue_id).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let groups = groups.as_array().expect("groups array");
        assert_eq!(groups.len(), 2, "{groups:?}");
        let github = &groups[0];
        assert_eq!(github["object"]["providerKey"], "github");
        assert_eq!(github["object"]["externalId"], "owner/repo#pull/7");
        assert_eq!(github["object"]["displayTitle"], "owner/repo#7");
        assert_eq!(github["object"]["displayKey"], "GitHub Pull Request");
        assert_eq!(github["object"]["iconKey"], "github");
        assert_eq!(github["object"]["liveness"], "unknown");
        assert_eq!(github["object"]["isTerminal"], false);
        assert_eq!(github["mentionCount"], 3);
        assert_eq!(
            github["sourceLabels"],
            json!(["Comment", "Description", "Title"])
        );
        assert_eq!(
            github["mentions"][0]["canonicalIdentity"],
            json!({"host": "github.com", "path": "/owner/repo/pull/7", "scheme": "https"})
        );
        let generic = &groups[1];
        assert_eq!(generic["object"]["providerKey"], "url");
        assert_eq!(generic["object"]["objectType"], "link");
        assert_eq!(generic["mentionCount"], 2);
        assert_eq!(
            generic["sourceLabels"],
            json!(["Description", "Document: plan"])
        );
        assert_eq!(
            generic["object"]["sanitizedCanonicalUrl"],
            "https://example.com/a/b"
        );

        let (status, _deleted, text) = http(
            &app,
            Method::DELETE,
            &format!("/api/issues/{issue_id}/comments/{comment_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
        let (status, groups, text) = call_list(&state, actor.clone(), &issue_id).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let groups = groups.as_array().expect("groups array");
        assert_eq!(groups[0]["mentionCount"], 2, "{groups:?}");
        assert_eq!(groups[0]["sourceLabels"], json!(["Description", "Title"]));

        let (status, _patched, text) = http(
            &app,
            Method::PATCH,
            &format!("/api/issues/{issue_id}"),
            Some(&json!({"description": "no links here"}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let (status, groups, text) = call_list(&state, actor, &issue_id).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let groups = groups.as_array().expect("groups array");
        assert_eq!(groups.len(), 2, "{groups:?}");
        let github = groups
            .iter()
            .find(|group| group["object"]["providerKey"] == "github")
            .expect("github group");
        assert_eq!(github["mentionCount"], 1);
        assert_eq!(github["sourceLabels"], json!(["Title"]));
        let generic = groups
            .iter()
            .find(|group| group["object"]["providerKey"] == "url")
            .expect("generic group");
        assert_eq!(generic["mentionCount"], 1);
        assert_eq!(generic["sourceLabels"], json!(["Document: plan"]));
        let mention_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM external_object_mentions WHERE source_issue_id = ?",
        )
        .bind(issue_uuid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("mention count");
        assert_eq!(mention_count, 2);
    }

    #[tokio::test]
    async fn external_sync_is_safe_and_repeatable() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, actor) = seeded_board_actor(&state, cid, "Owner").await;
        enable_flag(&state).await;
        let issue_id = seed_issue(&state, cid, "plain title", None).await;
        let app = crate::app(state.clone());

        let body = "secret https://user:hunter2@github.com/Owner/Repo/pull/9 \
                    noisy https://github.com/Owner/Repo/pull/9?tab=diff#discussion \
                    plain https://github.com/Owner/Repo/pull/9 again \
                    ```\nhttps://github.com/Owner/Repo/pull/10\n```";
        let (status, comment, text) = http(
            &app,
            Method::POST,
            &format!("/api/issues/{issue_id}/comments"),
            Some(&json!({"body": body}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let comment_uuid =
            Uuid::parse_str(comment["id"].as_str().expect("comment id")).expect("comment uuid");

        let (status, groups, text) = call_list(&state, actor.clone(), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let groups = groups.as_array().expect("groups array");
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0]["mentionCount"], 1);
        assert_eq!(groups[0]["object"]["externalId"], "owner/repo#pull/9");
        let first_mention_id = groups[0]["mentions"][0]["id"].clone();

        let cached = sql_scalar(
            &state,
            "SELECT COALESCE(group_concat(sanitized_canonical_url, ' '), '') \
             FROM external_objects",
        )
        .await;
        assert!(!cached.contains("hunter2"), "{cached}");
        assert!(!cached.contains("tab=diff"), "{cached}");
        assert!(!cached.contains("discussion"), "{cached}");
        assert!(!cached.contains("pull/10"), "{cached}");
        let redacted = sql_scalar(
            &state,
            "SELECT COALESCE(group_concat(matched_text_redacted, ' '), '') \
             FROM external_object_mentions",
        )
        .await;
        assert!(!redacted.contains("hunter2"), "{redacted}");

        // Repeating the identical source keeps one stable mention.
        sync_external_source_safely(&state, cid, issue_id, ExternalSource::Comment(comment_uuid))
            .await;
        let (status, groups, text) = call_list(&state, actor.clone(), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let groups = groups.as_array().expect("groups array");
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0]["mentions"][0]["id"], first_mention_id);

        // A quarantined comment never enters the shared cache.
        let quarantined_id = Uuid::new_v4();
        sql_exec(
            &state,
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, body, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                Some(quarantined_id.to_string()),
                Some(cid.to_string()),
                Some(issue_id.to_string()),
                Some("q https://github.com/Owner/Repo/pull/11".to_owned()),
                Some(
                    "{\"preset\":\"low_trust_review\",\"disposition\":\"quarantined\"}".to_owned(),
                ),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        sync_external_source_safely(
            &state,
            cid,
            issue_id,
            ExternalSource::Comment(quarantined_id),
        )
        .await;
        let (status, groups, text) = call_list(&state, actor, &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let groups = groups.as_array().expect("groups array");
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(
            sql_scalar(
                &state,
                "SELECT CAST(COUNT(*) AS TEXT) FROM external_objects \
                 WHERE external_id LIKE '%pull/11%'",
            )
            .await,
            "0"
        );
    }

    #[tokio::test]
    async fn external_summary_counts_unique_objects() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, actor) = seeded_board_actor(&state, cid, "Owner").await;
        enable_flag(&state).await;
        let issue_id = seed_issue(&state, cid, "summary issue", None).await;

        let stale_due = insert_object(
            &state,
            cid,
            &SeededObject {
                provider: "github",
                object_type: "pull_request",
                external_id: "owner/repo#pull/1".to_owned(),
                hash: "hash-a".to_owned(),
                category: "open",
                tone: "success",
                liveness: "fresh",
                terminal: false,
                next_refresh: Some("2020-01-01T00:00:00.000Z"),
            },
        )
        .await;
        let terminal = insert_object(
            &state,
            cid,
            &SeededObject {
                provider: "github",
                object_type: "issue",
                external_id: "owner/repo#issues/2".to_owned(),
                hash: "hash-b".to_owned(),
                category: "closed",
                tone: "muted",
                liveness: "fresh",
                terminal: true,
                next_refresh: Some("2020-01-01T00:00:00.000Z"),
            },
        )
        .await;
        let auth = insert_object(
            &state,
            cid,
            &SeededObject {
                provider: "url",
                object_type: "link",
                external_id: "hash-c".to_owned(),
                hash: "hash-c".to_owned(),
                category: "auth_required",
                tone: "neutral",
                liveness: "auth_required",
                terminal: false,
                next_refresh: None,
            },
        )
        .await;
        let rate = insert_object(
            &state,
            cid,
            &SeededObject {
                provider: "url",
                object_type: "link",
                external_id: "hash-d".to_owned(),
                hash: "hash-d".to_owned(),
                category: "unknown",
                tone: "info",
                liveness: "rate_limited",
                terminal: false,
                next_refresh: None,
            },
        )
        .await;
        let live_comment = Uuid::new_v4();
        sql_exec(
            &state,
            "INSERT INTO issue_comments                  (id, company_id, issue_id, body, created_at, updated_at)              VALUES (?, ?, ?, 'seed', ?, ?)",
            vec![
                Some(live_comment.to_string()),
                Some(cid.to_string()),
                Some(issue_id.to_string()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        let live_document = Uuid::new_v4();
        sql_exec(
            &state,
            "INSERT INTO documents                  (id, company_id, latest_body, created_at, updated_at)              VALUES (?, ?, 'seed', ?, ?)",
            vec![
                Some(live_document.to_string()),
                Some(cid.to_string()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        sql_exec(
            &state,
            "INSERT INTO issue_documents                  (id, company_id, issue_id, document_id, key, created_at, updated_at)              VALUES (?, ?, ?, ?, 'plan', ?, ?)",
            vec![
                Some(Uuid::new_v4().to_string()),
                Some(cid.to_string()),
                Some(issue_id.to_string()),
                Some(live_document.to_string()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        insert_mention(
            &state,
            cid,
            issue_id,
            "title",
            None,
            None,
            Some(stale_due),
            "hash-a",
        )
        .await;
        insert_mention(
            &state,
            cid,
            issue_id,
            "description",
            None,
            None,
            Some(stale_due),
            "hash-a",
        )
        .await;
        insert_mention(
            &state,
            cid,
            issue_id,
            "title",
            None,
            None,
            Some(terminal),
            "hash-b",
        )
        .await;
        insert_mention(
            &state,
            cid,
            issue_id,
            "comment",
            Some(live_comment),
            None,
            Some(auth),
            "hash-c",
        )
        .await;
        insert_mention(
            &state,
            cid,
            issue_id,
            "document",
            Some(live_document),
            Some("plan"),
            Some(rate),
            "hash-d",
        )
        .await;
        insert_mention(
            &state,
            cid,
            issue_id,
            "title",
            None,
            None,
            None,
            "hash-unresolved",
        )
        .await;

        let (status, summary, text) =
            call_summary(&state, actor.clone(), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(summary["total"], 4, "{summary}");
        assert_eq!(
            summary["byLiveness"],
            json!({"auth_required": 1, "fresh": 1, "rate_limited": 1, "stale": 1})
        );
        assert_eq!(
            summary["byStatusCategory"],
            json!({"auth_required": 1, "closed": 1, "open": 1, "unknown": 1})
        );
        assert_eq!(summary["staleCount"], 1);
        assert_eq!(summary["authRequiredCount"], 1);
        assert_eq!(summary["unreachableCount"], 0);
        assert_eq!(summary["highestSeverity"], "danger");
        let items = summary["objects"].as_array().expect("objects");
        assert_eq!(items.len(), 4);
        let by_id: HashMap<String, Value> = items
            .iter()
            .map(|item| (item["id"].as_str().expect("id").to_owned(), item.clone()))
            .collect();
        assert_eq!(by_id[&stale_due.to_string()]["liveness"], "stale");
        assert_eq!(by_id[&terminal.to_string()]["liveness"], "fresh");
        assert_eq!(by_id[&terminal.to_string()]["isTerminal"], true);
        assert!(by_id[&auth.to_string()]["displayKey"].is_null());

        let (status, groups, text) = call_list(&state, actor.clone(), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let groups = groups.as_array().expect("groups array");
        assert_eq!(groups.len(), 5, "{groups:?}");
        assert!(groups.iter().any(|group| group["object"].is_null()));

        let (status, batch, text) = call_batch(
            &state,
            actor,
            cid,
            Ok(Json(json!({"issueIds": [issue_id.to_string()]}))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(batch["summaries"][issue_id.to_string()]["total"], 4);
    }

    #[tokio::test]
    async fn external_permissions_hide_other_companies_and_people() {
        let state = memory_state().await;
        let cid_a = seed_company(&state, "AA").await;
        let cid_b = seed_company(&state, "BB").await;
        let (user_a, board_a) = seeded_board_actor(&state, cid_a, "OwnerA").await;
        let (_user_a2, board_a2) = seeded_board_actor(&state, cid_a, "OtherA").await;
        let agent_a = seed_agent(&state, cid_a, "agent-a").await;
        let agent_other = seed_agent(&state, cid_a, "agent-other").await;
        let agent_b = seed_agent(&state, cid_b, "agent-b").await;
        enable_flag(&state).await;

        let issue_id = seed_issue(&state, cid_a, "shared issue", Some(agent_a)).await;
        let object_id = insert_object(
            &state,
            cid_a,
            &SeededObject {
                provider: "github",
                object_type: "pull_request",
                external_id: "owner/repo#pull/3".to_owned(),
                hash: "hash-shared".to_owned(),
                category: "open",
                tone: "neutral",
                liveness: "unknown",
                terminal: false,
                next_refresh: None,
            },
        )
        .await;
        insert_mention(
            &state,
            cid_a,
            issue_id,
            "title",
            None,
            None,
            Some(object_id),
            "hash-shared",
        )
        .await;

        // Nobody signed in.
        let (status, body, _) = call_list(&state, Actor::None, &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "authentication required");
        let (status, body, _) = call_batch(
            &state,
            Actor::None,
            cid_a,
            Ok(Json(json!({"issueIds": [issue_id.to_string()]}))),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "authentication required");

        // Agent of another company.
        let (status, body, _) =
            call_list(&state, agent_actor(agent_b, cid_b), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Issue not found");
        let (status, body, _) = call_batch(
            &state,
            agent_actor(agent_b, cid_b),
            cid_a,
            Ok(Json(json!({"issueIds": [issue_id.to_string()]}))),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "resource not found");

        // Viewer and local board read fine.
        let (status, body, text) =
            call_list(&state, viewer_actor(user_a, cid_a), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body.as_array().expect("groups").len(), 1);
        let local_board = Actor::Board {
            user_id: Uuid::nil(),
            source: crate::auth::BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        let (status, body, text) = call_list(&state, local_board, &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body.as_array().expect("groups").len(), 1);

        // A personal conversation is invisible to a second board user.
        let conversation_issue = seed_issue(&state, cid_a, "chat issue", Some(agent_a)).await;
        sql_exec(
            &state,
            "UPDATE issues SET conversation_agent_id = ?, \
             conversation_user_id = ? WHERE id = ?",
            vec![
                Some(agent_a.to_string()),
                Some(user_a.to_string()),
                Some(conversation_issue.to_string()),
            ],
        )
        .await;
        insert_mention(
            &state,
            cid_a,
            conversation_issue,
            "title",
            None,
            None,
            Some(object_id),
            "hash-shared",
        )
        .await;
        let (status, body, _) =
            call_list(&state, board_a2.clone(), &conversation_issue.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Issue not found");
        let (status, body, text) = call_batch(
            &state,
            board_a2,
            cid_a,
            Ok(Json(json!({"issueIds": [conversation_issue.to_string()]}))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["summaries"], json!({}));
        let (status, _body, text) =
            call_list(&state, board_a.clone(), &conversation_issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");

        // A private issue hides from a non-assignee agent.
        let private_issue = seed_issue(&state, cid_a, "private issue", Some(agent_other)).await;
        sql_exec(
            &state,
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            vec![Some(private_issue.to_string())],
        )
        .await;
        insert_mention(
            &state,
            cid_a,
            private_issue,
            "title",
            None,
            None,
            Some(object_id),
            "hash-shared",
        )
        .await;
        let (status, body, _) = call_list(
            &state,
            agent_actor(agent_a, cid_a),
            &private_issue.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Issue not found");
        let (status, _body, text) = call_list(
            &state,
            agent_actor(agent_other, cid_a),
            &private_issue.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");

        // An issue in a private project hides from an outside agent.
        let project_id = Uuid::new_v4();
        sql_exec(
            &state,
            "INSERT INTO projects (id, company_id, name, visibility, created_at, updated_at) \
             VALUES (?, ?, 'secret', 'private', ?, ?)",
            vec![
                Some(project_id.to_string()),
                Some(cid_a.to_string()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        let project_issue = seed_issue(&state, cid_a, "project issue", Some(agent_a)).await;
        sql_exec(
            &state,
            "UPDATE issues SET project_id = ? WHERE id = ?",
            vec![
                Some(project_id.to_string()),
                Some(project_issue.to_string()),
            ],
        )
        .await;
        insert_mention(
            &state,
            cid_a,
            project_issue,
            "title",
            None,
            None,
            Some(object_id),
            "hash-shared",
        )
        .await;
        let (status, body, _) = call_list(
            &state,
            agent_actor(agent_a, cid_a),
            &project_issue.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");
        let (status, body, text) = call_batch(
            &state,
            board_a,
            cid_a,
            Ok(Json(json!({"issueIds": [
                issue_id.to_string(),
                conversation_issue.to_string(),
                private_issue.to_string(),
                project_issue.to_string(),
            ]}))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let summaries = body["summaries"].as_object().expect("summaries");
        assert!(summaries.contains_key(&issue_id.to_string()), "{body}");
        assert!(
            !summaries.contains_key(&project_issue.to_string()),
            "{body}"
        );
    }

    #[tokio::test]
    async fn external_batch_validates_before_querying_objects() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, actor) = seeded_board_actor(&state, cid, "Owner").await;
        enable_flag(&state).await;
        let issue_id = seed_issue(&state, cid, "batch issue", None).await;
        let object_id = insert_object(
            &state,
            cid,
            &SeededObject {
                provider: "url",
                object_type: "link",
                external_id: "hash-batch".to_owned(),
                hash: "hash-batch".to_owned(),
                category: "unknown",
                tone: "neutral",
                liveness: "unknown",
                terminal: false,
                next_refresh: None,
            },
        )
        .await;
        insert_mention(
            &state,
            cid,
            issue_id,
            "title",
            None,
            None,
            Some(object_id),
            "hash-batch",
        )
        .await;

        for bad in [
            json!({}),
            json!({"issueIds": [], "extra": 1}),
            json!({"issueIds": null}),
            json!({"issueIds": ["not-a-uuid"]}),
            json!({"issueIds": "nope"}),
        ] {
            let (status, body, text) =
                call_batch(&state, actor.clone(), cid, Ok(Json(bad.clone()))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {text}");
            assert_eq!(body["error"], "Validation error", "{bad}");
        }
        let too_many = json!({
            "issueIds": (0..1001).map(|_| Uuid::new_v4().to_string()).collect::<Vec<_>>()
        });
        let (status, body, text) = call_batch(&state, actor.clone(), cid, Ok(Json(too_many))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert_eq!(body["error"], "Validation error");

        let (status, body, text) = call_batch(
            &state,
            actor.clone(),
            cid,
            Ok(Json(json!({"issueIds": []}))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body, json!({"summaries": {}}));

        let (status, body, text) = call_batch(
            &state,
            actor.clone(),
            cid,
            Ok(Json(
                json!({"issueIds": [issue_id.to_string(), issue_id.to_string()]}),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["summaries"].as_object().expect("summaries").len(), 1);

        let (status, body, text) = call_batch(
            &state,
            actor.clone(),
            cid,
            Ok(Json(
                json!({"issueIds": [issue_id.to_string().to_uppercase()]}),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(body["summaries"][issue_id.to_string()]["total"] == 1);

        let app = crate::app(state.clone());
        let (status, body, text) = http(
            &app,
            Method::POST,
            &format!("/api/companies/{cid}/issues/external-object-summaries"),
            Some("{"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert_eq!(body["error"], "Invalid JSON body");
    }

    #[tokio::test]
    async fn external_flags_gate_all_reads() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, actor) = seeded_board_actor(&state, cid, "Owner").await;
        let issue_id = seed_issue(&state, cid, "flagged issue", None).await;
        let object_id = insert_object(
            &state,
            cid,
            &SeededObject {
                provider: "url",
                object_type: "link",
                external_id: "hash-flag".to_owned(),
                hash: "hash-flag".to_owned(),
                category: "unknown",
                tone: "neutral",
                liveness: "unknown",
                terminal: false,
                next_refresh: None,
            },
        )
        .await;
        insert_mention(
            &state,
            cid,
            issue_id,
            "title",
            None,
            None,
            Some(object_id),
            "hash-flag",
        )
        .await;

        let mention_stamp = sql_scalar(
            &state,
            "SELECT updated_at FROM external_object_mentions WHERE id IN \
             (SELECT id FROM external_object_mentions LIMIT 1)",
        )
        .await;

        let (status, body, text) = call_list(&state, actor.clone(), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body, json!([]));
        let (status, body, text) = call_summary(&state, actor.clone(), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            body,
            json!({
                "total": 0,
                "byStatusCategory": {},
                "byLiveness": {},
                "highestSeverity": "neutral",
                "staleCount": 0,
                "authRequiredCount": 0,
                "unreachableCount": 0,
                "objects": [],
            })
        );
        let (status, body, text) = call_batch(
            &state,
            actor.clone(),
            cid,
            Ok(Json(json!({"issueIds": [issue_id.to_string()]}))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body, json!({"summaries": {}}));

        // Reads wrote nothing.
        assert_eq!(
            sql_scalar(
                &state,
                "SELECT CAST(COUNT(*) AS TEXT) FROM external_objects"
            )
            .await,
            "1"
        );
        assert_eq!(
            sql_scalar(
                &state,
                "SELECT updated_at FROM external_object_mentions WHERE id IN \
                 (SELECT id FROM external_object_mentions LIMIT 1)",
            )
            .await,
            mention_stamp
        );

        let app = crate::app(state.clone());
        let (status, _body, text) = http(
            &app,
            Method::PATCH,
            "/api/instance/settings/experimental",
            Some(&json!({"enableExternalObjects": true}).to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let (status, body, text) = call_list(&state, actor, &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body.as_array().expect("groups").len(), 1);
    }

    #[tokio::test]
    async fn external_refresh_board_and_checked_out_agent() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, board) = seeded_board_actor(&state, cid, "Owner").await;
        let agent = seed_agent(&state, cid, "worker").await;
        enable_flag(&state).await;

        let issue_id = seed_issue(
            &state,
            cid,
            "Fix https://github.com/owner/repo/pull/21",
            Some(agent),
        )
        .await;
        let object_id = seed_github_link(
            &state,
            cid,
            issue_id,
            "owner/repo#pull/21",
            "hash-21",
            Some(fmt_rel(-3600)),
        )
        .await;
        let transport = FakeTransport::new(vec![scripted(
            200,
            &[("etag", "W/\"abc\"")],
            &pr_body("open"),
        )]);
        let (status, body, text) = call_refresh(
            &state,
            board.clone(),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let entries = body["refreshed"].as_array().expect("refreshed");
        assert_eq!(entries.len(), 1, "{body}");
        assert_eq!(entries[0]["refreshed"], true);
        assert_eq!(entries[0]["reason"], "resolved", "{entries:?}");
        assert_eq!(entries[0]["object"]["id"], object_id.to_string());
        assert_eq!(entries[0]["object"]["statusCategory"], "open");
        assert_eq!(entries[0]["object"]["liveness"], "fresh");
        assert_eq!(
            entries[0]["object"]["displayTitle"],
            "owner/repo#21: The title"
        );
        assert_eq!(
            activity_count(&state, "external_object.refresh_requested").await,
            "1"
        );
        assert_eq!(
            activity_count(&state, "external_object.status_changed").await,
            "1"
        );
        let details = sql_scalar(
            &state,
            "SELECT details FROM activity_log WHERE action = 'external_object.status_changed'",
        )
        .await;
        assert!(details.contains("github"), "{details}");
        assert!(details.contains("_previous"), "{details}");

        // The checked-out agent refreshes their own active issue.
        let issue2 = seed_issue(
            &state,
            cid,
            "See https://github.com/owner/repo/issues/22",
            Some(agent),
        )
        .await;
        seed_github_link(
            &state,
            cid,
            issue2,
            "owner/repo#issues/22",
            "hash-22",
            Some(fmt_rel(-3600)),
        )
        .await;
        let run_id = seed_run(&state, cid, agent, Some(issue2), "running").await;
        sql_exec(
            &state,
            "UPDATE issues SET status = 'in_progress', checkout_run_id = ?,              execution_run_id = ? WHERE id = ?",
            vec![
                Some(run_id.to_string()),
                Some(run_id.to_string()),
                Some(issue2.to_string()),
            ],
        )
        .await;
        let issue_body = json!({
            "state": "open",
            "title": "Issue title",
            "updated_at": "2026-01-02T03:04:05Z",
            "user": {"login": "octo"},
        })
        .to_string();
        let transport2 = FakeTransport::new(vec![scripted(200, &[], &issue_body)]);
        let (status, body, text) = call_refresh(
            &state,
            agent_actor_run(agent, cid, Some(run_id)),
            &issue2.to_string(),
            Ok(Json(json!({}))),
            &transport2,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let entries = body["refreshed"].as_array().expect("refreshed");
        assert_eq!(entries.len(), 1, "{body}");
        assert_eq!(entries[0]["reason"], "resolved");
        assert_eq!(
            activity_count(&state, "external_object.refresh_requested").await,
            "2"
        );
    }

    #[tokio::test]
    async fn external_refresh_scope_before_mutation() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let cid_b = seed_company(&state, "BB").await;
        let (user, _board) = seeded_board_actor(&state, cid, "Owner").await;
        let agent = seed_agent(&state, cid, "owner-agent").await;
        let other_agent = seed_agent(&state, cid, "other-agent").await;
        let foreign_agent = seed_agent(&state, cid_b, "foreign").await;
        let (foreign_user, foreign_board) = seeded_board_actor(&state, cid_b, "Foreign").await;
        enable_flag(&state).await;

        let issue_id = seed_issue(&state, cid, "locked issue", Some(agent)).await;
        seed_github_link(
            &state,
            cid,
            issue_id,
            "owner/repo#pull/31",
            "hash-31",
            Some(fmt_rel(-3600)),
        )
        .await;
        let run_id = seed_run(&state, cid, agent, Some(issue_id), "running").await;
        sql_exec(
            &state,
            "UPDATE issues SET status = 'in_progress', checkout_run_id = ?,              execution_run_id = ? WHERE id = ?",
            vec![
                Some(run_id.to_string()),
                Some(run_id.to_string()),
                Some(issue_id.to_string()),
            ],
        )
        .await;
        let transport = FakeTransport::new(vec![]);

        let (status, body, _) = call_refresh(
            &state,
            Actor::None,
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "authentication required");

        let (status, body, _) = call_refresh(
            &state,
            viewer_actor(user, cid),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "Viewer access is read-only");

        let (status, body, _) = call_refresh(
            &state,
            agent_actor_run(foreign_agent, cid_b, None),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Issue not found");

        let (status, body, _) = call_refresh(
            &state,
            foreign_board,
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Issue not found");
        let _ = foreign_user;

        let (status, body, _) = call_refresh(
            &state,
            agent_actor_run(other_agent, cid, None),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "Issue checkout conflict");
        assert_eq!(body["details"]["code"], "issue_write_assignee_run_lock");

        let wrong_run = seed_run(&state, cid, agent, None, "running").await;
        let (status, body, _) = call_refresh(
            &state,
            agent_actor_run(agent, cid, Some(wrong_run)),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["details"]["code"], "issue_write_assignee_run_lock");

        let (status, body, _) = call_refresh(
            &state,
            agent_actor_run(agent, cid, None),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "Agent run id required");

        assert_eq!(transport.call_count(), 0);
        assert_eq!(
            activity_count(&state, "external_object.refresh_requested").await,
            "0"
        );
    }

    #[tokio::test]
    async fn external_refresh_validation_and_subset() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, board) = seeded_board_actor(&state, cid, "Owner").await;
        enable_flag(&state).await;
        let issue_id = seed_issue(
            &state,
            cid,
            "Links https://github.com/owner/repo/pull/41 and https://github.com/owner/repo/pull/42",
            None,
        )
        .await;
        let valid_id = seed_github_link(
            &state,
            cid,
            issue_id,
            "owner/repo#pull/41",
            "hash-41",
            Some(fmt_rel(-3600)),
        )
        .await;
        let other_id = seed_github_link(
            &state,
            cid,
            issue_id,
            "owner/repo#pull/42",
            "hash-42",
            Some(fmt_rel(-3600)),
        )
        .await;
        let unlinked_id = insert_object(
            &state,
            cid,
            &SeededObject {
                provider: "github",
                object_type: "pull_request",
                external_id: "owner/repo#pull/43".to_owned(),
                hash: "hash-43".to_owned(),
                category: "unknown",
                tone: "neutral",
                liveness: "unknown",
                terminal: false,
                next_refresh: None,
            },
        )
        .await;
        let transport = FakeTransport::new(vec![scripted(200, &[], &pr_body("open"))]);

        for bad in [
            json!({"objectIds": null}),
            json!({"objectIds": ["nope"]}),
            json!({"objectIds": [], "extra": 1}),
            json!({"objectIds": (0..51).map(|_| Uuid::new_v4().to_string()).collect::<Vec<_>>()}),
        ] {
            let (status, body, text) = call_refresh(
                &state,
                board.clone(),
                &issue_id.to_string(),
                Ok(Json(bad.clone())),
                &transport,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {text}");
            assert_eq!(body["error"], "Validation error");
        }
        assert_eq!(transport.call_count(), 0);

        let foreign = Uuid::new_v4();
        let (status, body, text) = call_refresh(
            &state,
            board,
            &issue_id.to_string(),
            Ok(Json(json!({
                "objectIds": [
                    valid_id.to_string(),
                    valid_id.to_string(),
                    foreign.to_string(),
                    unlinked_id.to_string(),
                ],
            }))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let entries = body["refreshed"].as_array().expect("refreshed");
        assert_eq!(entries.len(), 1, "{body}");
        assert_eq!(entries[0]["object"]["id"], valid_id.to_string());
        assert_eq!(transport.call_count(), 1);
        let _ = other_id;
    }

    #[tokio::test]
    async fn external_refresh_repairs_prior_sources() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, board) = seeded_board_actor(&state, cid, "Owner").await;
        enable_flag(&state).await;
        // Store-created issue: the title link was never indexed.
        let issue_id = seed_issue(
            &state,
            cid,
            "See https://github.com/owner/repo/pull/51",
            None,
        )
        .await;
        let (status, groups, text) = call_list(&state, board.clone(), &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(groups, json!([]));

        let transport = FakeTransport::new(vec![scripted(200, &[], &pr_body("open"))]);
        let (status, body, text) = call_refresh(
            &state,
            board.clone(),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let entries = body["refreshed"].as_array().expect("refreshed");
        assert_eq!(entries.len(), 1, "{body}");
        assert_eq!(entries[0]["reason"], "resolved");

        let (status, groups, text) = call_list(&state, board, &issue_id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let groups = groups.as_array().expect("groups");
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0]["object"]["liveness"], "fresh");
        assert_eq!(groups[0]["object"]["statusCategory"], "open");
    }

    #[tokio::test]
    async fn external_refresh_repeated_and_concurrent() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, board) = seeded_board_actor(&state, cid, "Owner").await;
        enable_flag(&state).await;
        let issue_id = seed_issue(
            &state,
            cid,
            "See https://github.com/owner/repo/pull/61",
            None,
        )
        .await;
        let object_id = seed_github_link(
            &state,
            cid,
            issue_id,
            "owner/repo#pull/61",
            "hash-61",
            Some(fmt_rel(-3600)),
        )
        .await;
        let stale_token = Uuid::new_v4();
        sql_exec(
            &state,
            "UPDATE external_objects SET refresh_started_at = ?, refresh_token = ?              WHERE id = ?",
            vec![
                Some(fmt_rel(0)),
                Some(stale_token.to_string()),
                Some(object_id.to_string()),
            ],
        )
        .await;
        let transport = FakeTransport::new(vec![
            scripted(200, &[], &pr_body("open")),
            scripted(200, &[], &pr_body("closed")),
        ]);

        let (status, body, text) = call_refresh(
            &state,
            board.clone(),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let entries = body["refreshed"].as_array().expect("refreshed");
        assert_eq!(entries[0]["reason"], "refresh_in_progress", "{body}");
        assert_eq!(entries[0]["refreshed"], false);
        assert_eq!(transport.call_count(), 0);

        sql_exec(
            &state,
            "UPDATE external_objects SET refresh_started_at = NULL,              refresh_token = NULL WHERE id = ?",
            vec![Some(object_id.to_string())],
        )
        .await;
        let (status, body, text) = call_refresh(
            &state,
            board.clone(),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["refreshed"][0]["reason"], "resolved");
        assert_eq!(transport.call_count(), 1);

        let (status, body, text) = call_refresh(
            &state,
            board.clone(),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["refreshed"][0]["reason"], "backoff", "{body}");
        assert_eq!(transport.call_count(), 1);

        // An expired lease can be superseded; the old owner is fenced.
        let old_token = Uuid::new_v4();
        sql_exec(
            &state,
            "UPDATE external_objects SET next_refresh_at = ?,              refresh_started_at = ?, refresh_token = ? WHERE id = ?",
            vec![
                Some(fmt_rel(-60)),
                Some(fmt_rel(-301)),
                Some(old_token.to_string()),
                Some(object_id.to_string()),
            ],
        )
        .await;
        let (status, body, text) = call_refresh(
            &state,
            board.clone(),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["refreshed"][0]["reason"], "resolved");
        assert_eq!(body["refreshed"][0]["object"]["statusKey"], "closed");

        let snapshot = json!({
            "displayKey": "GitHub Pull Request",
            "iconKey": "github",
            "displayTitle": "owner/repo#61",
            "statusKey": "open",
            "statusLabel": "Open",
            "statusIconKey": "git-pull-request",
            "statusCategory": "open",
            "statusTone": "info",
            "isTerminal": false,
            "data": {"provider": "github"},
            "remoteVersion": null,
            "etag": null,
        });
        let actor = ExternalRefreshActor {
            actor_id: "user-x",
            agent_id: None,
            run_id: None,
            responsible_user_id: None,
        };
        let (current, applied) = state
            .store
            .complete_external_refresh(
                cid,
                issue_id,
                object_id,
                old_token,
                paperclip_domain::now(),
                &ExternalRefreshOutcome::Resolved(snapshot),
                &actor,
            )
            .await
            .expect("complete")
            .expect("still linked");
        assert!(!applied);
        assert_eq!(current["statusKey"], "closed");
        let (_status, object) = current_object(&state, board, &issue_id.to_string()).await;
        assert_eq!(object["statusKey"], "closed");
    }

    #[tokio::test]
    async fn external_refresh_provider_failures_are_sanitized() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, board) = seeded_board_actor(&state, cid, "Owner").await;
        enable_flag(&state).await;

        async fn run_case(
            state: &AppState,
            cid: Uuid,
            board: &Actor,
            number: u64,
            script: Vec<Result<TransportResponse, TransportFailure>>,
        ) -> (Value, Value) {
            let issue_id = seed_issue(
                state,
                cid,
                &format!("See https://github.com/owner/repo/pull/{number}"),
                None,
            )
            .await;
            seed_github_link(
                state,
                cid,
                issue_id,
                &format!("owner/repo#pull/{number}"),
                &format!("hash-fail-{number}"),
                Some(fmt_rel(-3600)),
            )
            .await;
            let transport = FakeTransport::new(script);
            let (status, body, text) = call_refresh(
                state,
                board.clone(),
                &issue_id.to_string(),
                Ok(Json(json!({}))),
                &transport,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let entry = body["refreshed"][0].clone();
            let (_status, object) =
                current_object(state, board.clone(), &issue_id.to_string()).await;
            (entry, object)
        }

        let (entry, object) =
            run_case(&state, cid, &board, 71, vec![scripted(401, &[], "{}")]).await;
        assert_eq!(entry["reason"], "auth_required");
        assert_eq!(entry["refreshed"], true);
        assert_eq!(object["liveness"], "auth_required");
        assert_eq!(object["lastErrorCode"], "github_auth_required");
        assert_eq!(
            object["lastErrorMessage"],
            "GitHub authentication is required to refresh this object."
        );

        let (entry, object) = run_case(
            &state,
            cid,
            &board,
            72,
            vec![scripted(429, &[("retry-after", "120")], "{}")],
        )
        .await;
        assert_eq!(entry["reason"], "rate_limited");
        assert_eq!(object["liveness"], "rate_limited");
        assert_eq!(object["lastErrorCode"], "github_rate_limited");

        let (entry, object) = run_case(
            &state,
            cid,
            &board,
            73,
            vec![scripted(403, &[("x-ratelimit-remaining", "0")], "{}")],
        )
        .await;
        assert_eq!(entry["reason"], "rate_limited");
        assert_eq!(object["lastErrorCode"], "github_rate_limited");

        let (entry, object) = run_case(
            &state,
            cid,
            &board,
            74,
            vec![scripted(403, &[("x-ratelimit-remaining", "5")], "{}")],
        )
        .await;
        assert_eq!(entry["reason"], "auth_required");
        assert_eq!(object["lastErrorCode"], "github_forbidden");

        let (entry, object) = run_case(
            &state,
            cid,
            &board,
            75,
            vec![scripted(302, &[("location", "https://evil.example/")], "")],
        )
        .await;
        assert_eq!(entry["reason"], "unreachable");
        assert_eq!(object["lastErrorCode"], "github_unexpected_response");

        let (entry, object) =
            run_case(&state, cid, &board, 76, vec![Err(TransportFailure::Failed)]).await;
        assert_eq!(entry["reason"], "unreachable");
        assert_eq!(object["lastErrorCode"], "github_fetch_failed");

        let (entry, object) = run_case(&state, cid, &board, 77, vec![oversize_scripted(200)]).await;
        assert_eq!(entry["reason"], "unreachable");
        assert_eq!(object["lastErrorCode"], "github_invalid_response");

        let (entry, object) = run_case(
            &state,
            cid,
            &board,
            78,
            vec![scripted(200, &[], "not json")],
        )
        .await;
        assert_eq!(entry["reason"], "unreachable");
        assert_eq!(object["lastErrorCode"], "github_invalid_response");

        let (entry, object) = run_case(
            &state,
            cid,
            &board,
            79,
            vec![scripted(404, &[], "{}"), scripted(404, &[], "{}")],
        )
        .await;
        assert_eq!(entry["reason"], "auth_required");
        assert_eq!(object["lastErrorCode"], "github_repo_not_accessible");

        let (entry, object) = run_case(
            &state,
            cid,
            &board,
            80,
            vec![scripted(404, &[], "{}"), scripted(500, &[], "{}")],
        )
        .await;
        assert_eq!(entry["reason"], "unreachable");
        assert_eq!(object["lastErrorCode"], "github_repo_probe_failed");

        let (entry, object) = run_case(
            &state,
            cid,
            &board,
            81,
            vec![
                scripted(404, &[], "{}"),
                scripted(200, &[], "{\"private\":false}"),
            ],
        )
        .await;
        assert_eq!(entry["reason"], "resolved");
        assert_eq!(object["statusKey"], "not_found");
        assert_eq!(object["statusLabel"], "Not found");
        assert_eq!(object["statusIconKey"], "archive");
        assert_eq!(object["statusTone"], "muted");
        assert_eq!(object["isTerminal"], true);
        assert_eq!(object["data"]["notFound"], true);
        assert_eq!(object["data"]["probeVerified"], true);

        let (entry, object) =
            run_case(&state, cid, &board, 82, vec![scripted(503, &[], "{}")]).await;
        assert_eq!(entry["reason"], "unreachable");
        assert_eq!(object["lastErrorCode"], "github_unreachable");
    }

    #[tokio::test]
    async fn external_refresh_never_uses_another_company_credential() {
        let state = memory_state().await;
        let cid_a = seed_company(&state, "AA").await;
        let cid_b = seed_company(&state, "BB").await;
        let (_user_a, board_a) = seeded_board_actor(&state, cid_a, "OwnerA").await;
        let (_user_b, board_b) = seeded_board_actor(&state, cid_b, "OwnerB").await;
        enable_flag(&state).await;

        let provider =
            crate::services::secrets::global_provider(&state.config).expect("secret provider");
        let ciphertext = provider
            .encrypt(&cid_a.to_string(), "company-a-token")
            .expect("encrypt");
        state
            .store
            .create_secret(cid_a, "GITHUB_TOKEN", "company", &ciphertext, None)
            .await
            .expect("secret row");

        let issue_a = seed_issue(
            &state,
            cid_a,
            "See https://github.com/owner/repo/pull/91",
            None,
        )
        .await;
        seed_github_link(
            &state,
            cid_a,
            issue_a,
            "owner/repo#pull/91",
            "hash-91",
            Some(fmt_rel(-3600)),
        )
        .await;
        let transport_a = FakeTransport::new(vec![scripted(200, &[], &pr_body("open"))]);
        let (status, _body, text) = call_refresh(
            &state,
            board_a,
            &issue_a.to_string(),
            Ok(Json(json!({}))),
            &transport_a,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(transport_a.sent_authorization("company-a-token"));

        let issue_b = seed_issue(
            &state,
            cid_b,
            "See https://github.com/owner/repo/pull/91",
            None,
        )
        .await;
        seed_github_link(
            &state,
            cid_b,
            issue_b,
            "owner/repo#pull/91",
            "hash-91",
            Some(fmt_rel(-3600)),
        )
        .await;
        let transport_b = FakeTransport::new(vec![scripted(200, &[], &pr_body("open"))]);
        let (status, _body, text) = call_refresh(
            &state,
            board_b,
            &issue_b.to_string(),
            Ok(Json(json!({}))),
            &transport_b,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!transport_b.sent_any_authorization());
    }

    #[tokio::test]
    async fn external_refresh_disabled_and_unresolved() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (_user, board) = seeded_board_actor(&state, cid, "Owner").await;
        let issue_id = seed_issue(
            &state,
            cid,
            "See https://github.com/owner/repo/pull/95",
            None,
        )
        .await;
        let object_id = seed_github_link(
            &state,
            cid,
            issue_id,
            "owner/repo#pull/95",
            "hash-95",
            Some(fmt_rel(-3600)),
        )
        .await;
        let transport = FakeTransport::new(vec![]);
        let (status, body, text) = call_refresh(
            &state,
            board.clone(),
            &issue_id.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body, json!({"refreshed": []}));
        assert_eq!(transport.call_count(), 0);
        assert_eq!(
            activity_count(&state, "external_object.refresh_requested").await,
            "1"
        );

        enable_flag(&state).await;
        let generic_issue = seed_issue(&state, cid, "generic links", None).await;
        sql_exec(
            &state,
            "UPDATE issues SET description = 'see https://example.com/x' WHERE id = ?",
            vec![Some(generic_issue.to_string())],
        )
        .await;
        let generic_id = insert_object(
            &state,
            cid,
            &SeededObject {
                provider: "url",
                object_type: "link",
                external_id: "hash-generic".to_owned(),
                hash: "hash-generic".to_owned(),
                category: "unknown",
                tone: "neutral",
                liveness: "unknown",
                terminal: false,
                next_refresh: Some("2020-01-01T00:00:00.000Z"),
            },
        )
        .await;
        insert_mention(
            &state,
            cid,
            generic_issue,
            "description",
            None,
            None,
            Some(generic_id),
            "hash-generic",
        )
        .await;
        let (status, body, text) = call_refresh(
            &state,
            board,
            &generic_issue.to_string(),
            Ok(Json(json!({}))),
            &transport,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let entries = body["refreshed"].as_array().expect("refreshed");
        assert_eq!(entries.len(), 1, "{body}");
        assert_eq!(entries[0]["reason"], "no_resolver");
        assert_eq!(entries[0]["refreshed"], false);
        assert_eq!(transport.call_count(), 0);
        let _ = object_id;
        let stored = sqlx::query_scalar::<_, Option<String>>(
            "SELECT next_refresh_at FROM external_objects \
             WHERE provider_key = 'url' AND external_id <> 'hash-generic' \
             ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("next refresh")
        .expect("next refresh present");
        assert!(stored.len() == 24 && stored.ends_with('Z'), "{stored}");
        assert!(stored.as_str() > "2026-01-01T00:00:00.000Z", "{stored}");
    }
}
