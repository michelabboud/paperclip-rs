//! Company artifacts and feedback traces (P26, migration
//! 0066): filtered, cursor-paged artifact listing (documents,
//! attachment-backed work products, direct agent attachments)
//! with task grouping, and feedback trace listing. Nobody
//! sees records from unreadable tasks or other companies.
//!
//! Gate pins: artifacts resolves None->401, bad/unreachable
//! company->404 (visibility gate, so viewers read; the
//! `require_company` viewer 403 would break the rights
//! table). Feedback traces runs `require_board` first
//! (agents 403 before any company check), then the same
//! company resolution. Rights are checked before query
//! validation on both routes.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paperclip_db::{
    ArtifactAttachmentRow, ArtifactDocumentRow, ArtifactIssueNode, ArtifactWorkProductRow,
    FeedbackTraceRow,
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::services::authorization::{names_readable_project, read_scope, readable_projects};
use crate::services::skill_scan::encode_uri_component;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/artifacts",
            get(list_company_artifacts),
        )
        .route(
            "/api/companies/{cid}/feedback-traces",
            get(list_company_feedback_traces),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

fn fmt_time(value: OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn parse_ts(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn bad(message: &str) -> ApiError {
    ApiError::bad_request(message.to_owned())
}

/// The tasks whose artifacts and feedback this caller may see.
/// Nobody is exempt: an administrator does not read other
/// people's personal chats.
async fn allowed_issues(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<BTreeSet<Uuid>, ApiError> {
    let Some(scope) = read_scope(actor) else {
        return Ok(BTreeSet::new());
    };
    state
        .store
        .all_readable_issue_ids(company_id, &scope)
        .await
        .map_err(ApiError::from)
}

/// Media kind for a content type (upstream
/// `classifyMediaKind`): image/video/text families, else the
/// caller's fallback kind.
fn classify_media_kind(content_type: Option<&str>, fallback: &str) -> String {
    let normalized = content_type.unwrap_or_default().to_lowercase();
    if normalized.is_empty() {
        return fallback.to_owned();
    }
    if normalized.starts_with("image/") {
        return "image".to_owned();
    }
    if normalized.starts_with("video/") {
        return "video".to_owned();
    }
    if normalized.starts_with("text/")
        || normalized == "application/json"
        || normalized.ends_with("+json")
        || normalized == "application/xml"
        || normalized.ends_with("+xml")
        || normalized == "application/markdown"
    {
        return "text".to_owned();
    }
    "file".to_owned()
}

/// Whether a content type passes the `kind` filter (upstream
/// `contentTypeKindCondition`; `document` never matches here
/// because document-kind listing handled by the caller).
fn kind_matches_content(kind: &str, content_type: &str) -> bool {
    let normalized = content_type.to_lowercase();
    let is_text = normalized.starts_with("text/")
        || normalized == "application/json"
        || normalized.ends_with("+json")
        || normalized == "application/xml"
        || normalized.ends_with("+xml")
        || normalized == "application/markdown";
    match kind {
        "all" => true,
        "image" => normalized.starts_with("image/"),
        "video" => normalized.starts_with("video/"),
        "text" => is_text,
        "file" => {
            !(normalized.starts_with("image/") || normalized.starts_with("video/") || is_text)
        }
        _ => false,
    }
}

/// Whether an artifact's media kind passes the `kind` filter:
/// exact match, plus `file` admits the `empty` kind of
/// non-attachment work products (their empty content type
/// passes the upstream file condition).
fn kind_matches_artifact(kind: &str, media_kind: &str) -> bool {
    kind == "all" || kind == media_kind || (kind == "file" && media_kind == "empty")
}

/// Preview text normalization (upstream
/// `normalizePreviewText`): drop fenced blocks, unwrap inline
/// code and links, drop images, blank markdown punctuation,
/// collapse whitespace, then truncate to 280 chars.
fn normalize_preview_text(input: &str) -> Option<String> {
    let mut without_fences = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("```") {
        without_fences.push_str(&rest[..start]);
        without_fences.push(' ');
        match rest[start + 3..].find("```") {
            Some(end) => rest = &rest[start + 3 + end + 3..],
            None => {
                rest = "";
                break;
            }
        }
    }
    without_fences.push_str(rest);

    let chars: Vec<char> = without_fences.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '`' => {
                if let Some(close) = (index + 1..chars.len()).find(|i| chars[*i] == '`') {
                    out.extend(&chars[index + 1..close]);
                    index = close + 1;
                } else {
                    out.push('`');
                    index += 1;
                }
            }
            '!' if index + 1 < chars.len() && chars[index + 1] == '[' => {
                match scan_link(&chars, index + 2) {
                    Some(end) => index = end,
                    None => {
                        out.push('!');
                        index += 1;
                    }
                }
            }
            '[' => match scan_link(&chars, index + 1) {
                Some(end) => {
                    let close = (index + 1..chars.len())
                        .find(|i| chars[*i] == ']')
                        .expect("link label close");
                    out.extend(&chars[index + 1..close]);
                    index = end;
                }
                None => {
                    out.push('[');
                    index += 1;
                }
            },
            '#' | '>' | '*' | '_' | '-' | '~' | '|' => {
                out.push(' ');
                index += 1;
            }
            ch => {
                out.push(ch);
                index += 1;
            }
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() > 280 {
        let truncated: String = collapsed.chars().take(277).collect();
        Some(format!("{}...", truncated.trim_end()))
    } else {
        Some(collapsed)
    }
}

/// Scan a markdown `](...)` tail starting after `[label` at
/// `from`; returns the index just past `)`.
fn scan_link(chars: &[char], from: usize) -> Option<usize> {
    let mut index = from;
    while index < chars.len() && chars[index] != ']' {
        index += 1;
    }
    if index + 1 >= chars.len() || chars[index + 1] != '(' {
        return None;
    }
    index += 2;
    while index < chars.len() && chars[index] != ')' {
        index += 1;
    }
    if index < chars.len() {
        Some(index + 1)
    } else {
        None
    }
}

fn escape_like_pattern(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('%');
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

type Cursor = (OffsetDateTime, String);

fn decode_cursor(raw: &str) -> Result<Cursor, ApiError> {
    let invalid = || ApiError::bad_request("Invalid artifacts cursor");
    if raw.is_empty() {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| invalid())?;
    let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let id = parsed
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let updated_text = parsed
        .get("updatedAt")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let updated_at = OffsetDateTime::parse(updated_text, &Rfc3339).map_err(|_| invalid())?;
    Ok((updated_at, id.to_owned()))
}

fn encode_cursor(cursor: &Cursor) -> String {
    let payload = json!({ "updatedAt": fmt_time(cursor.0), "id": cursor.1 });
    URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes())
}

/// Strictly-after-cursor test in DESC order: earlier date, or
/// equal date with a smaller id.
fn is_after_cursor(date: OffsetDateTime, id: &str, cursor: &Cursor) -> bool {
    date < cursor.0 || (date == cursor.0 && id < cursor.1.as_str())
}

/// Valid attachment-backed work-product metadata (upstream
/// `attachmentArtifactWorkProductMetadataSchema`): returns
/// `(attachment_id, content_type, content_path, open_path,
/// download_path)` when every refine passes.
fn attachment_metadata(metadata: &Value) -> Option<(String, String, String, String, String)> {
    let attachment_id = metadata.get("attachmentId")?.as_str()?;
    let attachment_uuid = Uuid::parse_str(attachment_id).ok()?;
    let content_type = metadata.get("contentType")?.as_str()?;
    if content_type.is_empty() {
        return None;
    }
    let byte_size = metadata.get("byteSize")?.as_i64()?;
    if byte_size < 0 || metadata.get("byteSize")?.as_u64().is_none() && byte_size < 0 {
        return None;
    }
    let content_path = format!("/api/attachments/{attachment_uuid}/content");
    if metadata.get("contentPath")?.as_str()? != content_path
        || metadata.get("openPath")?.as_str()? != content_path
        || metadata.get("downloadPath")?.as_str()? != format!("{content_path}?download=1")
    {
        return None;
    }
    Some((
        attachment_id.to_owned(),
        content_type.to_owned(),
        content_path.clone(),
        content_path.clone(),
        format!("{content_path}?download=1"),
    ))
}

struct ArtifactItem {
    value: Value,
    sort_date: OffsetDateTime,
    updated_at: OffsetDateTime,
}

fn issue_href(prefix: &str, identifier: &str, anchor: &str) -> String {
    format!(
        "/{}/issues/{}#{}",
        encode_uri_component(prefix),
        encode_uri_component(identifier),
        anchor
    )
}

fn project_json(
    row_project_id: &Option<String>,
    row_project_name: &Option<String>,
    readable: &BTreeSet<Uuid>,
) -> Value {
    if !names_readable_project(readable, row_project_id.as_deref()) {
        return Value::Null;
    }
    match (row_project_id, row_project_name) {
        (Some(id), Some(name)) => json!({ "id": id, "name": name }),
        _ => Value::Null,
    }
}

fn agent_json(agent_id: &Option<String>, agent_name: &Option<String>) -> Value {
    match (agent_id, agent_name) {
        (Some(id), Some(name)) => json!({ "id": id, "name": name }),
        _ => Value::Null,
    }
}

fn document_artifact(
    row: &ArtifactDocumentRow,
    prefix: &str,
    projects: &BTreeSet<Uuid>,
) -> ArtifactItem {
    let artifact_id = format!("document:{}", row.document_id);
    let identifier = row
        .issue_identifier
        .clone()
        .unwrap_or_else(|| row.issue_id.clone());
    let sort_text = row
        .starred_at
        .clone()
        .unwrap_or_else(|| row.updated_at.clone());
    ArtifactItem {
        value: json!({
            "id": artifact_id,
            "source": "document",
            "mediaKind": "document",
            "title": row.title.clone().unwrap_or_else(|| row.key.clone()),
            "previewText": normalize_preview_text(&row.latest_body),
            "contentType": "text/markdown",
            "contentPath": Value::Null,
            "openPath": Value::Null,
            "downloadPath": Value::Null,
            "issue": { "id": row.issue_id, "identifier": identifier, "title": row.issue_title },
            "project": project_json(&row.project_id, &row.project_name, projects),
            "createdByAgent": agent_json(&row.created_by_agent_id, &row.created_by_agent_name),
            "updatedAt": row.updated_at,
            "href": issue_href(prefix, &identifier, &format!("document-{}", row.key)),
        }),
        sort_date: parse_ts(&sort_text),
        updated_at: parse_ts(&row.updated_at),
    }
}

fn work_product_artifact(
    row: &ArtifactWorkProductRow,
    prefix: &str,
    metadata: &Value,
    projects: &BTreeSet<Uuid>,
) -> ArtifactItem {
    let artifact_id = format!("work_product:{}", row.work_product_id);
    let identifier = row
        .issue_identifier
        .clone()
        .unwrap_or_else(|| row.issue_id.clone());
    let valid = attachment_metadata(metadata);
    let (content_type, content_path, open_path, download_path) = match &valid {
        Some((_, ct, cp, op, dp)) => (
            Some(Value::String(ct.clone())),
            Some(Value::String(cp.clone())),
            Some(Value::String(op.clone())),
            Some(Value::String(dp.clone())),
        ),
        None => (
            None,
            None,
            metadata
                .get("openPath")
                .and_then(Value::as_str)
                .map(Value::from),
            None,
        ),
    };
    let content_type_text = valid.as_ref().map(|(_, ct, _, _, _)| ct.as_str());
    ArtifactItem {
        value: json!({
            "id": artifact_id,
            "source": "work_product",
            "mediaKind": classify_media_kind(content_type_text, if valid.is_some() { "file" } else { "empty" }),
            "title": row.title,
            "previewText": row.summary.as_deref().and_then(normalize_preview_text),
            "contentType": content_type.unwrap_or(Value::Null),
            "contentPath": content_path.unwrap_or(Value::Null),
            "openPath": open_path.unwrap_or(Value::Null),
            "downloadPath": download_path.unwrap_or(Value::Null),
            "issue": { "id": row.issue_id, "identifier": identifier, "title": row.issue_title },
            "project": project_json(&row.project_id, &row.project_name, projects),
            "createdByAgent": agent_json(&row.created_by_agent_id, &row.created_by_agent_name),
            "updatedAt": row.updated_at,
            "href": issue_href(prefix, &identifier, &format!("work-product-{}", row.work_product_id)),
        }),
        sort_date: parse_ts(&row.updated_at),
        updated_at: parse_ts(&row.updated_at),
    }
}

fn attachment_artifact(
    row: &ArtifactAttachmentRow,
    prefix: &str,
    projects: &BTreeSet<Uuid>,
) -> ArtifactItem {
    let artifact_id = format!("attachment:{}", row.attachment_id);
    let identifier = row
        .issue_identifier
        .clone()
        .unwrap_or_else(|| row.issue_id.clone());
    let content_path = format!("/api/attachments/{}/content", row.attachment_id);
    ArtifactItem {
        value: json!({
            "id": artifact_id,
            "source": "attachment",
            "mediaKind": classify_media_kind(Some(&row.content_type), "file"),
            "title": row.original_filename.clone().unwrap_or_else(|| "Attachment".to_owned()),
            "previewText": Value::Null,
            "contentType": row.content_type,
            "contentPath": content_path,
            "openPath": content_path,
            "downloadPath": format!("{content_path}?download=1"),
            "issue": { "id": row.issue_id, "identifier": identifier, "title": row.issue_title },
            "project": project_json(&row.project_id, &row.project_name, projects),
            "createdByAgent": agent_json(&row.created_by_agent_id, &row.created_by_agent_name),
            "updatedAt": row.updated_at,
            "href": issue_href(prefix, &identifier, &format!("attachment-{}", row.attachment_id)),
        }),
        sort_date: parse_ts(&row.updated_at),
        updated_at: parse_ts(&row.updated_at),
    }
}

struct ArtifactsQuery {
    kind: String,
    project_id: Option<Uuid>,
    agent_id: Option<Uuid>,
    group_issue_id: Option<Uuid>,
    q_like: Option<String>,
    q_text: Option<String>,
    group_by: String,
    starred: bool,
    limit: usize,
    cursor: Option<Cursor>,
}

fn opt_uuid_query(
    query: &HashMap<String, String>,
    key: &str,
    message: &str,
) -> Result<Option<Uuid>, ApiError> {
    match query.get(key) {
        None => Ok(None),
        Some(raw) => Uuid::parse_str(raw.trim())
            .map(Some)
            .map_err(|_| ApiError::bad_request(message.to_owned())),
    }
}

fn parse_artifacts_query(query: &HashMap<String, String>) -> Result<ArtifactsQuery, ApiError> {
    let kind = query.get("kind").map_or("all", String::as_str);
    if !matches!(
        kind,
        "image" | "video" | "text" | "document" | "file" | "all"
    ) {
        return Err(bad(
            "kind must be image, video, text, document, file, or all",
        ));
    }
    let project_id = opt_uuid_query(query, "projectId", "projectId must be a UUID")?;
    let agent_id = opt_uuid_query(query, "agentId", "agentId must be a UUID")?;
    let group_issue_id = opt_uuid_query(query, "groupIssueId", "groupIssueId must be a UUID")?;
    let q_text = query
        .get("q")
        .map(|q| q.trim().to_owned())
        .filter(|q| !q.is_empty());
    if q_text.as_deref().is_some_and(|q| q.chars().count() > 160) {
        return Err(bad("q must be at most 160 characters"));
    }
    let group_by = query.get("groupBy").map_or("none", String::as_str);
    if !matches!(group_by, "none" | "task" | "parent_task") {
        return Err(bad("groupBy must be none, task, or parent_task"));
    }
    let starred = match query.get("starred").map(String::as_str) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(bad("starred must be a boolean")),
    };
    let limit = match query.get("limit") {
        None => 30,
        Some(raw) => {
            let parsed: i64 = raw
                .trim()
                .parse()
                .map_err(|_| bad("limit must be an integer between 1 and 100"))?;
            if !(1..=100).contains(&parsed) {
                return Err(bad("limit must be an integer between 1 and 100"));
            }
            parsed as usize
        }
    };
    let cursor = match query.get("cursor") {
        None => None,
        Some(raw) => Some(decode_cursor(raw)?),
    };
    Ok(ArtifactsQuery {
        kind: kind.to_owned(),
        project_id,
        agent_id,
        group_issue_id,
        q_like: q_text.as_deref().map(escape_like_pattern),
        q_text,
        group_by: group_by.to_owned(),
        starred,
        limit,
        cursor,
    })
}

fn resolve_root_issue_id(issue_id: Uuid, nodes: &BTreeMap<Uuid, ArtifactIssueNode>) -> Uuid {
    let Some(mut current) = nodes.get(&issue_id) else {
        return issue_id;
    };
    let mut seen: BTreeSet<Uuid> = BTreeSet::new();
    while let Some(parent_id) = current.parent_id {
        if !seen.insert(current.id) {
            break;
        }
        match nodes.get(&parent_id) {
            Some(parent) => current = parent,
            None => break,
        }
    }
    current.id
}

fn resolve_group_issue_id(
    group_by: &str,
    issue_id: Uuid,
    nodes: &BTreeMap<Uuid, ArtifactIssueNode>,
) -> Uuid {
    if group_by == "task" {
        issue_id
    } else {
        resolve_root_issue_id(issue_id, nodes)
    }
}

#[derive(Clone)]
struct GroupAcc {
    id: String,
    group_by: String,
    issue_id: Uuid,
    identifier: String,
    title: String,
    count: usize,
    media_kinds: Vec<String>,
    preview_artifacts: Vec<Value>,
    updated_at: OffsetDateTime,
    href: String,
}

impl GroupAcc {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "groupBy": self.group_by,
            "issue": { "id": self.issue_id.to_string(), "identifier": self.identifier, "title": self.title },
            "title": self.title,
            "count": self.count,
            "mediaKinds": self.media_kinds,
            "previewArtifacts": self.preview_artifacts,
            "updatedAt": fmt_time(self.updated_at),
            "href": self.href,
        })
    }
}

fn group_href(
    prefix: &str,
    query: &ArtifactsQuery,
    group_by: &str,
    group_issue_id: Uuid,
) -> String {
    let mut params = vec![
        format!(
            "{}={}",
            encode_uri_component("groupBy"),
            encode_uri_component(group_by)
        ),
        format!(
            "{}={}",
            encode_uri_component("groupIssueId"),
            encode_uri_component(&group_issue_id.to_string())
        ),
    ];
    if query.kind != "all" {
        params.push(format!(
            "{}={}",
            encode_uri_component("kind"),
            encode_uri_component(&query.kind)
        ));
    }
    if let Some(project_id) = query.project_id {
        params.push(format!(
            "{}={}",
            encode_uri_component("projectId"),
            encode_uri_component(&project_id.to_string())
        ));
    }
    if let Some(agent_id) = query.agent_id {
        params.push(format!(
            "{}={}",
            encode_uri_component("agentId"),
            encode_uri_component(&agent_id.to_string())
        ));
    }
    if let Some(q) = &query.q_text {
        params.push(format!(
            "{}={}",
            encode_uri_component("q"),
            encode_uri_component(q)
        ));
    }
    format!(
        "/{}/artifacts?{}",
        encode_uri_component(prefix),
        params.join("&")
    )
}

fn empty_group(
    prefix: &str,
    query: &ArtifactsQuery,
    group_by: &str,
    node: &ArtifactIssueNode,
) -> GroupAcc {
    GroupAcc {
        id: format!("{group_by}:{}", node.id),
        group_by: group_by.to_owned(),
        issue_id: node.id,
        identifier: node
            .identifier
            .clone()
            .unwrap_or_else(|| node.id.to_string()),
        title: node.title.clone(),
        count: 0,
        media_kinds: Vec::new(),
        preview_artifacts: Vec::new(),
        updated_at: parse_ts(&node.updated_at),
        href: group_href(prefix, query, group_by, node.id),
    }
}

async fn list_company_artifacts(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
    Query(query_map): Query<HashMap<String, String>>,
) -> HandlerResult {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company_id =
        Uuid::parse_str(&cid_raw).map_err(|_| ApiError::not_found("company not found"))?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::not_found("company not found"));
    }
    let company = state
        .store
        .get_company(company_id)
        .await
        .map_err(ApiError::from)?;
    let prefix = company.issue_prefix.clone();
    let query = parse_artifacts_query(&query_map)?;

    if query.starred && !matches!(actor, Actor::Board { .. }) {
        return json_response(
            StatusCode::OK,
            json!({ "artifacts": [], "nextCursor": Value::Null }),
        );
    }
    let allowed = allowed_issues(&state, &actor, company_id).await?;
    let projects = readable_projects(&state.store, &actor, company_id).await?;
    if query.project_id.is_some_and(|id| !projects.contains(&id)) {
        // As for a project that does not exist.
        return json_response(
            StatusCode::OK,
            json!({ "artifacts": [], "nextCursor": Value::Null }),
        );
    }
    let fetch_limit = if query.group_by == "none" {
        query.limit + 1
    } else {
        1000
    };
    let hide_marked = matches!(actor, Actor::Agent { .. });
    let mut items: Vec<ArtifactItem> = Vec::new();

    if query.kind == "all" || query.kind == "document" {
        let starred_user = if query.starred {
            Some(board_user_id(&actor))
        } else {
            None
        };
        let rows = state
            .store
            .list_artifact_documents(
                company_id,
                starred_user.as_deref(),
                query.project_id,
                query.agent_id,
                query.group_issue_id,
                query.q_like.as_deref(),
                &allowed,
                fetch_limit,
                hide_marked,
            )
            .await
            .map_err(ApiError::from)?;
        for row in &rows {
            items.push(document_artifact(row, &prefix, &projects));
        }
    }

    if !query.starred && query.kind != "document" {
        let wp_rows = state
            .store
            .list_artifact_work_products(
                company_id,
                query.project_id,
                query.group_issue_id,
                query.q_like.as_deref(),
                &allowed,
                hide_marked,
            )
            .await
            .map_err(ApiError::from)?;
        let mut dedupe: BTreeSet<String> = BTreeSet::new();
        for row in &wp_rows {
            if dedupe.len() >= fetch_limit {
                break;
            }
            let metadata = row.metadata.clone().unwrap_or(Value::Null);
            let content_type = metadata
                .get("contentType")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !kind_matches_content(&query.kind, content_type) {
                continue;
            }
            if let Some(attachment_id) = metadata.get("attachmentId").and_then(Value::as_str) {
                dedupe.insert(attachment_id.to_owned());
            }
        }
        let mut listed = 0usize;
        for row in &wp_rows {
            if listed >= fetch_limit {
                break;
            }
            if query.agent_id.is_some_and(|agent_id| {
                row.created_by_agent_id.as_deref() != Some(agent_id.to_string().as_str())
            }) {
                continue;
            }
            let metadata = row.metadata.clone().unwrap_or(Value::Null);
            if let Some((attachment_id, _, _, _, _)) = attachment_metadata(&metadata) {
                dedupe.insert(attachment_id);
            }
            let item = work_product_artifact(row, &prefix, &metadata, &projects);
            let media_kind = item.value["mediaKind"].as_str().unwrap_or_default();
            if !kind_matches_artifact(&query.kind, media_kind) {
                continue;
            }
            items.push(item);
            listed += 1;
        }

        let attachment_rows = state
            .store
            .list_artifact_attachments(
                company_id,
                query.project_id,
                query.agent_id,
                query.group_issue_id,
                query.q_like.as_deref(),
                &allowed,
                hide_marked,
            )
            .await
            .map_err(ApiError::from)?;
        for row in attachment_rows.iter().take(fetch_limit) {
            if dedupe.contains(&row.attachment_id) {
                continue;
            }
            let item = attachment_artifact(row, &prefix, &projects);
            let media_kind = item.value["mediaKind"].as_str().unwrap_or_default();
            if !kind_matches_artifact(&query.kind, media_kind) {
                continue;
            }
            items.push(item);
        }
    }

    items.sort_by(|left, right| {
        right.sort_date.cmp(&left.sort_date).then_with(|| {
            right.value["id"]
                .as_str()
                .unwrap_or_default()
                .cmp(left.value["id"].as_str().unwrap_or_default())
        })
    });

    if query.group_by == "none" {
        let filtered: Vec<&ArtifactItem> = items
            .iter()
            .filter(|item| {
                query.cursor.as_ref().is_none_or(|cursor| {
                    is_after_cursor(
                        item.sort_date,
                        item.value["id"].as_str().unwrap_or_default(),
                        cursor,
                    )
                })
            })
            .collect();
        let page: Vec<Value> = filtered
            .iter()
            .take(query.limit)
            .map(|item| item.value.clone())
            .collect();
        let next_cursor = if filtered.len() > query.limit {
            filtered.get(query.limit - 1).map(|item| {
                encode_cursor(&(
                    item.sort_date,
                    item.value["id"].as_str().unwrap_or_default().to_owned(),
                ))
            })
        } else {
            None
        };
        return json_response(
            StatusCode::OK,
            json!({ "artifacts": page, "nextCursor": next_cursor }),
        );
    }

    let group_by = query.group_by.clone();
    let mut seed_ids: BTreeSet<Uuid> = BTreeSet::new();
    for item in &items {
        if let Some(issue_id) = item.value["issue"]["id"]
            .as_str()
            .and_then(|text| Uuid::parse_str(text).ok())
        {
            seed_ids.insert(issue_id);
        }
    }
    if let Some(group_issue_id) = query.group_issue_id {
        seed_ids.insert(group_issue_id);
    }
    let nodes = state
        .store
        .load_artifact_issue_nodes(company_id, &seed_ids, &allowed)
        .await
        .map_err(ApiError::from)?;

    let mut groups: BTreeMap<String, GroupAcc> = BTreeMap::new();
    for item in &items {
        let issue_id = item.value["issue"]["id"]
            .as_str()
            .and_then(|text| Uuid::parse_str(text).ok())
            .expect("artifact issue id");
        let group_issue_id = resolve_group_issue_id(&group_by, issue_id, &nodes);
        let group_id = format!("{group_by}:{group_issue_id}");
        let group = groups.entry(group_id).or_insert_with(|| {
            let node = nodes
                .get(&group_issue_id)
                .cloned()
                .unwrap_or_else(|| ArtifactIssueNode {
                    id: group_issue_id,
                    parent_id: None,
                    identifier: item.value["issue"]["identifier"]
                        .as_str()
                        .map(str::to_owned),
                    title: item.value["issue"]["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    updated_at: item.value["updatedAt"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                });
            let mut acc = empty_group(&prefix, &query, &group_by, &node);
            acc.updated_at = item.updated_at;
            acc
        });
        group.count += 1;
        let media_kind = item.value["mediaKind"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if !group.media_kinds.contains(&media_kind) {
            group.media_kinds.push(media_kind);
        }
        if group.preview_artifacts.len() < 3 {
            group.preview_artifacts.push(item.value.clone());
        }
        if item.updated_at > group.updated_at {
            group.updated_at = item.updated_at;
        }
    }
    let mut group_list: Vec<GroupAcc> = groups.into_values().collect();
    group_list.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| right.id.cmp(&left.id))
    });

    if let Some(selected_id) = query.group_issue_id {
        let Some(selected_node) = nodes.get(&selected_id) else {
            return json_response(
                StatusCode::OK,
                json!({ "artifacts": [], "selectedGroup": null, "nextCursor": null }),
            );
        };
        let selected_group_issue_id = resolve_group_issue_id(&group_by, selected_node.id, &nodes);
        let selected_group = group_list
            .iter()
            .find(|group| group.issue_id == selected_group_issue_id)
            .cloned()
            .unwrap_or_else(|| {
                let node = nodes
                    .get(&selected_group_issue_id)
                    .unwrap_or(selected_node)
                    .clone();
                empty_group(&prefix, &query, &group_by, &node)
            });
        let selected: Vec<&ArtifactItem> = items
            .iter()
            .filter(|item| {
                item.value["issue"]["id"]
                    .as_str()
                    .and_then(|text| Uuid::parse_str(text).ok())
                    .is_some_and(|issue_id| {
                        resolve_group_issue_id(&group_by, issue_id, &nodes)
                            == selected_group_issue_id
                    })
            })
            .collect();
        let filtered: Vec<&&ArtifactItem> = selected
            .iter()
            .filter(|item| {
                query.cursor.as_ref().is_none_or(|cursor| {
                    is_after_cursor(
                        item.updated_at,
                        item.value["id"].as_str().unwrap_or_default(),
                        cursor,
                    )
                })
            })
            .collect();
        let page: Vec<Value> = filtered
            .iter()
            .take(query.limit)
            .map(|item| item.value.clone())
            .collect();
        let next_cursor = if filtered.len() > query.limit {
            filtered.get(query.limit - 1).map(|item| {
                encode_cursor(&(
                    item.updated_at,
                    item.value["id"].as_str().unwrap_or_default().to_owned(),
                ))
            })
        } else {
            None
        };
        return json_response(
            StatusCode::OK,
            json!({
                "artifacts": page,
                "selectedGroup": selected_group.to_json(),
                "nextCursor": next_cursor,
            }),
        );
    }

    let filtered: Vec<&GroupAcc> = group_list
        .iter()
        .filter(|group| {
            query
                .cursor
                .as_ref()
                .is_none_or(|cursor| is_after_cursor(group.updated_at, &group.id, cursor))
        })
        .collect();
    let page: Vec<Value> = filtered
        .iter()
        .take(query.limit)
        .map(|group| group.to_json())
        .collect();
    let next_cursor = if filtered.len() > query.limit {
        filtered
            .get(query.limit - 1)
            .map(|group| encode_cursor(&(group.updated_at, group.id.clone())))
    } else {
        None
    };
    json_response(
        StatusCode::OK,
        json!({ "artifacts": [], "groups": page, "nextCursor": next_cursor }),
    )
}

fn trimmed_param<'a>(query: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    query
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

fn trace_json(row: &FeedbackTraceRow, include_payload: bool) -> Value {
    let target_summary = if row.target_summary.is_object() {
        row.target_summary.clone()
    } else {
        json!({
            "label": row.target_type,
            "excerpt": Value::Null,
            "authorAgentId": Value::Null,
            "authorUserId": Value::Null,
            "createdAt": Value::Null,
            "documentKey": Value::Null,
            "documentTitle": Value::Null,
            "revisionNumber": Value::Null,
        })
    };
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "feedbackVoteId": row.feedback_vote_id,
        "issueId": row.issue_id,
        "projectId": row.project_id,
        "issueIdentifier": row.issue_identifier,
        "issueTitle": row.issue_title,
        "authorUserId": row.author_user_id,
        "targetType": row.target_type,
        "targetId": row.target_id,
        "vote": row.vote,
        "status": row.status,
        "destination": row.destination,
        "exportId": row.export_id,
        "consentVersion": row.consent_version,
        "schemaVersion": row.schema_version,
        "bundleVersion": row.bundle_version,
        "payloadVersion": row.payload_version,
        "payloadDigest": row.payload_digest,
        "payloadSnapshot": if include_payload {
            row.payload_snapshot.clone().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        "targetSummary": target_summary,
        "redactionSummary": row.redaction_summary.clone().unwrap_or(Value::Null),
        "attemptCount": row.attempt_count,
        "lastAttemptedAt": row.last_attempted_at,
        "exportedAt": row.exported_at,
        "failureReason": row.failure_reason,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

async fn list_company_feedback_traces(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
    Query(query_map): Query<HashMap<String, String>>,
) -> HandlerResult {
    actor.require_board()?;
    let company_id =
        Uuid::parse_str(&cid_raw).map_err(|_| ApiError::not_found("company not found"))?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::not_found("company not found"));
    }
    state
        .store
        .get_company(company_id)
        .await
        .map_err(ApiError::from)?;

    let target_type = trimmed_param(&query_map, "targetType");
    match target_type {
        None => {}
        Some("issue_comment" | "issue_document_revision") => {}
        Some(_) => {
            return Err(bad(
                "targetType must be issue_comment or issue_document_revision",
            ));
        }
    }
    let vote = trimmed_param(&query_map, "vote");
    match vote {
        None => {}
        Some("up" | "down") => {}
        Some(_) => return Err(bad("vote must be up or down")),
    }
    let status = trimmed_param(&query_map, "status");
    match status {
        None => {}
        Some("local_only" | "pending" | "sent" | "failed") => {}
        Some(_) => {
            return Err(bad("status must be local_only, pending, sent, or failed"));
        }
    }
    let from = match trimmed_param(&query_map, "from") {
        None => None,
        Some(raw) => Some(fmt_time(
            OffsetDateTime::parse(raw, &Rfc3339).map_err(|_| bad("Invalid from query value"))?,
        )),
    };
    let to = match trimmed_param(&query_map, "to") {
        None => None,
        Some(raw) => Some(fmt_time(
            OffsetDateTime::parse(raw, &Rfc3339).map_err(|_| bad("Invalid to query value"))?,
        )),
    };
    let shared_only = matches!(
        query_map.get("sharedOnly").map(String::as_str),
        Some("true" | "1")
    );
    let include_payload = matches!(
        query_map.get("includePayload").map(String::as_str),
        Some("true" | "1")
    );

    let allowed = allowed_issues(&state, &actor, company_id).await?;
    let rows = state
        .store
        .list_feedback_traces(
            company_id,
            trimmed_param(&query_map, "issueId"),
            trimmed_param(&query_map, "projectId"),
            target_type,
            vote,
            status,
            from.as_deref(),
            to.as_deref(),
            shared_only,
            &allowed,
        )
        .await
        .map_err(ApiError::from)?;
    let projects = readable_projects(&state.store, &actor, company_id).await?;
    let filtered = trimmed_param(&query_map, "projectId").is_some();
    let traces: Vec<Value> = rows
        .iter()
        .filter_map(|row| {
            let named = names_readable_project(&projects, row.project_id.as_deref());
            // Asking for a hidden project finds what a missing one does.
            if filtered && !named {
                return None;
            }
            let mut trace = trace_json(row, include_payload);
            if !named {
                trace["projectId"] = Value::Null;
            }
            Some(trace)
        })
        .collect();
    json_response(StatusCode::OK, Value::Array(traces))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use paperclip_db::{NewIssue, Store};
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority, new_id};
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    const T1: &str = "2026-01-01T00:00:00.000Z";
    const T2: &str = "2026-01-02T00:00:00.000Z";
    const T3: &str = "2026-01-03T00:00:00.000Z";
    const T4: &str = "2026-01-04T00:00:00.000Z";

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-artifacts-feedback-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn setup() -> (Router, AppState) {
        let store = Store::connect_memory().await.expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn finish(result: HandlerResult) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(IntoResponse::into_response);
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn local_board() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn session_user(user_id: Uuid, company_id: Uuid, read_only: bool) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: if read_only { vec![company_id] } else { vec![] },
            read_only: false,
            restricted_key: false,
        }
    }

    fn admin_user(user_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(agent_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn create_company(router: &Router, name: &str, prefix: &str) -> Uuid {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": name, "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    async fn artifacts_call(
        state: &AppState,
        actor: Actor,
        cid: &str,
        params: HashMap<String, String>,
    ) -> (StatusCode, Value) {
        finish(
            list_company_artifacts(
                State(state.clone()),
                actor,
                Path(cid.to_owned()),
                Query(params),
            )
            .await,
        )
        .await
    }

    async fn feedback_call(
        state: &AppState,
        actor: Actor,
        cid: &str,
        params: HashMap<String, String>,
    ) -> (StatusCode, Value) {
        finish(
            list_company_feedback_traces(
                State(state.clone()),
                actor,
                Path(cid.to_owned()),
                Query(params),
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
                Some("user-1"),
                false,
            )
            .await
            .expect("seed agent")
            .id
    }

    async fn seed_member(state: &AppState, cid: Uuid, email: &str, role: &str) -> Uuid {
        let user = state
            .store
            .create_user("Seed Person", email, None)
            .await
            .expect("seed user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("seed membership");
        user.id
    }

    async fn seed_project(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_project(cid, None, name, None)
            .await
            .expect("seed project")
            .id
    }

    struct IssueSeed {
        title: &'static str,
        project_id: Option<Uuid>,
        parent_id: Option<Uuid>,
        identifier: &'static str,
        visibility: &'static str,
        assignee_agent_id: Option<Uuid>,
        assignee_user_id: Option<String>,
        updated_at: &'static str,
    }

    async fn seed_issue(state: &AppState, cid: Uuid, seed: IssueSeed) -> Uuid {
        let issue = state
            .store
            .create_issue(
                cid,
                NewIssue {
                    project_id: seed.project_id,
                    goal_id: None,
                    parent_id: seed.parent_id,
                    title: seed.title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: seed.assignee_agent_id,
                    assignee_user_id: seed.assignee_user_id.clone(),
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("seed issue");
        sqlx::query(
            "UPDATE issues SET identifier = ?, visibility = ?, parent_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(seed.identifier)
        .bind(seed.visibility)
        .bind(seed.parent_id.map(|id| id.to_string()))
        .bind(seed.updated_at)
        .bind(issue.id.to_string())
        .execute(state.store.pool())
        .await
        .expect("seed issue fields");
        issue.id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_document(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        key: &str,
        title: Option<&str>,
        body: &str,
        created_by_agent: Option<Uuid>,
        updated_by_agent: Option<Uuid>,
        updated_at: &str,
    ) -> Uuid {
        let document_id = new_id();
        sqlx::query(
            "INSERT INTO documents \
                 (id, company_id, title, latest_body, created_by_agent_id, updated_by_agent_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(document_id.to_string())
        .bind(cid.to_string())
        .bind(title)
        .bind(body)
        .bind(created_by_agent.map(|id| id.to_string()))
        .bind(updated_by_agent.map(|id| id.to_string()))
        .bind(T1)
        .bind(updated_at)
        .execute(state.store.pool())
        .await
        .expect("seed document");
        sqlx::query(
            "INSERT INTO issue_documents \
                 (id, company_id, issue_id, document_id, key, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(cid.to_string())
        .bind(issue_id.to_string())
        .bind(document_id.to_string())
        .bind(key)
        .bind(T1)
        .bind(updated_at)
        .execute(state.store.pool())
        .await
        .expect("seed issue document");
        document_id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_attachment(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        content_type: &str,
        filename: Option<&str>,
        created_by_agent: Option<Uuid>,
        on_comment: bool,
        updated_at: &str,
    ) -> Uuid {
        let asset_id = new_id();
        sqlx::query(
            "INSERT INTO assets \
                 (id, company_id, provider, object_key, content_type, byte_size, sha256, original_filename, created_by_agent_id, created_at, updated_at) \
             VALUES (?, ?, 'local', ?, ?, 10, 'abc', ?, ?, ?, ?)",
        )
        .bind(asset_id.to_string())
        .bind(cid.to_string())
        .bind(format!("key-{asset_id}"))
        .bind(content_type)
        .bind(filename)
        .bind(created_by_agent.map(|id| id.to_string()))
        .bind(updated_at)
        .bind(updated_at)
        .execute(state.store.pool())
        .await
        .expect("seed asset");
        let attachment_id = new_id();
        let comment_id = if on_comment { Some(new_id()) } else { None };
        if on_comment {
            sqlx::query(
                "INSERT INTO issue_comments (id, company_id, issue_id, body, author_type, author_user_id, created_at, updated_at) \
                 VALUES (?, ?, ?, 'hi', 'user', 'user-1', ?, ?)",
            )
            .bind(comment_id.unwrap().to_string())
            .bind(cid.to_string())
            .bind(issue_id.to_string())
            .bind(T1)
            .bind(T1)
            .execute(state.store.pool())
            .await
            .expect("seed comment");
        }
        sqlx::query(
            "INSERT INTO issue_attachments \
                 (id, company_id, issue_id, asset_id, issue_comment_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(attachment_id.to_string())
        .bind(cid.to_string())
        .bind(issue_id.to_string())
        .bind(asset_id.to_string())
        .bind(comment_id.map(|id| id.to_string()))
        .bind(updated_at)
        .bind(updated_at)
        .execute(state.store.pool())
        .await
        .expect("seed attachment");
        attachment_id
    }

    async fn seed_run(state: &AppState, cid: Uuid, agent_id: Uuid) -> Uuid {
        let run_id = new_id();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(T1)
        .bind(T1)
        .execute(state.store.pool())
        .await
        .expect("seed run");
        run_id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_work_product(
        state: &AppState,
        cid: Uuid,
        project_id: Option<Uuid>,
        issue_id: Uuid,
        title: &str,
        run_id: Option<Uuid>,
        metadata: Option<&Value>,
        updated_at: &str,
    ) -> Uuid {
        let id = new_id();
        sqlx::query(
            "INSERT INTO issue_work_products \
                 (id, company_id, project_id, issue_id, type, provider, title, status, metadata, created_by_run_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'artifact', 'paperclip', ?, 'completed', ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(project_id.map(|p| p.to_string()))
        .bind(issue_id.to_string())
        .bind(title)
        .bind(metadata.map(|m| m.to_string()))
        .bind(run_id.map(|r| r.to_string()))
        .bind(T1)
        .bind(updated_at)
        .execute(state.store.pool())
        .await
        .expect("seed work product");
        id
    }

    fn attachment_metadata(attachment_id: Uuid, content_type: &str, byte_size: i64) -> Value {
        let content_path = format!("/api/attachments/{attachment_id}/content");
        json!({
            "attachmentId": attachment_id.to_string(),
            "contentType": content_type,
            "byteSize": byte_size,
            "contentPath": content_path.clone(),
            "openPath": content_path.clone(),
            "downloadPath": format!("{content_path}?download=1"),
            "originalFilename": "shot.png",
        })
    }

    fn artifact_ids(body: &Value) -> Vec<String> {
        body["artifacts"]
            .as_array()
            .expect("artifacts array")
            .iter()
            .map(|item| item["id"].as_str().expect("id").to_owned())
            .collect()
    }

    #[tokio::test]
    async fn artifacts_lists_docs_work_products_and_attachments_with_dedupe() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        let other = create_company(&router, "BetaCo", "BET").await;
        let agent = seed_agent(&state, cid, "Maker").await;
        let issue = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Main task",
                project_id: None,
                parent_id: None,
                identifier: "ALP-1",
                visibility: "open",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        let doc = seed_document(
            &state,
            cid,
            issue,
            "spec",
            Some("Spec"),
            "# Spec\nbody text",
            Some(agent),
            None,
            T2,
        )
        .await;
        seed_document(
            &state,
            cid,
            issue,
            "continuation-summary",
            None,
            "summary",
            Some(agent),
            None,
            T3,
        )
        .await;
        let direct = seed_attachment(
            &state,
            cid,
            issue,
            "image/png",
            Some("shot.png"),
            Some(agent),
            false,
            T3,
        )
        .await;
        seed_attachment(
            &state,
            cid,
            issue,
            "image/png",
            Some("user.png"),
            None,
            false,
            T4,
        )
        .await;
        seed_attachment(
            &state,
            cid,
            issue,
            "text/plain",
            Some("note.txt"),
            Some(agent),
            true,
            T4,
        )
        .await;
        let run = seed_run(&state, cid, agent).await;
        let meta = attachment_metadata(direct, "image/png", 10);
        let wp = seed_work_product(
            &state,
            cid,
            None,
            issue,
            "Screenshot card",
            Some(run),
            Some(&meta),
            T4,
        )
        .await;
        let foreign_issue = seed_issue(
            &state,
            other,
            IssueSeed {
                title: "Foreign",
                project_id: None,
                parent_id: None,
                identifier: "BET-1",
                visibility: "open",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        let foreign_doc = seed_document(
            &state,
            other,
            foreign_issue,
            "spec",
            None,
            "foreign",
            Some(agent),
            None,
            T4,
        )
        .await;

        let (status, body) =
            artifacts_call(&state, local_board(), &cid.to_string(), query(&[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids = artifact_ids(&body);
        assert!(ids.contains(&format!("document:{doc}")), "{body}");
        assert!(ids.contains(&format!("work_product:{wp}")), "{body}");
        assert!(
            !ids.contains(&format!("attachment:{direct}")),
            "deduped: {body}"
        );
        assert!(!ids.contains(&format!("document:{foreign_doc}")), "{body}");
        assert_eq!(ids.len(), 2, "{body}");
        let wp_item = body["artifacts"]
            .as_array()
            .expect("array")
            .iter()
            .find(|item| item["id"] == format!("work_product:{wp}"))
            .expect("wp item")
            .clone();
        assert_eq!(wp_item["mediaKind"], "image");
        assert_eq!(wp_item["createdByAgent"]["name"], "Maker");
        assert_eq!(body["nextCursor"], Value::Null);
    }

    #[tokio::test]
    async fn artifacts_filters_and_cursor_pagination_work_repeatedly() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        let agent = seed_agent(&state, cid, "Maker").await;
        let project = seed_project(&state, cid, "Proj").await;
        let issue = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Alpha task",
                project_id: Some(project),
                parent_id: None,
                identifier: "ALP-1",
                visibility: "open",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        let d1 = seed_document(
            &state,
            cid,
            issue,
            "one",
            Some("Alpha One"),
            "findme body",
            Some(agent),
            None,
            T2,
        )
        .await;
        let d2 = seed_document(
            &state,
            cid,
            issue,
            "two",
            Some("Beta Two"),
            "other",
            Some(agent),
            None,
            T3,
        )
        .await;
        let d3 = seed_document(
            &state,
            cid,
            issue,
            "three",
            Some("Gamma Three"),
            "other",
            Some(agent),
            None,
            T4,
        )
        .await;

        let doc_count_before: i64 = {
            let row = sqlx::query("SELECT COUNT(*) AS c FROM documents")
                .fetch_one(state.store.pool())
                .await
                .expect("count");
            use sqlx::Row;
            row.try_get("c").expect("c")
        };

        // kind + q filters: only d1's body contains findme.
        let (status, body) = artifacts_call(
            &state,
            local_board(),
            &cid.to_string(),
            query(&[("kind", "document"), ("q", "findme")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(artifact_ids(&body), [format!("document:{d1}")], "{body}");

        // projectId filter passes; unknown project empties.
        let (status, body) = artifacts_call(
            &state,
            local_board(),
            &cid.to_string(),
            query(&[("projectId", &project.to_string())]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["artifacts"].as_array().map(Vec::len),
            Some(3),
            "{body}"
        );

        // Cursor paging over 3 docs with limit 2, twice identically.
        let params = query(&[("limit", "2")]);
        let (status, page1) =
            artifacts_call(&state, local_board(), &cid.to_string(), params.clone()).await;
        assert_eq!(status, StatusCode::OK, "{page1}");
        assert_eq!(
            artifact_ids(&page1),
            [format!("document:{d3}"), format!("document:{d2}")],
            "{page1}"
        );
        let cursor = page1["nextCursor"].as_str().expect("cursor").to_owned();
        let mut params2 = params;
        params2.insert("cursor".to_owned(), cursor);
        let (status, page2) =
            artifacts_call(&state, local_board(), &cid.to_string(), params2.clone()).await;
        assert_eq!(status, StatusCode::OK, "{page2}");
        assert_eq!(artifact_ids(&page2), [format!("document:{d1}")], "{page2}");
        assert_eq!(page2["nextCursor"], Value::Null);
        let (status, page1_again) = artifacts_call(
            &state,
            local_board(),
            &cid.to_string(),
            query(&[("limit", "2")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page1, page1_again);
        let (status, page2_again) =
            artifacts_call(&state, local_board(), &cid.to_string(), params2).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page2, page2_again);

        let doc_count_after: i64 = {
            let row = sqlx::query("SELECT COUNT(*) AS c FROM documents")
                .fetch_one(state.store.pool())
                .await
                .expect("count");
            use sqlx::Row;
            row.try_get("c").expect("c")
        };
        assert_eq!(doc_count_before, doc_count_after);
    }

    #[tokio::test]
    async fn artifacts_starred_is_personal_and_empty_for_agents() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        let agent = seed_agent(&state, cid, "Maker").await;
        let user1 = seed_member(&state, cid, "one@example.com", "operator").await;
        let user2 = seed_member(&state, cid, "two@example.com", "operator").await;
        let issue = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Task",
                project_id: None,
                parent_id: None,
                identifier: "ALP-1",
                visibility: "open",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        let d1 = seed_document(&state, cid, issue, "one", None, "a", Some(agent), None, T1).await;
        let d2 = seed_document(&state, cid, issue, "two", None, "b", Some(agent), None, T1).await;
        for (doc, user, starred_at) in [(d1, user1, T2), (d2, user1, T3), (d2, user2, T2)] {
            sqlx::query(
                "INSERT INTO document_memberships (id, company_id, document_id, user_id, starred_at, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(cid.to_string())
            .bind(doc.to_string())
            .bind(user.to_string())
            .bind(starred_at)
            .bind(T1)
            .bind(T1)
            .execute(state.store.pool())
            .await
            .expect("seed starred");
        }

        let (status, body) = artifacts_call(
            &state,
            session_user(user1, cid, false),
            &cid.to_string(),
            query(&[("starred", "true")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            artifact_ids(&body),
            [format!("document:{d2}"), format!("document:{d1}")],
            "{body}"
        );

        let (status, body) = artifacts_call(
            &state,
            session_user(user2, cid, false),
            &cid.to_string(),
            query(&[("starred", "true")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(artifact_ids(&body), [format!("document:{d2}")], "{body}");

        let (status, body) = artifacts_call(
            &state,
            agent_actor(agent, cid),
            &cid.to_string(),
            query(&[("starred", "true")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["artifacts"], json!([]));
        assert_eq!(body["nextCursor"], Value::Null);
    }

    #[tokio::test]
    async fn artifacts_grouping_by_task_and_parent_task() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        let agent = seed_agent(&state, cid, "Maker").await;
        let parent = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Parent",
                project_id: None,
                parent_id: None,
                identifier: "ALP-1",
                visibility: "open",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        let child = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Child",
                project_id: None,
                parent_id: Some(parent),
                identifier: "ALP-2",
                visibility: "open",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        seed_document(
            &state,
            cid,
            child,
            "plan",
            None,
            "child doc",
            Some(agent),
            None,
            T2,
        )
        .await;
        seed_attachment(
            &state,
            cid,
            child,
            "image/png",
            Some("child.png"),
            Some(agent),
            false,
            T3,
        )
        .await;
        seed_document(
            &state,
            cid,
            parent,
            "notes",
            None,
            "parent doc",
            Some(agent),
            None,
            T4,
        )
        .await;

        // parent_task: one group rooted at the parent with all 3.
        let (status, body) = artifacts_call(
            &state,
            local_board(),
            &cid.to_string(),
            query(&[("groupBy", "parent_task")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["artifacts"], json!([]));
        let groups = body["groups"].as_array().expect("groups");
        assert_eq!(groups.len(), 1, "{body}");
        assert_eq!(groups[0]["id"], format!("parent_task:{parent}"));
        assert_eq!(groups[0]["issue"]["id"], parent.to_string());
        assert_eq!(groups[0]["count"], 3);
        assert_eq!(groups[0]["mediaKinds"], json!(["document", "image"]));
        assert_eq!(
            groups[0]["previewArtifacts"].as_array().map(Vec::len),
            Some(3)
        );
        assert!(
            groups[0]["href"]
                .as_str()
                .expect("href")
                .contains("groupBy=parent_task"),
            "{body}"
        );
        assert!(
            groups[0]["href"]
                .as_str()
                .expect("href")
                .contains(&format!("groupIssueId={parent}")),
            "{body}"
        );

        // task with groupIssueId selects the child's own group.
        let (status, body) = artifacts_call(
            &state,
            local_board(),
            &cid.to_string(),
            query(&[("groupBy", "task"), ("groupIssueId", &child.to_string())]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["selectedGroup"]["issue"]["id"], child.to_string());
        assert_eq!(body["selectedGroup"]["count"], 2, "{body}");
        assert_eq!(artifact_ids(&body).len(), 2, "{body}");

        // Unknown and foreign group ids select nothing.
        for gid in [new_id(), {
            let other = create_company(&router, "BetaCo", "BET").await;
            seed_issue(
                &state,
                other,
                IssueSeed {
                    title: "Foreign",
                    project_id: None,
                    parent_id: None,
                    identifier: "BET-1",
                    visibility: "open",
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    updated_at: T1,
                },
            )
            .await
        }] {
            let (status, body) = artifacts_call(
                &state,
                local_board(),
                &cid.to_string(),
                query(&[("groupBy", "task"), ("groupIssueId", &gid.to_string())]),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["selectedGroup"], Value::Null, "{body}");
            assert_eq!(body["artifacts"], json!([]));
        }
    }

    #[tokio::test]
    async fn artifacts_respects_task_and_project_privacy_for_users_and_agents() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        let agent = seed_agent(&state, cid, "Maker").await;
        let other_agent = seed_agent(&state, cid, "Other").await;
        let owner = seed_member(&state, cid, "owner@example.com", "operator").await;
        let member = seed_member(&state, cid, "member@example.com", "operator").await;
        let viewer = seed_member(&state, cid, "viewer@example.com", "viewer").await;
        let project = seed_project(&state, cid, "Secret Proj").await;
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project.to_string())
            .execute(state.store.pool())
            .await
            .expect("private project");
        state
            .store
            .insert_project_access_member(cid, project, "user", &owner.to_string())
            .await
            .expect("grant owner project");

        let private_issue = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Private task",
                project_id: Some(project),
                parent_id: None,
                identifier: "ALP-9",
                visibility: "private",
                assignee_agent_id: None,
                assignee_user_id: Some(owner.to_string()),
                updated_at: T1,
            },
        )
        .await;
        let doc = seed_document(
            &state,
            cid,
            private_issue,
            "secret",
            None,
            "hidden",
            Some(agent),
            None,
            T2,
        )
        .await;
        let expected = format!("document:{doc}");
        let open_issue = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Open task",
                project_id: Some(project),
                parent_id: None,
                identifier: "ALP-10",
                visibility: "open",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        let open_doc = seed_document(
            &state,
            cid,
            open_issue,
            "listed",
            None,
            "listed",
            Some(agent),
            None,
            T3,
        )
        .await;

        let contains = |body: &Value, id: &str| artifact_ids(body).iter().any(|x| x == id);

        // Member and viewer see nothing from the private project.
        for actor in [
            session_user(member, cid, false),
            session_user(viewer, cid, true),
            agent_actor(other_agent, cid),
        ] {
            let (status, body) = artifacts_call(&state, actor, &cid.to_string(), query(&[])).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(!contains(&body, &expected), "{body}");
            assert!(!contains(&body, &format!("document:{open_doc}")), "{body}");
        }

        // Membership of the private project opens every task in it,
        // private ones included (TS `projectMember`).
        state
            .store
            .insert_project_access_member(cid, project, "agent", &agent.to_string())
            .await
            .expect("grant agent project");
        let (status, body) = artifacts_call(
            &state,
            agent_actor(agent, cid),
            &cid.to_string(),
            query(&[]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(contains(&body, &expected), "{body}");
        assert!(contains(&body, &format!("document:{open_doc}")), "{body}");

        // Owner (project grant + assignee) and unassigned agent
        // denial before grant already covered; owner sees both.
        let (status, body) = artifacts_call(
            &state,
            session_user(owner, cid, false),
            &cid.to_string(),
            query(&[]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(contains(&body, &expected), "{body}");

        // Admin and local board see everything.
        for (label, actor) in [("admin", admin_user(new_id())), ("local", local_board())] {
            let (status, body) = artifacts_call(&state, actor, &cid.to_string(), query(&[])).await;
            assert_eq!(status, StatusCode::OK, "{label} {body}");
            assert!(contains(&body, &expected), "{label} {body}");
        }
    }

    #[tokio::test]
    async fn artifacts_bad_queries_are_refused() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        let long_q = "x".repeat(161);
        let cases: Vec<HashMap<String, String>> = vec![
            query(&[("kind", "banana")]),
            query(&[("projectId", "nope")]),
            query(&[("agentId", "nope")]),
            query(&[("groupIssueId", "nope")]),
            query(&[("groupBy", "bogus")]),
            query(&[("starred", "yes")]),
            query(&[("limit", "0")]),
            query(&[("limit", "101")]),
            query(&[("limit", "abc")]),
            query(&[("cursor", "garbage!!")]),
            query(&[("cursor", "")]),
            query(&[("q", &long_q)]),
        ];
        for params in cases {
            let (status, body) =
                artifacts_call(&state, local_board(), &cid.to_string(), params).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(
                body["error"].as_str().is_some_and(|e| !e.is_empty()),
                "{body}"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_feedback(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        project_id: Option<Uuid>,
        target_type: &str,
        vote: &str,
        status: &str,
        created_at: &str,
    ) -> Uuid {
        let vote_id = new_id();
        sqlx::query(
            "INSERT INTO feedback_votes \
                 (id, company_id, issue_id, target_type, target_id, author_user_id, vote, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'author-1', ?, ?, ?)",
        )
        .bind(vote_id.to_string())
        .bind(cid.to_string())
        .bind(issue_id.to_string())
        .bind(target_type)
        .bind(format!("target-{vote_id}"))
        .bind(vote)
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("seed vote");
        let export_id = new_id();
        sqlx::query(
            "INSERT INTO feedback_exports \
                 (id, company_id, feedback_vote_id, issue_id, project_id, author_user_id, target_type, target_id, vote, status, payload_snapshot, target_summary, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'author-1', ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(export_id.to_string())
        .bind(cid.to_string())
        .bind(vote_id.to_string())
        .bind(issue_id.to_string())
        .bind(project_id.map(|p| p.to_string()))
        .bind(target_type)
        .bind(format!("target-{vote_id}"))
        .bind(vote)
        .bind(status)
        .bind(json!({ "secret": "payload" }).to_string())
        .bind(json!({ "label": target_type }).to_string())
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("seed export");
        export_id
    }

    #[tokio::test]
    async fn feedback_traces_filters_and_payload_toggle() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        let member = seed_member(&state, cid, "member@example.com", "operator").await;
        let project = seed_project(&state, cid, "Proj").await;
        let issue = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Task",
                project_id: Some(project),
                parent_id: None,
                identifier: "ALP-1",
                visibility: "open",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        let private_issue = seed_issue(
            &state,
            cid,
            IssueSeed {
                title: "Private",
                project_id: None,
                parent_id: None,
                identifier: "ALP-2",
                visibility: "private",
                assignee_agent_id: None,
                assignee_user_id: None,
                updated_at: T1,
            },
        )
        .await;
        let a = seed_feedback(
            &state,
            cid,
            issue,
            Some(project),
            "issue_comment",
            "up",
            "sent",
            T2,
        )
        .await;
        let b = seed_feedback(
            &state,
            cid,
            issue,
            Some(project),
            "issue_document_revision",
            "down",
            "local_only",
            T3,
        )
        .await;
        seed_feedback(
            &state,
            cid,
            private_issue,
            None,
            "issue_comment",
            "up",
            "pending",
            T4,
        )
        .await;

        // Member: private issue trace hidden; payload null by default.
        let (status, body) = feedback_call(
            &state,
            session_user(member, cid, false),
            &cid.to_string(),
            query(&[]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<&str> = body
            .as_array()
            .expect("array")
            .iter()
            .map(|t| t["id"].as_str().expect("id"))
            .collect();
        assert_eq!(
            ids,
            [b.to_string().as_str(), a.to_string().as_str()],
            "{body}"
        );
        assert_eq!(body[0]["payloadSnapshot"], Value::Null);
        assert_eq!(body[0]["targetSummary"]["label"], "issue_document_revision");

        // Filters.
        for (params, expected) in [
            (query(&[("vote", "up")]), vec![a.to_string().as_str()]),
            (
                query(&[("status", "local_only")]),
                vec![b.to_string().as_str()],
            ),
            (
                query(&[("sharedOnly", "true")]),
                vec![a.to_string().as_str()],
            ),
            (
                query(&[("targetType", "issue_comment")]),
                vec![a.to_string().as_str()],
            ),
            (
                query(&[("from", "2026-01-02T12:00:00Z")]),
                vec![b.to_string().as_str()],
            ),
            (
                query(&[("to", "2026-01-02T12:00:00Z")]),
                vec![a.to_string().as_str()],
            ),
            (
                query(&[("issueId", &issue.to_string())]),
                vec![b.to_string().as_str(), a.to_string().as_str()],
            ),
            (
                query(&[("projectId", &project.to_string())]),
                vec![b.to_string().as_str(), a.to_string().as_str()],
            ),
        ] {
            let (status, body) = feedback_call(
                &state,
                session_user(member, cid, false),
                &cid.to_string(),
                params,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let got: Vec<&str> = body
                .as_array()
                .expect("array")
                .iter()
                .map(|t| t["id"].as_str().expect("id"))
                .collect();
            assert_eq!(got, expected, "{body}");
        }

        // includePayload reveals the snapshot; repeat is identical.
        let params = query(&[("includePayload", "true")]);
        let (status, body1) = feedback_call(
            &state,
            session_user(member, cid, false),
            &cid.to_string(),
            params.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body1}");
        assert_eq!(body1[0]["payloadSnapshot"]["secret"], "payload");
        let (status, body2) = feedback_call(
            &state,
            session_user(member, cid, false),
            &cid.to_string(),
            params,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body1, body2);

        // Admin sees the private trace too.
        let (status, body) =
            feedback_call(&state, admin_user(new_id()), &cid.to_string(), query(&[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().map(Vec::len), Some(3), "{body}");
    }

    #[tokio::test]
    async fn feedback_traces_bad_queries_are_refused() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        for params in [
            query(&[("targetType", "bogus")]),
            query(&[("vote", "sideways")]),
            query(&[("status", "bogus")]),
            query(&[("from", "not-a-date")]),
            query(&[("to", "not-a-date")]),
        ] {
            let (status, body) =
                feedback_call(&state, local_board(), &cid.to_string(), params).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
    }

    #[tokio::test]
    async fn auth_gates_and_other_companies() {
        let (router, state) = setup().await;
        let cid = create_company(&router, "AlphaCo", "ALP").await;
        let other = create_company(&router, "BetaCo", "BET").await;
        let agent = seed_agent(&state, cid, "Maker").await;
        let foreign_agent = seed_agent(&state, other, "Foreign").await;
        let member = seed_member(&state, cid, "member@example.com", "operator").await;
        let viewer = seed_member(&state, cid, "viewer@example.com", "viewer").await;

        // Anonymous: 401 on both.
        for (status, _) in [
            artifacts_call(&state, Actor::None, &cid.to_string(), query(&[])).await,
            feedback_call(&state, Actor::None, &cid.to_string(), query(&[])).await,
        ] {
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }

        // Any agent: feedback 403 before company checks.
        for actor in [agent_actor(agent, cid), agent_actor(foreign_agent, other)] {
            let (status, body) = feedback_call(&state, actor, &cid.to_string(), query(&[])).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "board access required");
        }

        // Cross-company agent on artifacts: 404.
        let (status, _) = artifacts_call(
            &state,
            agent_actor(foreign_agent, other),
            &cid.to_string(),
            query(&[]),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Non-member, unknown, and malformed company ids: 404 both.
        let outsider = session_user(new_id(), other, false);
        for actor in [outsider.clone(), local_board()] {
            for target in [
                cid.to_string(),
                new_id().to_string(),
                "not-a-uuid".to_owned(),
            ] {
                if matches!(
                    actor,
                    Actor::Board {
                        source: BoardSource::LocalImplicit,
                        ..
                    }
                ) && target == cid.to_string()
                {
                    continue;
                }
                let (status, _) = artifacts_call(&state, actor.clone(), &target, query(&[])).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{target}");
                let (status, _) = feedback_call(&state, actor.clone(), &target, query(&[])).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{target}");
            }
        }

        // Viewer, member, admin, local board: 200 on both.
        for actor in [
            session_user(viewer, cid, true),
            session_user(member, cid, false),
            admin_user(new_id()),
            local_board(),
        ] {
            let (status, body) =
                artifacts_call(&state, actor.clone(), &cid.to_string(), query(&[])).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let (status, body) = feedback_call(&state, actor, &cid.to_string(), query(&[])).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
}
