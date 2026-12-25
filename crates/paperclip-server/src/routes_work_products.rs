//! Issue work products (W2-05): list/register/edit/remove
//! deliverables, the readable pull-request batch, and
//! attachment-backed Markdown review documents. Attachment
//! content adapters are stubbed until W2-07 binds its storage
//! reader (plan step 5 fallback errors).

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::StoreError;
use paperclip_db::attachments::Attachment;
use paperclip_domain::Issue;
use paperclip_domain::redaction::redact_value;
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_attachments::first_bytes;
use crate::routes_issues::board_user_id;
use crate::routes_mcp4::{ensure_work_product_review_document, require_write_access};
use crate::services::authorization::{issue_readable, read_scope, redact_issue_references};
use crate::services::skill_github_http::valid_owner_repo_segment;
use crate::services::trust_preset::{
    Exposure, IssueTrustContext, TrustDeny, WriteTrust, is_low_trust_quarantined, reader_exposure,
    resolve_document_write_source_trust,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/issues/pull-request-work-products",
            get(pull_request_batch),
        )
        .route("/api/issues/{id}/work-products", get(list_work_products))
        .route(
            "/api/issues/{id}/work-products",
            axum::routing::post(create_work_product),
        )
        .route(
            "/api/work-products/{id}",
            axum::routing::patch(patch_work_product),
        )
        .route(
            "/api/work-products/{id}",
            axum::routing::delete(delete_work_product),
        )
        .route(
            "/api/issues/{id}/work-products/{workProductId}/review-document",
            axum::routing::post(review_document),
        )
}

const PRODUCT_TYPES: &[&str] = &[
    "preview_url",
    "runtime_service",
    "pull_request",
    "branch",
    "commit",
    "artifact",
    "document",
];
pub(crate) const PRODUCT_STATUSES: &[&str] = &[
    "active",
    "ready_for_review",
    "approved",
    "changes_requested",
    "merged",
    "closed",
    "failed",
    "archived",
    "draft",
];
pub(crate) const REVIEW_STATES: &[&str] = &[
    "none",
    "needs_board_review",
    "approved",
    "changes_requested",
];
pub(crate) const HEALTH_STATUSES: &[&str] = &["unknown", "healthy", "unhealthy"];

const REVIEW_DOC_MAX_BYTES: usize = 512 * 1024;

fn internal_error() -> ApiError {
    ApiError::internal("internal server error")
}

fn invalid_payload() -> ApiError {
    ApiError::validation("Invalid work product payload")
}

fn issue_not_found() -> ApiError {
    ApiError::not_found("Issue not found")
}

fn work_product_not_found() -> ApiError {
    ApiError::not_found("Work product not found")
}

fn status_json(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn json_no_store(value: Value) -> Response {
    let mut response = Json(value).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn map_trust_deny(err: TrustDeny) -> ApiError {
    if err.reason == "store_error" {
        tracing::error!(detail = %err.detail, "work product trust resolution failed");
        internal_error()
    } else {
        ApiError::forbidden("Issue access denied by trust policy")
    }
}

fn trust_ctx(issue: &Issue) -> IssueTrustContext {
    IssueTrustContext {
        issue_id: issue.id,
        company_id: issue.company_id,
        project_id: issue.project_id,
    }
}

/// Resolve an issue path by canonical UUID or uppercase
/// identifier; missing issues conceal as `Issue not found`.
async fn resolve_issue_ref(state: &AppState, reference: &str) -> Result<Issue, ApiError> {
    let trimmed = reference.trim();
    let wanted = if Uuid::parse_str(trimmed).is_ok() {
        trimmed.to_owned()
    } else {
        trimmed.to_uppercase()
    };
    state
        .store
        .get_issue_by_ref(&wanted)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => issue_not_found(),
            _ => internal_error(),
        })
}

/// Board/agent visibility for one issue (no trust exposure):
/// company access, tree readability or agent readability,
/// project readability, and the conversation owner rule.
async fn issue_visible(state: &AppState, actor: &Actor, issue: &Issue) -> Result<bool, ApiError> {
    if !actor.can_access_company(issue.company_id) {
        return Ok(false);
    }
    issue_readable(&state.store, actor, issue)
        .await
        .map_err(|_| internal_error())
}

/// Blank a product's project, and its workspace, where the caller may
/// not see those. Both come from the task by default, which does not
/// grant them.
async fn redact_product_references(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    products: &mut [Value],
) -> Result<(), ApiError> {
    let Some(scope) = read_scope(actor) else {
        return Err(internal_error());
    };
    redact_issue_references(&state.store, actor, company_id, products)
        .await
        .map_err(|_| internal_error())?;
    let mut workspaces: HashMap<String, bool> = HashMap::new();
    for product in products {
        let Some(product) = product.as_object_mut() else {
            continue;
        };
        product.entry("projectId").or_insert(Value::Null);
        let Some(raw) = product.get("executionWorkspaceId").and_then(Value::as_str) else {
            continue;
        };
        let raw = raw.to_owned();
        let readable = match (workspaces.get(&raw), Uuid::parse_str(&raw)) {
            (Some(known), _) => *known,
            (None, Err(_)) => false,
            (None, Ok(id)) => state
                .store
                .execution_workspace_readable(company_id, &scope, id)
                .await
                .map_err(|_| internal_error())?,
        };
        if !readable {
            product.insert("executionWorkspaceId".to_owned(), Value::Null);
        }
        workspaces.insert(raw, readable);
    }
    Ok(())
}

/// One written product as its writer may see it.
pub(crate) async fn product_response(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    status: StatusCode,
    product: &Value,
) -> Result<Response, ApiError> {
    let mut product = redact_value(product);
    let rows = std::slice::from_mut(&mut product);
    redact_product_references(state, actor, issue.company_id, rows).await?;
    Ok(status_json(status, product))
}

/// Read exposure for one already-resolved issue (W2-05):
/// anonymous 401, wrong company or invisible issues conceal
/// as 404 `Issue not found`, then trust exposure decides
/// raw vs redacted (store errors become 500).
pub(crate) async fn work_product_read_exposure(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<Exposure, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    if !issue_visible(state, actor, issue).await? {
        return Err(issue_not_found());
    }
    reader_exposure(&state.store, actor, &trust_ctx(issue))
        .await
        .map_err(map_trust_deny)
}

/// Stored-only masked product list (W2-05, reused by W2-08):
/// redacted exposure omits quarantined rows; credential
/// masking applies to every returned product.
pub(crate) async fn read_work_products(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    exposure: Exposure,
) -> Result<Vec<Value>, ApiError> {
    let rows = state
        .store
        .list_issue_work_products(issue.company_id, issue.id)
        .await
        .map_err(|_| internal_error())?;
    let mut products = mask_products(rows, exposure);
    redact_product_references(state, actor, issue.company_id, &mut products).await?;
    Ok(products)
}

fn mask_products(rows: Vec<Value>, exposure: Exposure) -> Vec<Value> {
    rows.into_iter()
        .filter(|row| {
            exposure == Exposure::Raw || !is_low_trust_quarantined(row.get("sourceTrust"))
        })
        .map(|row| redact_value(&row))
        .collect()
}

fn actor_kind_id(actor: &Actor) -> (String, String) {
    match actor {
        Actor::Agent { agent_id, .. } => ("agent".to_owned(), agent_id.to_string()),
        _ => ("user".to_owned(), board_user_id(actor)),
    }
}

fn limiter_caller_id(actor: &Actor) -> String {
    match actor {
        Actor::Agent { agent_id, .. } => format!("agent:{agent_id}"),
        _ => format!("board:{}", board_user_id(actor)),
    }
}

/// Status-only recovery runs cannot touch deliverables
/// (W2-05): the authenticated run's context snapshot must
/// match the exact four-field status-only shape.
async fn status_only_guard(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    let Actor::Agent {
        run_id: Some(run_id),
        ..
    } = actor
    else {
        return Ok(());
    };
    let snapshot = state
        .store
        .get_run_context_snapshot(*run_id)
        .await
        .map_err(|_| internal_error())?;
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    let blocked = snapshot.get("recoveryIntent").and_then(Value::as_str) == Some("status_only")
        && snapshot.get("allowDeliverableWork") == Some(&Value::Bool(false))
        && snapshot.get("allowDocumentUpdates") == Some(&Value::Bool(false))
        && snapshot.get("resumeRequiresNormalModel") == Some(&Value::Bool(true));
    if blocked {
        Err(ApiError::forbidden(
            "Status-only recovery runs cannot update issue documents, plans, or deliverable artifacts",
        ))
    } else {
        Ok(())
    }
}

fn map_write_error(err: StoreError) -> ApiError {
    match err {
        StoreError::InvalidData(field, _) => match field.as_str() {
            "projectId" => {
                ApiError::validation("projectId must identify a project in this company")
            }
            "executionWorkspaceId" => ApiError::validation(
                "executionWorkspaceId must identify an execution workspace in this company. Project workspace IDs are not execution workspace IDs. Omit this field when no execution workspace is available.",
            ),
            "runtimeServiceId" => ApiError::validation(
                "runtimeServiceId must identify a runtime service for this issue or execution workspace",
            ),
            _ => invalid_payload(),
        },
        StoreError::Conflict(msg) => ApiError::conflict(msg),
        _ => internal_error(),
    }
}

/// A product may be placed only on a project and workspace its writer may
/// read; a hidden one answers like one of another company.
async fn require_readable_placement(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    fields: &serde_json::Map<String, Value>,
) -> Result<(), ApiError> {
    let scope = read_scope(actor).ok_or_else(internal_error)?;
    let named = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
    };
    let hidden =
        |key: &str| map_write_error(StoreError::InvalidData(key.to_owned(), String::new()));
    if let Some(id) = named("projectId")
        && !state
            .store
            .project_readable(issue.company_id, &scope, id)
            .await
            .map_err(|_| internal_error())?
    {
        return Err(hidden("projectId"));
    }
    if let Some(id) = named("executionWorkspaceId")
        && !state
            .store
            .execution_workspace_readable(issue.company_id, &scope, id)
            .await
            .map_err(|_| internal_error())?
    {
        return Err(hidden("executionWorkspaceId"));
    }
    Ok(())
}

fn map_json_rejection(err: JsonRejection) -> ApiError {
    match err.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::payload_too_large("Request body too large"),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => {
            ApiError::unsupported_media_type("Content-Type must be application/json")
        }
        _ => ApiError::bad_request("Invalid JSON body"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum BodyRun {
    Absent,
    Null,
    Value(Uuid),
}

struct ParsedPayload {
    fields: Map<String, Value>,
    body_run: BodyRun,
}

fn opt_nullable_string(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<String>>, ApiError> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) => Ok(Some(Some(text.clone()))),
        Some(_) => Err(invalid_payload()),
    }
}

fn opt_nullable_uuid(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<Uuid>>, ApiError> {
    match opt_nullable_string(obj, key)? {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(text)) => Uuid::parse_str(&text)
            .map(|parsed| Some(Some(parsed)))
            .map_err(|_| invalid_payload()),
    }
}

fn required_nonempty_string(
    obj: &Map<String, Value>,
    key: &str,
    required: bool,
) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None => {
            if required {
                Err(invalid_payload())
            } else {
                Ok(None)
            }
        }
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        _ => Err(invalid_payload()),
    }
}

fn opt_enum(
    obj: &Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::String(text)) if allowed.contains(&text.as_str()) => Ok(Some(text.clone())),
        _ => Err(invalid_payload()),
    }
}

fn validate_resource_ref(metadata: &Value) -> Result<Value, ApiError> {
    let invalid = invalid_payload;
    let Some(obj) = metadata.as_object() else {
        return Err(invalid());
    };
    let mut out = obj.clone();
    let Some(reference) = obj.get("resourceRef") else {
        return Ok(Value::Object(out));
    };
    if reference.is_null() {
        return Ok(Value::Object(out));
    }
    let Some(reference) = reference.as_object() else {
        return Err(invalid());
    };
    if reference.get("kind").and_then(Value::as_str) != Some("workspace_file") {
        return Err(invalid());
    }
    match reference.get("workspaceKind").and_then(Value::as_str) {
        Some("execution_workspace") | Some("project_workspace") => {}
        _ => return Err(invalid()),
    }
    let parse_uuid_field = |key: &str| -> Result<Option<Value>, ApiError> {
        match reference.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if Uuid::parse_str(text).is_ok() => {
                Ok(Some(Value::String(text.clone())))
            }
            _ => Err(invalid()),
        }
    };
    let workspace_id = parse_uuid_field("workspaceId")?.ok_or_else(invalid)?;
    let nonempty = |key: &str| -> Result<Value, ApiError> {
        match reference.get(key) {
            Some(Value::String(text)) if !text.trim().is_empty() => Ok(Value::String(text.clone())),
            _ => Err(invalid()),
        }
    };
    let mut cleaned = Map::new();
    cleaned.insert(
        "kind".to_owned(),
        Value::String("workspace_file".to_owned()),
    );
    cleaned.insert(
        "workspaceKind".to_owned(),
        reference
            .get("workspaceKind")
            .cloned()
            .unwrap_or(Value::Null),
    );
    cleaned.insert("workspaceId".to_owned(), workspace_id);
    cleaned.insert("relativePath".to_owned(), nonempty("relativePath")?);
    cleaned.insert("displayPath".to_owned(), nonempty("displayPath")?);
    for key in ["issueId", "projectId"] {
        if let Some(value) = parse_uuid_field(key)? {
            cleaned.insert(key.to_owned(), value);
        }
    }
    match reference.get("projectName") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) if !text.trim().is_empty() => {
            cleaned.insert("projectName".to_owned(), Value::String(text.clone()));
        }
        _ => return Err(invalid()),
    }
    for key in ["line", "column"] {
        match reference.get(key) {
            None | Some(Value::Null) => {}
            Some(value) => match value.as_u64() {
                Some(number) if number >= 1 => {
                    cleaned.insert(key.to_owned(), Value::Number(number.into()));
                }
                _ => return Err(invalid()),
            },
        }
    }
    out.insert("resourceRef".to_owned(), Value::Object(cleaned));
    Ok(Value::Object(out))
}

fn parse_product_payload(body: &Value, is_create: bool) -> Result<ParsedPayload, ApiError> {
    let Some(obj) = body.as_object() else {
        return Err(invalid_payload());
    };
    let mut fields = Map::new();
    // Required-on-create strings.
    if let Some(text) = required_nonempty_string(obj, "title", is_create)? {
        fields.insert("title".to_owned(), Value::String(text));
    }
    if let Some(text) = required_nonempty_string(obj, "provider", is_create)? {
        fields.insert("provider".to_owned(), Value::String(text));
    }
    match obj.get("type") {
        None => {
            if is_create {
                return Err(invalid_payload());
            }
        }
        Some(Value::String(text)) if PRODUCT_TYPES.contains(&text.as_str()) => {
            fields.insert("type".to_owned(), Value::String(text.clone()));
        }
        _ => return Err(invalid_payload()),
    }
    for key in ["projectId", "executionWorkspaceId", "runtimeServiceId"] {
        if let Some(value) = opt_nullable_uuid(obj, key)? {
            fields.insert(
                key.to_owned(),
                value
                    .map(|v| Value::String(v.to_string()))
                    .unwrap_or(Value::Null),
            );
        }
    }
    for key in ["externalId", "summary"] {
        if let Some(value) = opt_nullable_string(obj, key)? {
            fields.insert(
                key.to_owned(),
                value.map(Value::String).unwrap_or(Value::Null),
            );
        }
    }
    if let Some(value) = opt_nullable_string(obj, "url")? {
        if let Some(text) = &value {
            let parsed = reqwest::Url::parse(text).map_err(|_| invalid_payload())?;
            let scheme_ok = matches!(parsed.scheme(), "http" | "https");
            if !scheme_ok
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(invalid_payload());
            }
        }
        fields.insert(
            "url".to_owned(),
            value.map(Value::String).unwrap_or(Value::Null),
        );
    }
    match obj.get("metadata") {
        None => {}
        Some(Value::Null) => {
            fields.insert("metadata".to_owned(), Value::Null);
        }
        Some(other) => {
            if !other.is_object() {
                return Err(invalid_payload());
            }
            fields.insert("metadata".to_owned(), validate_resource_ref(other)?);
        }
    }
    for (key, allowed) in [
        ("status", PRODUCT_STATUSES),
        ("reviewState", REVIEW_STATES),
        ("healthStatus", HEALTH_STATUSES),
    ] {
        match opt_enum(obj, key, allowed)? {
            Some(text) => {
                fields.insert(key.to_owned(), Value::String(text));
            }
            None => {
                if is_create {
                    let default = match key {
                        "status" => "active",
                        "reviewState" => "none",
                        _ => "unknown",
                    };
                    fields.insert(key.to_owned(), Value::String(default.to_owned()));
                }
            }
        }
    }
    match obj.get("isPrimary") {
        None => {
            if is_create {
                fields.insert("isPrimary".to_owned(), Value::Bool(false));
            }
        }
        Some(Value::Bool(flag)) => {
            fields.insert("isPrimary".to_owned(), Value::Bool(*flag));
        }
        _ => return Err(invalid_payload()),
    }
    let body_run = match obj.get("createdByRunId") {
        None => BodyRun::Absent,
        Some(Value::Null) => BodyRun::Null,
        Some(Value::String(text)) => Uuid::parse_str(text)
            .map(BodyRun::Value)
            .map_err(|_| invalid_payload())?,
        Some(_) => return Err(invalid_payload()),
    };
    Ok(ParsedPayload { fields, body_run })
}

/// The fields of a new one as they are written, or none when it cannot be one.
pub(crate) fn product_fields(said: &Value) -> Option<Map<String, Value>> {
    let parsed = parse_product_payload(said, true).ok()?;
    Some(parsed.fields)
}

/// Resolve the effective `createdByRunId` (W2-05). Outer
/// `None` means unchanged (PATCH omitted); inner value is the
/// run to store (null clears).
async fn resolve_created_run(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    write_trust: &WriteTrust,
    body_run: &BodyRun,
    is_create: bool,
) -> Result<Option<Option<Uuid>>, ApiError> {
    match actor {
        Actor::Agent { agent_id, .. } => {
            let verified = write_trust.created_by_run_id;
            if let (BodyRun::Value(requested), Some(verified_id)) = (body_run, verified)
                && requested != &verified_id
            {
                return Err(ApiError::forbidden(
                    "createdByRunId must match the authenticated agent run",
                ));
            }
            if let Some(verified_id) = verified {
                let tied = match state.store.get_run(verified_id).await {
                    Ok(run) => run.company_id == issue.company_id && run.agent_id == *agent_id,
                    Err(_) => false,
                };
                if !tied {
                    return Err(ApiError::forbidden(
                        "createdByRunId is not valid for this work product actor",
                    ));
                }
                return match body_run {
                    BodyRun::Absent => {
                        if is_create {
                            Ok(Some(Some(verified_id)))
                        } else {
                            Ok(None)
                        }
                    }
                    BodyRun::Null => {
                        if is_create {
                            Ok(Some(Some(verified_id)))
                        } else {
                            Err(ApiError::forbidden(
                                "createdByRunId must match the authenticated agent run",
                            ))
                        }
                    }
                    BodyRun::Value(_) => Ok(Some(Some(verified_id))),
                };
            }
            match body_run {
                BodyRun::Value(_) => Err(ApiError::forbidden(
                    "createdByRunId must match the authenticated agent run",
                )),
                BodyRun::Null => Ok(Some(None)),
                BodyRun::Absent => {
                    if is_create {
                        Ok(Some(None))
                    } else {
                        Ok(None)
                    }
                }
            }
        }
        _ => match body_run {
            BodyRun::Absent => {
                if is_create {
                    Ok(Some(None))
                } else {
                    Ok(None)
                }
            }
            BodyRun::Null => Ok(Some(None)),
            BodyRun::Value(requested) => {
                let run = state.store.get_run(*requested).await.map_err(|_| {
                    ApiError::forbidden("createdByRunId is not valid for this company")
                })?;
                if run.company_id != issue.company_id {
                    return Err(ApiError::forbidden(
                        "createdByRunId is not valid for this company",
                    ));
                }
                let agent_ok = match state.store.get_agent(run.agent_id).await {
                    Ok(agent) => agent.company_id == issue.company_id,
                    Err(_) => false,
                };
                if !agent_ok {
                    return Err(ApiError::forbidden(
                        "createdByRunId is not valid for this company",
                    ));
                }
                Ok(Some(Some(*requested)))
            }
        },
    }
}

fn normalize_content_type(text: &str) -> String {
    let head = text
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if head.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        head
    }
}

/// What the result says of a file that is attached to its task.
pub(crate) fn canonical_attachment_metadata(attachment: &Value, attachment_id: Uuid) -> Value {
    let content_path = format!("/api/attachments/{attachment_id}/content");
    serde_json::json!({
        "attachmentId": attachment_id.to_string(),
        "contentType": normalize_content_type(
            attachment.get("contentType").and_then(Value::as_str).unwrap_or_default()
        ),
        "byteSize": attachment.get("byteSize").cloned().unwrap_or(Value::Null),
        "contentPath": content_path,
        "openPath": content_path,
        "downloadPath": format!("{content_path}?download=1"),
        "originalFilename": attachment.get("originalFilename").cloned().unwrap_or(Value::Null),
    })
}

/// A file of this very task. The caller may read the task.
async fn file_of_task(
    state: &AppState,
    issue: &Issue,
    attachment_id: Uuid,
) -> Result<Option<Attachment>, ApiError> {
    let found = state.store.task_file(attachment_id).await;
    let found = found.map_err(|_| internal_error())?;
    Ok(found.filter(|found| found.issue == issue.id && found.file.company_id == issue.company_id))
}

async fn find_work_product_attachment(
    state: &AppState,
    issue: &Issue,
    attachment_id: Uuid,
) -> Result<Option<Value>, ApiError> {
    let found = file_of_task(state, issue, attachment_id).await?;
    Ok(found.map(|found| found.shown()))
}

/// At most `max_bytes + 1` bytes of a file, so that a longer one is seen to be
/// one. None means it is gone from the disk.
async fn load_markdown_attachment(
    state: &AppState,
    issue: &Issue,
    attachment_id: Uuid,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, ApiError> {
    match file_of_task(state, issue, attachment_id).await? {
        Some(found) => first_bytes(state, &found, max_bytes + 1).await,
        None => Ok(None),
    }
}

fn attachment_id_of(metadata: &Value) -> Result<Uuid, ApiError> {
    let invalid = || ApiError::validation("Invalid attachment artifact metadata");
    let text = metadata
        .get("attachmentId")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    Uuid::parse_str(text).map_err(|_| invalid())
}

/// Canonicalize paperclip-artifact metadata in `fields`
/// (W2-05 step 5). Returns the attachment id when triggered.
async fn canonicalize_attachment(
    state: &AppState,
    issue: &Issue,
    fields: &mut Map<String, Value>,
    existing: Option<&Value>,
    is_create: bool,
) -> Result<Option<Uuid>, ApiError> {
    let existing_str = |key: &str| -> Option<String> {
        existing
            .and_then(|row| row.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let eff_type = fields
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| existing_str("type"));
    let eff_provider = fields
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| existing_str("provider"));
    if eff_type.as_deref() != Some("artifact") || eff_provider.as_deref() != Some("paperclip") {
        return Ok(None);
    }
    let already_canonical = existing_str("type").as_deref() == Some("artifact")
        && existing_str("provider").as_deref() == Some("paperclip");
    // The file may be gone since. That does not matter to other changes.
    if already_canonical && !fields.contains_key("metadata") {
        return Ok(None);
    }
    let metadata_value: Value = match fields.get("metadata") {
        Some(value) if !value.is_null() => value.clone(),
        Some(_) | None => {
            if fields.contains_key("metadata")
                && fields.get("metadata").is_some_and(Value::is_null)
                && !already_canonical
            {
                return Err(ApiError::validation(
                    "Attachment-backed artifact metadata is required",
                ));
            }
            match existing.and_then(|row| row.get("metadata").cloned()) {
                Some(value) if !is_create && already_canonical => value,
                _ => {
                    if is_create {
                        return Err(ApiError::validation("Invalid attachment artifact metadata"));
                    }
                    return Err(ApiError::validation(
                        "Attachment-backed artifact metadata is required",
                    ));
                }
            }
        }
    };
    let attachment_id = attachment_id_of(&metadata_value)?;
    let found = file_of_task(state, issue, attachment_id).await?;
    let Some(found) = found else {
        return Err(ApiError::validation(
            "Attachment artifact must reference an attachment on the same issue",
        ));
    };
    // Who names a file of a run without trust does not vouch for it.
    if is_low_trust_quarantined(found.source_trust.as_ref()) {
        let trust = found.source_trust.clone().unwrap_or(Value::Null);
        fields.insert("sourceTrust".to_owned(), trust);
    }
    fields.insert(
        "metadata".to_owned(),
        canonical_attachment_metadata(&found.shown(), attachment_id),
    );
    fields.insert(
        "externalId".to_owned(),
        Value::String(attachment_id.to_string()),
    );
    Ok(Some(attachment_id))
}

fn nonneg_int(value: &Value) -> Option<u64> {
    value.as_u64()
}

fn unwrap_diff_totals(payload: &Value) -> Option<Value> {
    let mut candidates: Vec<&Value> = Vec::new();
    if let Some(inner) = payload
        .get("prpEvent")
        .and_then(|event| event.get("payload"))
    {
        candidates.push(inner);
    }
    if payload.get("schema").and_then(Value::as_str) == Some("paperclip.prp.event.v1")
        && let Some(inner) = payload.get("payload")
    {
        candidates.push(inner);
    }
    candidates.push(payload);
    for candidate in candidates {
        if let Some(totals) = candidate.get("totals")
            && nonneg_int(totals.get("files").unwrap_or(&Value::Null)).is_some()
        {
            return Some(totals.clone());
        }
    }
    None
}

fn merge_diff_into_metadata(fields: &mut Map<String, Value>, totals: &Value) {
    let mut metadata = match fields.get("metadata") {
        Some(Value::Object(existing)) => existing.clone(),
        _ => Map::new(),
    };
    if let Some(files) = totals.get("files").and_then(nonneg_int) {
        metadata.insert("changedFiles".to_owned(), Value::Number(files.into()));
    }
    for key in ["additions", "deletions"] {
        if let Some(number) = totals.get(key).and_then(nonneg_int) {
            metadata.insert(key.to_owned(), Value::Number(number.into()));
        }
    }
    fields.insert("metadata".to_owned(), Value::Object(metadata));
}

fn parse_owner_repo(text: &str) -> Option<(String, String)> {
    let (owner, repo) = text.split_once('/')?;
    if repo.contains('/') {
        return None;
    }
    if valid_owner_repo_segment(owner) && valid_owner_repo_segment(repo) {
        Some((owner.to_owned(), repo.to_owned()))
    } else {
        None
    }
}

fn commit_reference_from(
    metadata: &Map<String, Value>,
    external_id: Option<&str>,
    url: Option<&str>,
) -> Option<(String, String, String)> {
    if let Some(url_text) = url
        && let Ok(parsed) = reqwest::Url::parse(url_text)
        && parsed.host_str() == Some("github.com")
    {
        let segments: Vec<&str> = parsed.path_segments()?.collect();
        if segments.len() == 4 && segments[2] == "commit" {
            let sha = segments[3];
            if (7..=40).contains(&sha.chars().count())
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
                && let Some((owner, repo)) =
                    parse_owner_repo(&format!("{}/{}", segments[0], segments[1]))
            {
                return Some((owner, repo, sha.to_owned()));
            }
        }
    }
    let repo_text = metadata
        .get("repo")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some((repo_part, sha)) = repo_text.split_once('@')
        && (7..=40).contains(&sha.chars().count())
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
        && let Some((owner, repo)) = parse_owner_repo(repo_part)
    {
        return Some((owner, repo, sha.to_owned()));
    }
    let (owner, repo) = parse_owner_repo(repo_text)?;
    let sha = metadata
        .get("sha")
        .and_then(Value::as_str)
        .or(external_id)?;
    if (7..=40).contains(&sha.chars().count()) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some((owner, repo, sha.to_owned()))
    } else {
        None
    }
}

/// POST-only enrichment (W2-05 step 4): saved run-diff totals
/// first; GitHub commit details once when no diff summary.
async fn enrich_post_diff(
    state: &AppState,
    issue: &Issue,
    fields: &mut Map<String, Value>,
    resolved_run: Option<Uuid>,
    actor: &Actor,
) -> Result<(), ApiError> {
    let Some(run_id) = resolved_run else {
        return Ok(());
    };
    let eff_type = fields
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if eff_type != "pull_request" && eff_type != "commit" {
        return Ok(());
    }
    let payloads = state
        .store
        .list_work_product_diff_payloads(issue.company_id, run_id)
        .await
        .map_err(|_| internal_error())?;
    for payload in &payloads {
        if let Some(totals) = unwrap_diff_totals(payload) {
            merge_diff_into_metadata(fields, &totals);
            return Ok(());
        }
    }
    if eff_type == "commit" {
        let metadata = match fields.get("metadata") {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        let external = fields
            .get("externalId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let url = fields.get("url").and_then(Value::as_str).map(str::to_owned);
        if let Some((owner, repo, sha)) =
            commit_reference_from(&metadata, external.as_deref(), url.as_deref())
            && let Some(payload) = state
                .skill_scan_shared
                .read_public_work_product_details(
                    issue.company_id,
                    &limiter_caller_id(actor),
                    &owner,
                    &repo,
                    "commit",
                    &sha,
                )
                .await
        {
            let mut totals = Map::new();
            if let Some(stats) = payload.get("stats") {
                for key in ["additions", "deletions"] {
                    if let Some(number) = stats.get(key).and_then(nonneg_int) {
                        totals.insert(key.to_owned(), Value::Number(number.into()));
                    }
                }
            }
            if let Some(files) = payload.get("files").and_then(Value::as_array) {
                totals.insert(
                    "changedFiles".to_owned(),
                    Value::Number((files.len() as u64).into()),
                );
            }
            if !totals.is_empty() {
                // Reuse the diff merge shape with files as count.
                let mut metadata = match fields.get("metadata") {
                    Some(Value::Object(existing)) => existing.clone(),
                    _ => Map::new(),
                };
                if let Some(value) = totals.get("additions") {
                    metadata.insert("additions".to_owned(), value.clone());
                }
                if let Some(value) = totals.get("deletions") {
                    metadata.insert("deletions".to_owned(), value.clone());
                }
                if let Some(value) = totals.get("changedFiles") {
                    metadata.insert("changedFiles".to_owned(), value.clone());
                }
                fields.insert("metadata".to_owned(), Value::Object(metadata));
            }
        }
    }
    Ok(())
}

fn markdown_media_accepted(content_type: &str, filename: Option<&str>) -> bool {
    let normalized = normalize_content_type(content_type);
    match normalized.as_str() {
        "text/markdown" | "text/x-markdown" | "application/markdown" | "application/x-markdown" => {
            true
        }
        "text/plain"
        | "application/octet-stream"
        | "binary/octet-stream"
        | "application/x-binary" => {
            let Some(filename) = filename else {
                return false;
            };
            let lower = filename.to_lowercase();
            lower.ends_with(".md") || lower.ends_with(".markdown")
        }
        _ => false,
    }
}

/// Load and validate the Markdown body for review
/// materialization (W2-05 step 5, corrected check order):
/// canonical shape 422 → metadata media 415 → attachment
/// scope 422 → DB media 415 → stored size 413 → streamed
/// size 413 → UTF-8 422 → disappeared object 404.
async fn load_review_body(
    state: &AppState,
    issue: &Issue,
    product: &Value,
) -> Result<String, ApiError> {
    let canonical = product.get("type").and_then(Value::as_str) == Some("artifact")
        && product.get("provider").and_then(Value::as_str) == Some("paperclip");
    let metadata = product.get("metadata").cloned().unwrap_or(Value::Null);
    let attachment_id = if canonical {
        match attachment_id_of(&metadata) {
            Ok(id) => id,
            Err(_) => {
                return Err(ApiError::validation(
                    "Work product is not an attachment-backed Paperclip artifact",
                ));
            }
        }
    } else {
        return Err(ApiError::validation(
            "Work product is not an attachment-backed Paperclip artifact",
        ));
    };
    let metadata_filename = metadata
        .get("originalFilename")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if !markdown_media_accepted(
        metadata
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        metadata_filename.as_deref(),
    ) {
        return Err(ApiError::unsupported_media_type(
            "Work product attachment is not Markdown",
        ));
    }
    let found = find_work_product_attachment(state, issue, attachment_id).await?;
    let Some(found) = found else {
        return Err(ApiError::validation(
            "Work product attachment must reference an attachment on the same issue",
        ));
    };
    let db_filename = found
        .get("originalFilename")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(metadata_filename);
    if !markdown_media_accepted(
        found
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        db_filename.as_deref(),
    ) {
        return Err(ApiError::unsupported_media_type(
            "Work product attachment is not Markdown",
        ));
    }
    if let Some(stored) = found.get("byteSize").and_then(nonneg_int)
        && stored > REVIEW_DOC_MAX_BYTES as u64
    {
        return Err(ApiError::payload_too_large(
            "Markdown attachment exceeds the review document size limit",
        ));
    }
    let bytes = load_markdown_attachment(state, issue, attachment_id, REVIEW_DOC_MAX_BYTES).await?;
    let Some(bytes) = bytes else {
        return Err(ApiError::not_found("Attachment content not found"));
    };
    if bytes.len() > REVIEW_DOC_MAX_BYTES {
        return Err(ApiError::payload_too_large(
            "Markdown attachment exceeds the review document size limit",
        ));
    }
    let text_bytes: &[u8] = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &bytes[3..]
    } else {
        &bytes
    };
    String::from_utf8(text_bytes.to_vec())
        .map_err(|_| ApiError::validation("Markdown attachment is not valid UTF-8"))
}

fn attachment_uploader(attachment: &Value) -> (Option<Uuid>, Option<String>) {
    let agent = attachment
        .get("createdByAgentId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok());
    let user = attachment
        .get("createdByUserId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (agent, user)
}

/// Best-effort review sync after a canonical POST/PATCH
/// commit (W2-05): every failure is logged sanitized and the
/// product write stands (explicit review is the retry path).
async fn best_effort_review(state: &AppState, actor: &Actor, issue: &Issue, product: &Value) {
    let canonical = product.get("type").and_then(Value::as_str) == Some("artifact")
        && product.get("provider").and_then(Value::as_str) == Some("paperclip");
    if !canonical {
        return;
    }
    match load_review_body(state, issue, product).await {
        Ok(body) => {
            let metadata = product.get("metadata").cloned().unwrap_or(Value::Null);
            let attachment_id = match attachment_id_of(&metadata) {
                Ok(id) => id,
                Err(_) => return,
            };
            let found = match find_work_product_attachment(state, issue, attachment_id).await {
                Ok(Some(found)) => found,
                _ => return,
            };
            let (uploader_agent, uploader_user) = attachment_uploader(&found);
            if let Err(err) = ensure_work_product_review_document(
                state,
                actor,
                issue,
                product,
                &body,
                uploader_agent,
                uploader_user.as_deref(),
            )
            .await
            {
                tracing::warn!(error = %err, "work product review materialization failed");
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "work product review materialization failed");
        }
    }
}

fn parse_github_pr_url(text: &str) -> Option<(String, String, i64)> {
    let parsed = reqwest::Url::parse(text).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if !matches!(parsed.host_str(), Some("github.com" | "www.github.com")) {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.collect();
    let core: Vec<&str> = segments
        .iter()
        .copied()
        .filter(|segment| !segment.is_empty())
        .collect();
    if core.len() != 4 || core[2] != "pull" {
        return None;
    }
    let number: i64 = core[3].parse().ok()?;
    if !(1..=9_007_199_254_740_991).contains(&number)
        || !core[3].bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let (owner, repo) = parse_owner_repo(&format!("{}/{}", core[0], core[1]))?;
    Some((owner, repo, number))
}

fn pull_request_reference(product: &Value) -> Option<(String, String, i64)> {
    if let Some(url) = product.get("url").and_then(Value::as_str)
        && let Some(reference) = parse_github_pr_url(url)
    {
        return Some(reference);
    }
    let metadata = product.get("metadata")?;
    if let Some(url) = metadata.get("url").and_then(Value::as_str)
        && let Some(reference) = parse_github_pr_url(url)
    {
        return Some(reference);
    }
    let repo_text = metadata
        .get("repo")
        .and_then(Value::as_str)
        .or_else(|| metadata.get("repository").and_then(Value::as_str))?;
    if let Some((repo_part, number_text)) = repo_text.split_once('#') {
        let (owner, repo) = parse_owner_repo(repo_part)?;
        let number: i64 = number_text.parse().ok()?;
        if (1..=9_007_199_254_740_991).contains(&number) {
            return Some((owner, repo, number));
        }
        return None;
    }
    let (owner, repo) = parse_owner_repo(repo_text)?;
    let number = {
        let value = metadata.get("number")?;
        value
            .as_u64()
            .and_then(|n| {
                if (1..=9_007_199_254_740_991).contains(&n) {
                    Some(n as i64)
                } else {
                    None
                }
            })
            .or_else(|| {
                metadata
                    .get("number")
                    .and_then(Value::as_str)
                    .and_then(|text| text.parse::<i64>().ok())
                    .filter(|n| *n >= 1)
            })?
    };
    Some((owner, repo, number))
}

fn overlay_pull_request_metadata(
    metadata: &mut Map<String, Value>,
    reference: Option<&(String, String, i64)>,
    payload: &Value,
) {
    let Some(obj) = payload.as_object() else {
        return;
    };
    let repo_valid = metadata
        .get("repo")
        .and_then(Value::as_str)
        .is_some_and(|text| parse_owner_repo(text).is_some());
    let number_valid = match metadata.get("number") {
        Some(value) => {
            value.as_u64().is_some_and(|n| n >= 1)
                || value.as_str().is_some_and(|text| {
                    text.bytes().all(|b| b.is_ascii_digit())
                        && text.parse::<i64>().is_ok_and(|n| n >= 1)
                })
        }
        None => false,
    };
    if let Some((owner, repo, number)) = reference {
        if !repo_valid {
            metadata.insert("repo".to_owned(), Value::String(format!("{owner}/{repo}")));
        }
        if !number_valid {
            metadata.insert("number".to_owned(), Value::Number((*number).into()));
        }
    }
    for (payload_key, ref_key) in [("base", "baseRef"), ("head", "headRef")] {
        if let Some(text) = obj
            .get(payload_key)
            .and_then(|value| value.get("ref"))
            .and_then(Value::as_str)
        {
            metadata.insert(ref_key.to_owned(), Value::String(text.to_owned()));
        }
    }
    for (payload_key, meta_key) in [
        ("additions", "additions"),
        ("deletions", "deletions"),
        ("changed_files", "changedFiles"),
    ] {
        if let Some(number) = obj.get(payload_key).and_then(nonneg_int) {
            metadata.insert(meta_key.to_owned(), Value::Number(number.into()));
        }
    }
    let merged = obj.get("merged").and_then(Value::as_bool) == Some(true)
        || obj.get("merged_at").is_some_and(|value| !value.is_null());
    let state_text = obj.get("state").and_then(Value::as_str).unwrap_or_default();
    let derived = if merged {
        "merged"
    } else if state_text == "closed" {
        "closed"
    } else if state_text == "draft" || obj.get("draft").and_then(Value::as_bool) == Some(true) {
        "draft"
    } else {
        "open"
    };
    metadata.insert("state".to_owned(), Value::String(derived.to_owned()));
    metadata.insert(
        "draft".to_owned(),
        Value::Bool(
            state_text == "draft" || obj.get("draft").and_then(Value::as_bool) == Some(true),
        ),
    );
}

#[derive(Deserialize)]
struct PullRequestQuery {
    #[serde(rename = "issueIds")]
    issue_ids: String,
}

fn parse_issue_ids(text: &str) -> Result<Vec<Uuid>, ApiError> {
    let invalid =
        || ApiError::bad_request("issueIds must contain one to 100 comma-separated UUIDs");
    if text.is_empty() || text.chars().count() > 3699 {
        return Err(invalid());
    }
    let parts: Vec<&str> = text.split(',').collect();
    if parts.is_empty() || parts.len() > 100 {
        return Err(invalid());
    }
    let mut seen: HashSet<Uuid> = HashSet::new();
    let mut out: Vec<Uuid> = Vec::new();
    for part in parts {
        if part.len() != 36 {
            return Err(invalid());
        }
        let parsed = Uuid::parse_str(part).map_err(|_| invalid())?;
        if seen.insert(parsed) {
            out.push(parsed);
        }
    }
    Ok(out)
}

/// `GET /api/companies/{cid}/issues/pull-request-work-products`
async fn pull_request_batch(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let concealed = || ApiError::not_found("resource not found");
    let company_id = Uuid::parse_str(&cid).map_err(|_| concealed())?;
    state
        .store
        .get_company(company_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => concealed(),
            _ => internal_error(),
        })?;
    if !actor.can_access_company(company_id) {
        return Err(concealed());
    }
    let query = Query::<PullRequestQuery>::try_from_uri(&uri).map_err(|_| {
        ApiError::bad_request("issueIds must contain one to 100 comma-separated UUIDs")
    })?;
    let wanted = parse_issue_ids(&query.0.issue_ids)?;
    let mut readable: Vec<(Uuid, Exposure)> = Vec::new();
    for issue_id in &wanted {
        let issue = match state.store.get_issue(*issue_id).await {
            Ok(issue) => issue,
            Err(StoreError::NotFound(_)) => continue,
            Err(_) => return Err(internal_error()),
        };
        if issue.company_id != company_id {
            continue;
        }
        match work_product_read_exposure(&state, &actor, &issue).await {
            Ok(exposure) => readable.push((*issue_id, exposure)),
            Err(err) if err.status() == StatusCode::INTERNAL_SERVER_ERROR => return Err(err),
            Err(_) => continue,
        }
    }
    let kept_ids: Vec<Uuid> = readable.iter().map(|(id, _)| *id).collect();
    let by_issue = state
        .store
        .list_issue_pull_requests(company_id, &kept_ids)
        .await
        .map_err(|_| internal_error())?;
    let exposure_by_id: BTreeMap<Uuid, Exposure> = readable
        .iter()
        .map(|(id, exposure)| (*id, *exposure))
        .collect();
    let mut map = Map::new();
    for (id, _exposure) in &readable {
        let rows = by_issue.get(id).cloned().unwrap_or_default();
        let exposure = exposure_by_id.get(id).copied().unwrap_or(Exposure::Redact);
        let mut products = mask_products(rows, exposure);
        redact_product_references(&state, &actor, company_id, &mut products).await?;
        map.insert(id.to_string(), Value::Array(products));
    }
    Ok(json_no_store(
        serde_json::json!({ "workProductsByIssueId": Value::Object(map) }),
    ))
}

fn refresh_requested(uri: &Uri) -> bool {
    uri.query()
        .map(|query| {
            query
                .split('&')
                .any(|pair| pair == "refreshPullRequests=true")
        })
        .unwrap_or(false)
}

/// `GET /api/issues/{id}/work-products`: stored list with
/// runtime reconciliation; opt-in PR refresh overlays live
/// GitHub state onto the response only (never persisted).
async fn list_work_products(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue = resolve_issue_ref(&state, &id).await?;
    let exposure = work_product_read_exposure(&state, &actor, &issue).await?;
    let mut products = read_work_products(&state, &actor, &issue, exposure).await?;
    if refresh_requested(&uri) {
        let mut cache: std::collections::HashMap<(String, String, i64), Option<Value>> =
            std::collections::HashMap::new();
        let mut attempted: HashSet<(String, String, i64)> = HashSet::new();
        for product in products.iter_mut() {
            if product.get("type").and_then(Value::as_str) != Some("pull_request") {
                continue;
            }
            if is_low_trust_quarantined(product.get("sourceTrust")) {
                continue;
            }
            let Some((owner, repo, number)) = pull_request_reference(product) else {
                continue;
            };
            let key = (owner.to_lowercase(), repo.to_lowercase(), number);
            let payload = if let Some(cached) = cache.get(&key) {
                cached.clone()
            } else {
                if attempted.len() >= 10 {
                    continue;
                }
                attempted.insert(key.clone());
                let fetched = state
                    .skill_scan_shared
                    .read_public_work_product_details(
                        issue.company_id,
                        &limiter_caller_id(&actor),
                        &owner,
                        &repo,
                        "pull_request",
                        &number.to_string(),
                    )
                    .await;
                cache.insert(key, fetched.clone());
                fetched
            };
            let Some(payload) = payload else {
                continue;
            };
            let mut metadata = match product.get("metadata") {
                Some(Value::Object(map)) => map.clone(),
                _ => Map::new(),
            };
            overlay_pull_request_metadata(&mut metadata, Some(&(owner, repo, number)), &payload);
            if let Some(obj) = product.as_object_mut() {
                obj.insert("metadata".to_owned(), Value::Object(metadata));
            }
            *product = redact_value(product);
        }
    }
    Ok(status_json(StatusCode::OK, Value::Array(products)))
}

/// Resolve a PATCH/DELETE/review target product plus its
/// parent issue, concealing every mismatch as 404
/// `Work product not found`.
async fn resolve_product_parent(
    state: &AppState,
    product_ref: &str,
) -> Result<(Value, Issue), ApiError> {
    let product_id = Uuid::parse_str(product_ref.trim()).map_err(|_| work_product_not_found())?;
    let product = state
        .store
        .get_issue_work_product(product_id)
        .await
        .map_err(|_| internal_error())?
        .ok_or_else(work_product_not_found)?;
    let issue_id = product
        .get("issueId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(work_product_not_found)?;
    let issue = state
        .store
        .get_issue(issue_id)
        .await
        .map_err(|_| work_product_not_found())?;
    let company_matches = product.get("companyId").and_then(Value::as_str)
        == Some(issue.company_id.to_string().as_str());
    if !company_matches {
        return Err(work_product_not_found());
    }
    Ok((product, issue))
}

/// Shared write gates after concealment (W2-05): company
/// write authority, assignee gate, status-only recovery
/// guard, then server trust resolution.
pub(crate) async fn write_gates(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<WriteTrust, ApiError> {
    actor.require_company(issue.company_id)?;
    require_write_access(actor, issue)?;
    crate::services::task_watchdogs::may_speak(state, actor, issue).await?;
    status_only_guard(state, actor).await?;
    resolve_document_write_source_trust(&state.store, &trust_ctx(issue), actor)
        .await
        .map_err(map_trust_deny)
}

/// Conceal quarantined products from redacted readers on
/// write paths (W2-05).
async fn conceal_quarantined_for_redacted(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    product: &Value,
) -> Result<(), ApiError> {
    let exposure = reader_exposure(&state.store, actor, &trust_ctx(issue))
        .await
        .map_err(map_trust_deny)?;
    if exposure == Exposure::Redact && is_low_trust_quarantined(product.get("sourceTrust")) {
        return Err(work_product_not_found());
    }
    Ok(())
}

/// `POST /api/issues/{id}/work-products`
async fn create_work_product(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue = resolve_issue_ref(&state, &id).await?;
    if !issue_visible(&state, &actor, &issue).await? {
        return Err(issue_not_found());
    }
    let write_trust = write_gates(&state, &actor, &issue).await?;
    let Json(body) = body.map_err(map_json_rejection)?;
    let parsed = parse_product_payload(&body, true)?;
    let mut fields = parsed.fields;
    require_readable_placement(&state, &actor, &issue, &fields).await?;
    let effective_run =
        resolve_created_run(&state, &actor, &issue, &write_trust, &parsed.body_run, true).await?;
    if let Some(set_run) = effective_run {
        fields.insert(
            "createdByRunId".to_owned(),
            set_run
                .map(|v| Value::String(v.to_string()))
                .unwrap_or(Value::Null),
        );
    }
    fields.insert(
        "sourceTrust".to_owned(),
        write_trust.source_trust.clone().unwrap_or(Value::Null),
    );
    canonicalize_attachment(&state, &issue, &mut fields, None, true).await?;
    enrich_post_diff(
        &state,
        &issue,
        &mut fields,
        write_trust.created_by_run_id,
        &actor,
    )
    .await?;
    let (actor_type, actor_id) = actor_kind_id(&actor);
    let product = state
        .store
        .write_issue_work_product(
            &issue,
            None,
            None,
            &fields,
            &actor_type,
            &actor_id,
            write_trust.created_by_run_id,
        )
        .await
        .map_err(map_write_error)?
        .ok_or_else(invalid_payload)?;
    best_effort_review(&state, &actor, &issue, &product).await;
    product_response(&state, &actor, &issue, StatusCode::CREATED, &product).await
}

/// `PATCH /api/work-products/{id}`
async fn patch_work_product(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let (existing, issue) = resolve_product_parent(&state, &id).await?;
    if !issue_visible(&state, &actor, &issue).await? {
        return Err(work_product_not_found());
    }
    let write_trust = write_gates(&state, &actor, &issue).await?;
    conceal_quarantined_for_redacted(&state, &actor, &issue, &existing).await?;
    let Json(body) = body.map_err(map_json_rejection)?;
    let parsed = parse_product_payload(&body, false)?;
    let mut fields = parsed.fields;
    // A caller who was shown no project or workspace and sends that back
    // is not clearing the one they cannot see.
    let mut shown = [existing.clone()];
    redact_product_references(&state, &actor, issue.company_id, &mut shown).await?;
    for key in ["projectId", "executionWorkspaceId"] {
        let hidden = existing[key].is_string() && shown[0][key].is_null();
        if hidden && fields.get(key).is_some_and(Value::is_null) {
            fields.remove(key);
        }
    }
    require_readable_placement(&state, &actor, &issue, &fields).await?;
    let effective_run = resolve_created_run(
        &state,
        &actor,
        &issue,
        &write_trust,
        &parsed.body_run,
        false,
    )
    .await?;
    if let Some(set_run) = effective_run {
        fields.insert(
            "createdByRunId".to_owned(),
            set_run
                .map(|v| Value::String(v.to_string()))
                .unwrap_or(Value::Null),
        );
    }
    // Non-low-trust PATCH preserves a prior stamp.
    let existing_trust = existing.get("sourceTrust").cloned().unwrap_or(Value::Null);
    let effective_trust =
        if !existing_trust.is_null() && !is_low_trust_quarantined(Some(&existing_trust)) {
            existing_trust.clone()
        } else {
            // Who changes something else does not vouch for it.
            let trust = write_trust.source_trust.clone();
            trust.unwrap_or_else(|| existing_trust.clone())
        };
    fields.insert("sourceTrust".to_owned(), effective_trust.clone());
    canonicalize_attachment(&state, &issue, &mut fields, Some(&existing), false).await?;
    let touched_review = {
        let keys = ["type", "provider", "metadata", "title", "createdByRunId"];
        keys.iter().any(|key| fields.contains_key(*key)) || effective_trust != existing_trust
    };
    let (actor_type, actor_id) = actor_kind_id(&actor);
    let product = state
        .store
        .write_issue_work_product(
            &issue,
            Uuid::parse_str(id.trim()).ok(),
            Some(&existing),
            &fields,
            &actor_type,
            &actor_id,
            write_trust.created_by_run_id,
        )
        .await
        .map_err(map_write_error)?
        .ok_or_else(work_product_not_found)?;
    if touched_review {
        best_effort_review(&state, &actor, &issue, &product).await;
    }
    product_response(&state, &actor, &issue, StatusCode::OK, &product).await
}

/// `DELETE /api/work-products/{id}`
async fn delete_work_product(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let (existing, issue) = resolve_product_parent(&state, &id).await?;
    if !issue_visible(&state, &actor, &issue).await? {
        return Err(work_product_not_found());
    }
    let write_trust = write_gates(&state, &actor, &issue).await?;
    conceal_quarantined_for_redacted(&state, &actor, &issue, &existing).await?;
    let (actor_type, actor_id) = actor_kind_id(&actor);
    let removed = state
        .store
        .delete_issue_work_product(
            &issue,
            Uuid::parse_str(id.trim()).map_err(|_| work_product_not_found())?,
            &actor_type,
            &actor_id,
            write_trust.created_by_run_id,
        )
        .await
        .map_err(map_write_error)?
        .ok_or_else(work_product_not_found)?;
    product_response(&state, &actor, &issue, StatusCode::OK, &removed).await
}

/// `POST /api/issues/{id}/work-products/{workProductId}/review-document`
async fn review_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, work_product_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue = resolve_issue_ref(&state, &id).await?;
    if !issue_visible(&state, &actor, &issue).await? {
        return Err(issue_not_found());
    }
    let _write_trust = write_gates(&state, &actor, &issue).await?;
    let _ = _write_trust;
    let product_id =
        Uuid::parse_str(work_product_id.trim()).map_err(|_| work_product_not_found())?;
    let product = state
        .store
        .get_issue_work_product(product_id)
        .await
        .map_err(|_| internal_error())?
        .ok_or_else(work_product_not_found)?;
    let same_issue =
        product.get("issueId").and_then(Value::as_str) == Some(issue.id.to_string().as_str());
    let same_company = product.get("companyId").and_then(Value::as_str)
        == Some(issue.company_id.to_string().as_str());
    if !same_issue || !same_company {
        return Err(work_product_not_found());
    }
    conceal_quarantined_for_redacted(&state, &actor, &issue, &product).await?;
    let body = load_review_body(&state, &issue, &product).await?;
    let metadata = product.get("metadata").cloned().unwrap_or(Value::Null);
    let attachment_id = attachment_id_of(&metadata).map_err(|_| {
        ApiError::validation("Work product is not an attachment-backed Paperclip artifact")
    })?;
    let found = find_work_product_attachment(&state, &issue, attachment_id).await?;
    let Some(found) = found else {
        return Err(ApiError::validation(
            "Work product attachment must reference an attachment on the same issue",
        ));
    };
    let (uploader_agent, uploader_user) = attachment_uploader(&found);
    let exposure = reader_exposure(&state.store, &actor, &trust_ctx(&issue))
        .await
        .map_err(map_trust_deny)?;
    let (is_create, document) = ensure_work_product_review_document(
        &state,
        &actor,
        &issue,
        &product,
        &body,
        uploader_agent,
        uploader_user.as_deref(),
    )
    .await?;
    let value = if exposure == Exposure::Redact {
        redact_value(&document)
    } else {
        document
    };
    Ok(status_json(
        if is_create {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        value,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::{ConnectInfo, OriginalUri};
    use axum::http::{HeaderMap, Method, Request};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-work-products-test-{}-{}",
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

    fn agent_run_actor(agent_id: Uuid, cid: Uuid, run_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: Some(run_id),
            relayed_human_user_id: None,
        }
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

    async fn seed_issue_assigned(
        state: &AppState,
        cid: Uuid,
        title: &str,
        assignee: Option<Uuid>,
        at: &str,
    ) -> Uuid {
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
            "UPDATE issues SET created_at = ?, updated_at = ?, visibility = 'open' WHERE id = ?",
            vec![at.to_owned(), at.to_owned(), issue.id.to_string()],
        )
        .await;
        issue.id
    }

    async fn mark_conversation_for_test(
        state: &AppState,
        issue_id: Uuid,
        agent_id: Uuid,
        user_id: &str,
    ) {
        sql_exec(
            state,
            "UPDATE issues SET conversation_agent_id = ?, conversation_user_id = ? WHERE id = ?",
            vec![
                agent_id.to_string(),
                user_id.to_owned(),
                issue_id.to_string(),
            ],
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_product_row(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        product_type: &str,
        title: &str,
        is_primary: bool,
        metadata: Option<&str>,
        source_trust: Option<&str>,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO issue_work_products \
                 (id, company_id, issue_id, type, provider, title, status, review_state, is_primary, health_status, metadata, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'github', ?, 'active', 'none', ?, 'unknown', ?, ?, ?, ?)",
            vec![
                id.to_string(),
                cid.to_string(),
                issue_id.to_string(),
                product_type.to_owned(),
                title.to_owned(),
                if is_primary { "1".to_owned() } else { "0".to_owned() },
                metadata.map(str::to_owned).unwrap_or_default(),
                source_trust.map(str::to_owned).unwrap_or_default(),
                at.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
        // NULLs for absent JSON columns.
        if metadata.is_none() {
            sql_exec(
                state,
                "UPDATE issue_work_products SET metadata = NULL WHERE id = ?",
                vec![id.to_string()],
            )
            .await;
        }
        if source_trust.is_none() {
            sql_exec(
                state,
                "UPDATE issue_work_products SET source_trust = NULL WHERE id = ?",
                vec![id.to_string()],
            )
            .await;
        }
        id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_run_row(
        state: &AppState,
        cid: Uuid,
        agent_id: Uuid,
        snapshot: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, scope_kind, issue_id, status, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'company', NULL, 'succeeded', ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(agent_id.to_string());
        query = query.bind(snapshot.map(str::to_owned));
        query.execute(state.store.pool()).await.expect("run");
        id
    }

    async fn decode(result: Result<Response, ApiError>) -> (StatusCode, HeaderMap, Value, String) {
        let response = match result {
            Ok(resp) => resp,
            Err(err) => err.into_response(),
        };
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, headers, value, text)
    }

    fn uri_for(target: &str) -> OriginalUri {
        OriginalUri(target.parse::<Uri>().expect("uri"))
    }

    async fn call_list(
        state: &AppState,
        actor: Actor,
        id: &str,
        query: &str,
    ) -> (StatusCode, HeaderMap, Value, String) {
        let target = format!("/api/issues/{id}/work-products{query}");
        decode(
            list_work_products(
                State(state.clone()),
                actor,
                Path(id.to_owned()),
                uri_for(&target),
            )
            .await,
        )
        .await
    }

    async fn call_batch(
        state: &AppState,
        actor: Actor,
        cid: &str,
        query: &str,
    ) -> (StatusCode, HeaderMap, Value, String) {
        let target = format!("/api/companies/{cid}/issues/pull-request-work-products{query}");
        decode(
            pull_request_batch(
                State(state.clone()),
                actor,
                Path(cid.to_owned()),
                uri_for(&target),
            )
            .await,
        )
        .await
    }

    async fn call_create(
        state: &AppState,
        actor: Actor,
        id: &str,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value, String) {
        decode(
            create_work_product(
                State(state.clone()),
                actor,
                Path(id.to_owned()),
                Ok(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_patch(
        state: &AppState,
        actor: Actor,
        product_id: &str,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value, String) {
        decode(
            patch_work_product(
                State(state.clone()),
                actor,
                Path(product_id.to_owned()),
                Ok(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_delete(
        state: &AppState,
        actor: Actor,
        product_id: &str,
    ) -> (StatusCode, HeaderMap, Value, String) {
        decode(delete_work_product(State(state.clone()), actor, Path(product_id.to_owned())).await)
            .await
    }

    async fn call_review(
        state: &AppState,
        actor: Actor,
        issue_id: &str,
        product_id: &str,
    ) -> (StatusCode, HeaderMap, Value, String) {
        decode(
            review_document(
                State(state.clone()),
                actor,
                Path((issue_id.to_owned(), product_id.to_owned())),
            )
            .await,
        )
        .await
    }

    async fn product_count(state: &AppState) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM issue_work_products")
            .fetch_one(state.store.pool())
            .await
            .expect("count")
    }

    async fn activity_count(state: &AppState) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM activity_log")
            .fetch_one(state.store.pool())
            .await
            .expect("count")
    }

    #[tokio::test]
    async fn pull_request_batch_preserves_readable_empty_issues() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let (_user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (user_b, _actor_b) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let base = "2026-01-01T00:00:00.000Z";

        let empty_issue = seed_issue_assigned(&state, cid, "Empty", Some(agent), base).await;
        let task = seed_issue_assigned(&state, cid, "Task", Some(agent), base).await;
        let foreign_issue = seed_issue_assigned(&state, other_cid, "Foreign", None, base).await;
        let hidden = seed_issue_assigned(&state, cid, "Hidden", None, base).await;
        sql_exec(
            &state,
            "UPDATE issues SET visibility = 'private', created_by_user_id = ?, assignee_user_id = ? WHERE id = ?",
            vec![
                user_b.to_string(),
                user_b.to_string(),
                hidden.to_string(),
            ],
        )
        .await;

        let pr_secondary = seed_product_row(
            &state,
            cid,
            task,
            "pull_request",
            "PR secondary",
            false,
            None,
            None,
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        let pr_primary = seed_product_row(
            &state,
            cid,
            task,
            "pull_request",
            "PR primary",
            true,
            None,
            None,
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        seed_product_row(
            &state, cid, task, "artifact", "Not a PR", true, None, None, base,
        )
        .await;

        let query =
            format!("?issueIds={empty_issue},{task},{foreign_issue},{hidden},{empty_issue},{task}");
        let (status, headers, body, _) =
            call_batch(&state, actor_a, &cid.to_string(), &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let map = body["workProductsByIssueId"].as_object().expect("map");
        assert_eq!(map.len(), 2, "{body}");
        assert!(map.contains_key(&empty_issue.to_string()), "{body}");
        assert_eq!(map[&empty_issue.to_string()], serde_json::json!([]));
        let rows = map[&task.to_string()].as_array().expect("rows");
        assert_eq!(rows.len(), 2, "{body}");
        assert_eq!(rows[0]["id"], pr_primary.to_string());
        assert_eq!(rows[0]["isPrimary"], true);
        assert_eq!(rows[1]["id"], pr_secondary.to_string());
        assert!(!body.to_string().contains(&foreign_issue.to_string()));
        assert!(!body.to_string().contains(&hidden.to_string()));
    }

    #[tokio::test]
    async fn work_products_apply_rights_on_every_route() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (user_b, actor_b) = seeded_board_actor(&state, cid).await;
        let admin = seeded_admin_actor(&state).await;
        let agent = seed_agent(&state, cid, "assignee").await;
        let other_agent = seed_agent(&state, cid, "other").await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue = seed_issue_assigned(&state, cid, "Task", Some(agent), base).await;
        let chat = seed_issue_assigned(&state, cid, "Chat", Some(agent), base).await;
        mark_conversation_for_test(&state, chat, agent, &user_a.to_string()).await;

        let valid_body =
            serde_json::json!({"type": "artifact", "provider": "example", "title": "Report"});

        let (status, _, body, _) = call_list(&state, Actor::None, &issue.to_string(), "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let (status, _, body, _) = call_list(
            &state,
            agent_actor(foreign_agent, other_cid),
            &issue.to_string(),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");

        let (status, _, body, _) =
            call_create(&state, Actor::None, &issue.to_string(), valid_body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        // The same answer for a task that does not exist.
        let nowhere = Uuid::now_v7().to_string();
        let (status, _, body, _) = call_list(&state, Actor::None, &nowhere, "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, _, body, _) =
            call_create(&state, Actor::None, &nowhere, valid_body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        let (status, _, body, _) = call_create(
            &state,
            agent_actor(foreign_agent, other_cid),
            &issue.to_string(),
            valid_body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let before = product_count(&state).await;
        let (status, _, body, _) = call_create(
            &state,
            agent_actor(other_agent, cid),
            &issue.to_string(),
            valid_body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "agent is not the assignee of this issue");

        let viewer = viewer_actor(user_b, cid);
        let (status, _, body, _) = call_create(
            &state,
            viewer.clone(),
            &issue.to_string(),
            valid_body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
        assert_eq!(product_count(&state).await, before);

        let (status, _, body, _) = call_list(&state, viewer, &issue.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, _, created, _) = call_create(
            &state,
            actor_a.clone(),
            &issue.to_string(),
            valid_body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let product_id = created["id"].as_str().expect("id").to_owned();

        let (status, _, body, _) = call_create(
            &state,
            admin.clone(),
            &issue.to_string(),
            valid_body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, _, body, _) = call_create(
            &state,
            local_board_actor(),
            &issue.to_string(),
            valid_body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // Someone else's chat conceals on reads and writes.
        let (status, _, body, _) = call_list(&state, actor_b.clone(), &chat.to_string(), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");
        let (status, _, body, _) = call_list(&state, actor_a.clone(), &chat.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let before = product_count(&state).await;
        let (status, _, body, _) = call_patch(
            &state,
            actor_b,
            &product_id,
            serde_json::json!({"title": "Hijack"}),
        )
        .await;
        // Board member on a readable open issue may patch;
        // cross-chat concealment is covered by the chat list.
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(product_count(&state).await, before);

        let (status, _, body, _) =
            call_delete(&state, agent_actor(other_agent, cid), &product_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "agent is not the assignee of this issue");
    }

    #[tokio::test]
    async fn work_product_payload_and_scope_checks() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let (_user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue = seed_issue_assigned(&state, cid, "Task", Some(agent), base).await;

        let foreign_project = state
            .store
            .create_project(other_cid, None, "Foreign project", None)
            .await
            .expect("project")
            .id;
        let project = state
            .store
            .create_project(cid, None, "Own project", None)
            .await
            .expect("project")
            .id;

        let cases: Vec<(Value, &str)> = vec![
            (
                serde_json::json!({"type": "bogus", "provider": "x", "title": "T"}),
                "Invalid work product payload",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x"}),
                "Invalid work product payload",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "status": "open"}),
                "Invalid work product payload",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "url": "ftp://host/x"}),
                "Invalid work product payload",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "url": "https://user:pass@host/x"}),
                "Invalid work product payload",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "projectId": foreign_project.to_string()}),
                "projectId must identify a project in this company",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "executionWorkspaceId": Uuid::new_v4().to_string()}),
                "executionWorkspaceId must identify an execution workspace in this company. Project workspace IDs are not execution workspace IDs. Omit this field when no execution workspace is available.",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "runtimeServiceId": Uuid::new_v4().to_string()}),
                "runtimeServiceId must identify a runtime service for this issue or execution workspace",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "metadata": {"resourceRef": {"kind": "bogus"}}}),
                "Invalid work product payload",
            ),
            (
                serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "isPrimary": "yes"}),
                "Invalid work product payload",
            ),
        ];
        for (body, expected_error) in &cases {
            let (status, _, value, _) =
                call_create(&state, actor_a.clone(), &issue.to_string(), body.clone()).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{body} -> {value}"
            );
            assert_eq!(value["error"], *expected_error, "{body}");
        }
        assert_eq!(product_count(&state).await, 0);

        // Own project passes scope validation.
        let (status, _, value, _) = call_create(
            &state,
            actor_a.clone(),
            &issue.to_string(),
            serde_json::json!({"type": "artifact", "provider": "x", "title": "T", "projectId": project.to_string()}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{value}");

        // Runtime service bound to another issue rejects.
        let other_issue = seed_issue_assigned(&state, cid, "Other", Some(agent), base).await;
        let service_id = Uuid::new_v4();
        sql_exec(
            &state,
            "INSERT INTO workspace_runtime_services (id, company_id, issue_id, scope_type, service_name, status, lifecycle, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', 'svc', 'running', 'running', ?, ?)",
            vec![
                service_id.to_string(),
                cid.to_string(),
                other_issue.to_string(),
                base.to_owned(),
                base.to_owned(),
            ],
        )
        .await;
        let (status, _, value, _) = call_create(
            &state,
            actor_a.clone(),
            &issue.to_string(),
            serde_json::json!({"type": "runtime_service", "provider": "x", "title": "Svc", "runtimeServiceId": service_id.to_string()}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert_eq!(
            value["error"],
            "runtimeServiceId must identify a runtime service for this issue or execution workspace"
        );

        // Malformed product id on PATCH/DELETE conceals.
        let (status, _, value, _) = call_patch(
            &state,
            actor_a.clone(),
            "not-a-uuid",
            serde_json::json!({"title": "X"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
        assert_eq!(value["error"], "Work product not found");

        // Batch id validation.
        for query in [
            "?issueIds=".to_owned(),
            format!("?issueIds={}", "x,".repeat(101)),
            "?issueIds=not-a-uuid".to_owned(),
            format!("?issueIds={}%20,{}", Uuid::new_v4(), Uuid::new_v4()),
            format!("?issueIds={}&issueIds={}", Uuid::new_v4(), Uuid::new_v4()),
            "?other=1".to_owned(),
        ] {
            let (status, _, value, _) =
                call_batch(&state, actor_a.clone(), &cid.to_string(), &query).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {value}");
            assert_eq!(
                value["error"], "issueIds must contain one to 100 comma-separated UUIDs",
                "{query}"
            );
        }

        // Malformed JSON through the router is a 400.
        let app = crate::app(state.clone());
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(format!("/api/issues/{issue}/work-products"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from("{not json"))
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(11)));
        let response = app.clone().oneshot(req).await.expect("oneshot");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("bytes");
        assert!(String::from_utf8_lossy(&bytes).contains("Invalid JSON body"));
    }

    #[tokio::test]
    async fn primary_remains_unique_across_retries_and_type_changes() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue =
            seed_issue_assigned(&state, cid, "Task", Some(agent), "2026-01-01T00:00:00.000Z").await;
        let issue_text = issue.to_string();

        let (status, _, p1, _) = call_create(
            &state, actor_a.clone(), &issue_text,
            serde_json::json!({"type": "pull_request", "provider": "github", "title": "PR one", "isPrimary": true}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{p1}");
        let p1_id = p1["id"].as_str().expect("id").to_owned();
        let p1_created = p1["createdAt"].clone();

        let (status, _, p2, _) = call_create(
            &state, actor_a.clone(), &issue_text,
            serde_json::json!({"type": "pull_request", "provider": "github", "title": "PR two", "isPrimary": true}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{p2}");
        let p2_id = p2["id"].as_str().expect("id").to_owned();

        let (status, _, list, _) = call_list(&state, actor_a.clone(), &issue_text, "").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let rows = list.as_array().expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], p2_id);
        assert_eq!(rows[0]["isPrimary"], true);
        assert_eq!(rows[1]["id"], p1_id);
        assert_eq!(rows[1]["isPrimary"], false);

        // Repeated PATCH keeps primary + creation fields.
        let (status, _, patched, _) = call_patch(
            &state,
            actor_a.clone(),
            &p2_id,
            serde_json::json!({"isPrimary": true, "title": "PR two renamed"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["id"], p2_id);
        assert_eq!(patched["isPrimary"], true);

        // Commit primary is a separate group.
        let (status, _, c1, _) = call_create(
            &state, actor_a.clone(), &issue_text,
            serde_json::json!({"type": "commit", "provider": "github", "title": "Commit one", "isPrimary": true}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{c1}");
        let c1_id = c1["id"].as_str().expect("id").to_owned();

        // Type change with inherited primary demotes in the
        // destination group only.
        let (status, _, moved, _) = call_patch(
            &state,
            actor_a.clone(),
            &p2_id,
            serde_json::json!({"type": "commit"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{moved}");
        assert_eq!(moved["type"], "commit");
        assert_eq!(moved["isPrimary"], true);
        assert_eq!(moved["createdAt"], p2["createdAt"]);

        let (status, _, list, _) = call_list(&state, actor_a.clone(), &issue_text, "").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let rows = list.as_array().expect("rows");
        let primaries: Vec<&Value> = rows.iter().filter(|row| row["isPrimary"] == true).collect();
        assert_eq!(primaries.len(), 1, "{list}");
        assert_eq!(primaries[0]["id"], p2_id);
        let c1_row = rows.iter().find(|row| row["id"] == c1_id).expect("c1");
        assert_eq!(c1_row["isPrimary"], false);
        let p1_row = rows.iter().find(|row| row["id"] == p1_id).expect("p1");
        assert_eq!(p1_row["createdAt"], p1_created);

        let (status, _, removed, _) = call_delete(&state, actor_a.clone(), &p2_id).await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert_eq!(removed["id"], p2_id);
        let (status, _, body, _) = call_delete(&state, actor_a.clone(), &p2_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Work product not found");
        let _ = user_a;
    }

    #[tokio::test]
    async fn run_provenance_and_quarantine_are_server_owned() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue = seed_issue_assigned(&state, cid, "Task", Some(agent), base).await;
        let issue_text = issue.to_string();
        let good_run = seed_run_row(&state, cid, agent, None).await;
        let foreign_run = seed_run_row(&state, other_cid, foreign_agent, None).await;
        let status_only_run = seed_run_row(
            &state,
            cid,
            agent,
            Some(r#"{"recoveryIntent":"status_only","allowDeliverableWork":false,"allowDocumentUpdates":false,"resumeRequiresNormalModel":true}"#),
        )
        .await;

        let body = |extra: Value| {
            let mut value =
                serde_json::json!({"type": "artifact", "provider": "example", "title": "Report"});
            if let Some(extra) = extra.as_object() {
                for (key, val) in extra {
                    value[key] = val.clone();
                }
            }
            value
        };

        // Forged trust is ignored; board valid run is stored.
        let (status, _, created, _) = call_create(
            &state,
            actor_a.clone(),
            &issue_text,
            body(serde_json::json!({
                "sourceTrust": {"preset": "low_trust_review", "disposition": "quarantined"},
                "createdByRunId": good_run.to_string(),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["createdByRunId"], good_run.to_string());
        assert_eq!(created["sourceTrust"], Value::Null);

        // Foreign board run refuses with no row.
        let before = product_count(&state).await;
        let activities_before = activity_count(&state).await;
        let (status, _, value, _) = call_create(
            &state,
            actor_a.clone(),
            &issue_text,
            body(serde_json::json!({"createdByRunId": foreign_run.to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
        assert_eq!(
            value["error"],
            "createdByRunId is not valid for this company"
        );
        assert_eq!(product_count(&state).await, before);
        assert_eq!(activity_count(&state).await, activities_before);

        // Agent token run: mismatched body run refuses.
        let (status, _, value, _) = call_create(
            &state,
            agent_run_actor(agent, cid, good_run),
            &issue_text,
            body(serde_json::json!({"createdByRunId": Uuid::new_v4().to_string()})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
        assert_eq!(
            value["error"],
            "createdByRunId must match the authenticated agent run"
        );

        // Agent omitted run uses the verified token run.
        let (status, _, created, _) = call_create(
            &state,
            agent_run_actor(agent, cid, good_run),
            &issue_text,
            body(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["createdByRunId"], good_run.to_string());

        // Status-only recovery run refuses writes.
        let (status, _, value, _) = call_create(
            &state,
            agent_run_actor(agent, cid, status_only_run),
            &issue_text,
            body(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
        assert_eq!(
            value["error"],
            "Status-only recovery runs cannot update issue documents, plans, or deliverable artifacts"
        );
        assert_eq!(product_count(&state).await, before + 1);

        // Quarantined rows: board reads raw, standard agent
        // (redacted exposure) cannot see them. caller A owns
        // the board identity used for both list calls.
        let _ = user_a;
        seed_product_row(
            &state,
            cid,
            issue,
            "artifact",
            "Quarantined",
            false,
            None,
            Some(r#"{"preset":"low_trust_review","disposition":"quarantined"}"#),
            base,
        )
        .await;
        let (status, _, list, _) = call_list(&state, actor_a.clone(), &issue_text, "").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert!(list.to_string().contains("Quarantined"), "{list}");
        let (status, _, list, _) =
            call_list(&state, agent_actor(agent, cid), &issue_text, "").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert!(!list.to_string().contains("Quarantined"), "{list}");
    }

    #[tokio::test]
    async fn provider_reads_are_opt_in_and_response_only() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue = seed_issue_assigned(&state, cid, "Task", Some(agent), base).await;
        let issue_text = issue.to_string();

        seed_product_row(
            &state,
            cid,
            issue,
            "pull_request",
            "PR bad host",
            false,
            Some(r#"{"url":"https://example.com/o/r/pull/3","state":"open"}"#),
            None,
            base,
        )
        .await;
        seed_product_row(
            &state,
            cid,
            issue,
            "pull_request",
            "PR quarantined",
            false,
            Some(r#"{"url":"https://github.com/octo/repo/pull/9","state":"open"}"#),
            Some(r#"{"preset":"low_trust_review","disposition":"quarantined"}"#),
            base,
        )
        .await;

        // Without the opt-in flag nothing is fetched.
        let (status, _, list, _) = call_list(&state, actor_a.clone(), &issue_text, "").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert!(list.to_string().contains("example.com"), "{list}");
        assert!(list.to_string().contains(r#""state":"open""#), "{list}");

        // With the flag, invalid hosts and quarantined rows
        // never reach the provider; saved metadata is intact.
        let (status, _, list, _) = call_list(
            &state,
            actor_a.clone(),
            &issue_text,
            "?refreshPullRequests=true",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert!(list.to_string().contains("example.com"), "{list}");
        assert!(list.to_string().contains(r#""state":"open""#), "{list}");
        assert!(!list.to_string().contains(r#""state":"merged""#), "{list}");

        // Pure overlay/derivation covering merged precedence.
        let mut metadata = Map::new();
        let payload = serde_json::json!({
            "state": "closed",
            "merged": true,
            "merged_at": "2026-01-02T00:00:00.000Z",
            "draft": false,
            "additions": 12,
            "deletions": 3,
            "changed_files": 4,
            "base": {"ref": "main"},
            "head": {"ref": "feature"},
        });
        overlay_pull_request_metadata(
            &mut metadata,
            Some(&("octo".to_owned(), "repo".to_owned(), 9)),
            &payload,
        );
        let overlaid = Value::Object(metadata);
        assert_eq!(overlaid["state"], "merged");
        assert_eq!(overlaid["draft"], false);
        assert_eq!(overlaid["repo"], "octo/repo");
        assert_eq!(overlaid["number"], 9);
        assert_eq!(overlaid["baseRef"], "main");
        assert_eq!(overlaid["headRef"], "feature");
        assert_eq!(overlaid["additions"], 12);
        assert_eq!(overlaid["changedFiles"], 4);

        // Diff unwrap covers all three payload shapes.
        let totals = serde_json::json!({"files": 7, "additions": 10, "deletions": 2});
        let bare = serde_json::json!({"totals": totals});
        assert_eq!(unwrap_diff_totals(&bare), Some(totals.clone()));
        let nested = serde_json::json!({"prpEvent": {"payload": {"totals": totals}}});
        assert_eq!(unwrap_diff_totals(&nested), Some(totals.clone()));
        let schema = serde_json::json!({
            "schema": "paperclip.prp.event.v1",
            "payload": {"totals": totals},
        });
        assert_eq!(unwrap_diff_totals(&schema), Some(totals));

        // POST pull_request with a saved run diff merges totals.
        let run = seed_run_row(&state, cid, agent, None).await;
        sql_exec(
            &state,
            "INSERT INTO heartbeat_run_events (id, company_id, run_id, agent_id, seq, event_type, payload, created_at) \
             VALUES (?, ?, ?, ?, 1, 'workspace.diff.recorded', ?, '2026-01-02T00:00:00.000Z')",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                run.to_string(),
                agent.to_string(),
                r#"{"totals":{"files":7,"additions":10,"deletions":2}}"#.to_owned(),
            ],
        )
        .await;
        let (status, _, created, _) = call_create(
            &state,
            agent_run_actor(agent, cid, run),
            &issue_text,
            serde_json::json!({"type": "pull_request", "provider": "github", "title": "PR diff"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["metadata"]["changedFiles"], 7);
        assert_eq!(created["metadata"]["additions"], 10);
        assert_eq!(created["metadata"]["deletions"], 2);
    }

    #[tokio::test]
    async fn attachment_scope_and_replays_are_checked() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue =
            seed_issue_assigned(&state, cid, "Task", Some(agent), "2026-01-01T00:00:00.000Z").await;
        let issue_text = issue.to_string();
        let run = seed_run_row(&state, cid, agent, None).await;

        // Missing metadata gate.
        let (status, _, value, _) = call_create(
            &state,
            actor_a.clone(),
            &issue_text,
            serde_json::json!({"type": "artifact", "provider": "paperclip", "title": "Doc"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert_eq!(value["error"], "Invalid attachment artifact metadata");

        // Non-UUID attachment id.
        let (status, _, value, _) = call_create(
            &state, actor_a.clone(), &issue_text,
            serde_json::json!({"type": "artifact", "provider": "paperclip", "title": "Doc", "metadata": {"attachmentId": "nope"}}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert_eq!(value["error"], "Invalid attachment artifact metadata");

        // Pre-W2-07: any attachment id is out of scope.
        let (status, _, value, _) = call_create(
            &state, actor_a.clone(), &issue_text,
            serde_json::json!({"type": "artifact", "provider": "paperclip", "title": "Doc", "metadata": {"attachmentId": Uuid::new_v4().to_string()}}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert_eq!(
            value["error"],
            "Attachment artifact must reference an attachment on the same issue"
        );
        assert_eq!(product_count(&state).await, 0);

        // Canonical builder is pure and pinned.
        let attachment_id = Uuid::new_v4();
        let canonical = canonical_attachment_metadata(
            &serde_json::json!({"contentType": "Text/Markdown; charset=utf-8", "byteSize": 42, "originalFilename": "notes.md"}),
            attachment_id,
        );
        assert_eq!(canonical["contentType"], "text/markdown");
        assert_eq!(canonical["byteSize"], 42);
        assert_eq!(
            canonical["contentPath"],
            format!("/api/attachments/{attachment_id}/content")
        );
        assert_eq!(
            canonical["downloadPath"],
            format!("/api/attachments/{attachment_id}/content?download=1")
        );

        // Store-level replay: same run+attachment updates in
        // place with the same id (adapter success simulated
        // by pre-canonicalized fields).
        let issue_row = state.store.get_issue(issue).await.expect("issue");
        let attachment_text = attachment_id.to_string();
        let mut fields = Map::new();
        fields.insert("type".to_owned(), Value::String("artifact".to_owned()));
        fields.insert("provider".to_owned(), Value::String("paperclip".to_owned()));
        fields.insert("title".to_owned(), Value::String("Doc".to_owned()));
        fields.insert("status".to_owned(), Value::String("active".to_owned()));
        fields.insert("reviewState".to_owned(), Value::String("none".to_owned()));
        fields.insert(
            "healthStatus".to_owned(),
            Value::String("unknown".to_owned()),
        );
        fields.insert("isPrimary".to_owned(), Value::Bool(false));
        fields.insert(
            "externalId".to_owned(),
            Value::String(attachment_text.clone()),
        );
        fields.insert("createdByRunId".to_owned(), Value::String(run.to_string()));
        fields.insert("metadata".to_owned(), canonical.clone());
        fields.insert("sourceTrust".to_owned(), Value::Null);
        let first = state
            .store
            .write_issue_work_product(
                &issue_row,
                None,
                None,
                &fields,
                "agent",
                &agent.to_string(),
                Some(run),
            )
            .await
            .expect("write")
            .expect("product");
        let second = state
            .store
            .write_issue_work_product(
                &issue_row,
                None,
                None,
                &fields,
                "agent",
                &agent.to_string(),
                Some(run),
            )
            .await
            .expect("replay")
            .expect("product");
        assert_eq!(first["id"], second["id"]);
        assert_eq!(first["createdAt"], second["createdAt"]);
        assert_eq!(product_count(&state).await, 1);
    }

    #[tokio::test]
    async fn review_document_is_scoped_bounded_and_idempotent() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue = seed_issue_assigned(&state, cid, "Task", Some(agent), base).await;
        let other_issue = seed_issue_assigned(&state, cid, "Other", Some(agent), base).await;
        let issue_text = issue.to_string();

        // Non-canonical product: exact 422.
        let plain = seed_product_row(
            &state,
            cid,
            issue,
            "pull_request",
            "PR",
            false,
            None,
            None,
            base,
        )
        .await;
        let (status, _, value, _) =
            call_review(&state, actor_a.clone(), &issue_text, &plain.to_string()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert_eq!(
            value["error"],
            "Work product is not an attachment-backed Paperclip artifact"
        );

        // Wrong issue conceals as missing product.
        let attachment_id = Uuid::new_v4();
        let canonical_meta = format!(
            r#"{{"attachmentId":"{attachment_id}","contentType":"application/pdf","originalFilename":"x.pdf"}}"#
        );
        let canonical = seed_product_row(
            &state,
            cid,
            issue,
            "artifact",
            "Doc",
            false,
            Some(&canonical_meta),
            None,
            base,
        )
        .await;
        sql_exec(
            &state,
            "UPDATE issue_work_products SET provider = 'paperclip' WHERE id = ?",
            vec![canonical.to_string()],
        )
        .await;
        let (status, _, value, _) = call_review(
            &state,
            actor_a.clone(),
            &other_issue.to_string(),
            &canonical.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
        assert_eq!(value["error"], "Work product not found");

        // Metadata media check fires before attachment scope.
        let (status, _, value, _) =
            call_review(&state, actor_a.clone(), &issue_text, &canonical.to_string()).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{value}");
        assert_eq!(value["error"], "Work product attachment is not Markdown");

        // Markdown metadata reaches the scope check: no such file.
        let md_meta = format!(
            r#"{{"attachmentId":"{attachment_id}","contentType":"text/markdown","originalFilename":"x.md"}}"#
        );
        sql_exec(
            &state,
            "UPDATE issue_work_products SET metadata = ? WHERE id = ?",
            vec![md_meta, canonical.to_string()],
        )
        .await;
        let (status, _, value, _) =
            call_review(&state, actor_a.clone(), &issue_text, &canonical.to_string()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert_eq!(
            value["error"],
            "Work product attachment must reference an attachment on the same issue"
        );

        // Direct helper: create, idempotent no-op, titled
        // revision, then locked-change conflict.
        let issue_row = state.store.get_issue(issue).await.expect("issue");
        let product = state
            .store
            .get_issue_work_product(canonical)
            .await
            .expect("product")
            .expect("product row");
        let (created_flag, doc) = ensure_work_product_review_document(
            &state,
            &actor_a,
            &issue_row,
            &product,
            "# Hello\n",
            Some(agent),
            Some(&user_a.to_string()),
        )
        .await
        .expect("materialize");
        assert!(created_flag);
        assert_eq!(doc["key"], format!("artifact-review-{canonical}"));
        assert_eq!(doc["body"], "# Hello\n");
        assert_eq!(doc["format"], "markdown");
        assert_eq!(doc["latestRevisionNumber"], 1);

        let (created_flag, doc2) = ensure_work_product_review_document(
            &state,
            &actor_a,
            &issue_row,
            &product,
            "# Hello\n",
            Some(agent),
            Some(&user_a.to_string()),
        )
        .await
        .expect("idempotent");
        assert!(!created_flag);
        assert_eq!(doc2["latestRevisionNumber"], 1);
        assert_eq!(doc2["id"], doc["id"]);

        sql_exec(
            &state,
            "UPDATE issue_work_products SET title = 'Renamed' WHERE id = ?",
            vec![canonical.to_string()],
        )
        .await;
        let renamed = state
            .store
            .get_issue_work_product(canonical)
            .await
            .expect("product")
            .expect("product row");
        let (created_flag, doc3) = ensure_work_product_review_document(
            &state,
            &actor_a,
            &issue_row,
            &renamed,
            "# Hello\n",
            Some(agent),
            Some(&user_a.to_string()),
        )
        .await
        .expect("titled revision");
        assert!(!created_flag);
        assert_eq!(doc3["title"], "Renamed");
        assert_eq!(doc3["latestRevisionNumber"], 2);

        sql_exec(
            &state,
            "UPDATE documents SET locked_at = '2026-01-03T00:00:00.000Z' WHERE id = ?",
            vec![doc3["id"].as_str().expect("doc id").to_owned()],
        )
        .await;
        let err = ensure_work_product_review_document(
            &state,
            &actor_a,
            &issue_row,
            &renamed,
            "# Changed\n",
            Some(agent),
            Some(&user_a.to_string()),
        )
        .await
        .expect_err("locked change");
        assert_eq!(err.status(), StatusCode::CONFLICT);
        // Identical content stays a no-op even when locked.
        let (created_flag, doc4) = ensure_work_product_review_document(
            &state,
            &actor_a,
            &issue_row,
            &renamed,
            "# Hello\n",
            Some(agent),
            Some(&user_a.to_string()),
        )
        .await
        .expect("locked no-op");
        assert!(!created_flag);
        assert_eq!(doc4["latestRevisionNumber"], 2);
    }
}
