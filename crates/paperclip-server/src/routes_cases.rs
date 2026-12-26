//! Cases bounded-core routes (Phase 10 contract section S3):
//! upsert-by-(company,type,key) with identity allocation, types,
//! bounded list, detail, patch, issue links, events, and the
//! issue-to-cases read — all behind `enableCases` (default
//! false -> 404 `cases_disabled`, checked FIRST).
//!
//! Authz is the recorded bounded divergence D3: `require_company`
//! plus company-scoped SQL everywhere (cross-company 404).
//! Phase 11 S1.4 adds the bounded sourceTrust gate (denied agent
//! reads 403; agent patch/link writes fail closed per
//! `assert_agent_can_write_case`). A case is read by whoever may read
//! every source in `case_access_sources` (W2-17): the projects it was
//! in, the tasks linked to it, and the task an agent was working on
//! when it wrote here. The agentRead variant stays deferred with no
//! route. Case annotations stay ABSENT (issue_id NOT NULL substrate).
//!
//! Phase 11 S2 adds case documents (handlers in
//! `routes_case_documents.rs`, behind the same flag + S1 trust
//! gate) and labels (ungated company routes below; PATCH labelIds
//! set semantics atomic in the store). Detail embeds real
//! `documents`/`labels`/`attachments`;
//! its main task and workflow (P94), `taskRollup` null,
//! plus `parent` and `links`. Links have no pinned store op, so
//! one direct pool read shapes them (precedent:
//! workspace-preferences).

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_mcp4::actor_run_id;
use crate::services::authorization::{
    issue_readable, read_scope, require_read_scope, retain_readable_issues,
};

const CASE_STATUSES: [&str; 6] = [
    "draft",
    "in_progress",
    "in_review",
    "approved",
    "done",
    "cancelled",
];
const LINK_ROLES: [&str; 3] = ["origin", "work", "reference"];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/cases",
            post(create_case).get(list_cases),
        )
        .route("/api/companies/{cid}/cases/types", get(list_case_types))
        .route("/api/cases/{id}", get(get_case).patch(patch_case_handler))
        .route("/api/cases/{id}/links", post(create_case_link))
        .route("/api/cases/{id}/events", get(list_case_events))
        .route("/api/issues/{issue_id}/cases", get(list_cases_for_issue))
        .route(
            "/api/companies/{cid}/labels",
            get(list_labels_handler).post(create_label_handler),
        )
        .route("/api/labels/{id}", delete(delete_label_handler))
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

/// Flag check FIRST on every S3 route (contract section 2.3).
pub(crate) async fn assert_enabled(state: &AppState) -> Result<(), ApiError> {
    let settings = state.store.get_instance_settings().await?;
    let enabled = settings
        .get("experimental")
        .and_then(|e| e.get("enableCases"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if enabled {
        Ok(())
    } else {
        Err(ApiError::not_found("cases_disabled"))
    }
}

fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

/// Actor identity for case rows/events: board user id string
/// (`local-board` for the nil-UUID implicit board, house
/// precedent) or the agent id.
pub(crate) fn actor_values(actor: &Actor) -> (&'static str, Option<String>, Option<Uuid>) {
    match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => ("user", Some("local-board".to_owned()), None),
        Actor::Board { user_id, .. } if !user_id.is_nil() => {
            ("user", Some(user_id.to_string()), None)
        }
        Actor::Board { .. } => ("user", Some("local-board".to_owned()), None),
        Actor::Agent { agent_id, .. } => ("agent", None, Some(*agent_id)),
        Actor::None => ("system", None, None),
    }
}

fn row_str(row: &Value, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn row_uuid(row: &Value, key: &str) -> Option<Uuid> {
    Uuid::parse_str(row.get(key)?.as_str()?).ok()
}

pub(crate) struct LoadedCase {
    pub(crate) row: Value,
    pub(crate) company_id: Uuid,
    pub(crate) case_id: Uuid,
}

async fn case_readable(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    case_id: Uuid,
) -> Result<bool, ApiError> {
    let scope =
        read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    Ok(state
        .store
        .case_readable(company_id, &scope, case_id)
        .await?)
}

/// Locate a case by UUID id or identifier (upstream
/// `loadCaseByIdOrIdentifier` bounded to the actor's company
/// gate): a pool read finds the owning company, `require_company`
/// answers cross-company 404, then the pinned by-ref op loads
/// the row.
pub(crate) async fn load_case(
    state: &AppState,
    actor: &Actor,
    raw_ref: &str,
) -> Result<LoadedCase, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let trimmed = raw_ref.trim();
    let found = if let Ok(case_uuid) = Uuid::parse_str(trimmed) {
        sqlx::query(
            "SELECT company_id FROM cases WHERE id = ? OR lower(identifier) = lower(?) LIMIT 1",
        )
        .bind(case_uuid.to_string())
        .bind(trimmed)
        .fetch_optional(state.store.pool())
        .await
    } else {
        sqlx::query("SELECT company_id FROM cases WHERE lower(identifier) = lower(?) LIMIT 1")
            .bind(trimmed)
            .fetch_optional(state.store.pool())
            .await
    }
    .map_err(|e| ApiError::from(paperclip_db::StoreError::Database(e)))?;
    let Some(found) = found else {
        return Err(ApiError::resource_not_found());
    };
    let company_raw: String = sqlx::Row::try_get(&found, "company_id").unwrap_or_default();
    let company_id = Uuid::parse_str(&company_raw).map_err(|_| ApiError::resource_not_found())?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::resource_not_found());
    }
    let row = state
        .store
        .get_case_by_ref(company_id, trimmed)
        .await?
        .ok_or_else(ApiError::resource_not_found)?;
    let case_id = row_str(&row, "id")
        .and_then(|s| Uuid::parse_str(&s).ok())
        .ok_or_else(|| ApiError::internal("case row missing id"))?;
    // Hidden first: refusing a viewer's write would admit it exists.
    if !case_readable(state, actor, company_id, case_id).await? {
        return Err(ApiError::resource_not_found());
    }
    actor.require_company(company_id)?;
    Ok(LoadedCase {
        row,
        company_id,
        case_id,
    })
}

/// Detail embed bodies switch (Phase 11 S2.1): default true;
/// `false`/`0` selects document metadata without `latestBody`.
pub(crate) fn parse_include_document_bodies(
    params: &HashMap<String, String>,
) -> Result<bool, ApiError> {
    match params.get("includeDocumentBodies") {
        None => Ok(true),
        Some(raw) => match raw.as_str() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(ApiError::validation(
                "query parameter includeDocumentBodies must be one of true, false, 1, 0",
            )),
        },
    }
}

/// Detail shape: the row plus document/label embeds (Phase 11
/// S2) and files, how it is worked on (P94), the deferred `taskRollup` null,
/// `parent` summary, and issue links.
async fn case_detail(
    state: &AppState,
    actor: &Actor,
    loaded: &LoadedCase,
    include_document_bodies: bool,
) -> Result<Value, ApiError> {
    let mut obj = loaded.row.as_object().cloned().unwrap_or_default();
    let documents = state
        .store
        .list_case_documents(loaded.company_id, loaded.case_id, include_document_bodies)
        .await?;
    obj.insert("documents".to_owned(), Value::Array(documents));
    let store = &state.store;
    let files = store.case_files(loaded.company_id, loaded.case_id).await?;
    let files = files.iter().map(|file| file.shown());
    let files = files.collect::<Result<Vec<_>, _>>()?;
    obj.insert("attachments".to_owned(), Value::Array(files));
    let labels = state
        .store
        .list_case_labels(loaded.company_id, loaded.case_id)
        .await?;
    obj.insert("labels".to_owned(), Value::Array(labels));
    let ids = [loaded.case_id.to_string()];
    let scope = require_read_scope(actor)?;
    let work = store.work_on_cases(loaded.company_id, &ids, &scope).await?;
    for (key, value) in work.values().filter_map(Value::as_object).flatten() {
        obj.insert(key.clone(), value.clone());
    }
    obj.insert("taskRollup".to_owned(), Value::Null);
    let parent = match row_str(&loaded.row, "parentCaseId").and_then(|s| Uuid::parse_str(&s).ok()) {
        Some(parent_id) if !case_readable(state, actor, loaded.company_id, parent_id).await? => {
            obj.insert("parentCaseId".to_owned(), Value::Null);
            None
        }
        Some(parent_id) => state
            .store
            .get_case_by_ref(loaded.company_id, &parent_id.to_string())
            .await?
            .map(|p| {
                json!({
                    "id": p.get("id").cloned().unwrap_or(Value::Null),
                    "identifier": p.get("identifier").cloned().unwrap_or(Value::Null),
                    "title": p.get("title").cloned().unwrap_or(Value::Null),
                    "caseType": p.get("caseType").cloned().unwrap_or(Value::Null),
                    "status": p.get("status").cloned().unwrap_or(Value::Null),
                })
            }),
        None => None,
    };
    obj.insert("parent".to_owned(), parent.unwrap_or(Value::Null));
    // Without links to tasks the caller may not read (a `reference` link
    // does not hide the case itself). The trust gate reads them all.
    let links = load_case_links(state, loaded).await?;
    let links = links.as_array().cloned().unwrap_or_default();
    let links =
        retain_readable_issues(&state.store, actor, loaded.company_id, "issueId", links).await?;
    obj.insert("links".to_owned(), Value::Array(links));
    Ok(Value::Object(obj))
}

/// Work-link issue context for the trust gate, or `None` when
/// the case has no work link (callers fall back to the
/// pseudo-context `{company, projectId}`).
async fn case_work_context(
    state: &AppState,
    loaded: &LoadedCase,
) -> Result<Option<crate::services::trust_preset::IssueTrustContext>, ApiError> {
    let links = load_case_links(state, loaded).await?;
    let work_issue = links
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|link| link.get("role").and_then(Value::as_str) == Some("work"))
        })
        .and_then(|link| link.get("issueId"))
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok());
    match work_issue {
        Some(issue_id) => {
            let issue = state.store.get_issue(issue_id).await?;
            Ok(Some(crate::services::trust_preset::IssueTrustContext {
                issue_id: issue.id,
                company_id: issue.company_id,
                project_id: issue.project_id,
            }))
        }
        None => Ok(None),
    }
}

fn case_project_id(loaded: &LoadedCase) -> Option<Uuid> {
    row_str(&loaded.row, "projectId").and_then(|raw| Uuid::parse_str(&raw).ok())
}

fn agent_trust_actor(actor: &Actor) -> Option<crate::services::trust_preset::SourceTrustActor> {
    match actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => Some(crate::services::trust_preset::SourceTrustActor {
            agent_id: Some(*agent_id),
            run_id: *run_id,
        }),
        _ => None,
    }
}

/// Denied agent readers answer 403 (contract S1.4 point 4);
/// board and non-denied agents pass (detail embeds no bodies).
async fn assert_case_read_trusted(
    state: &AppState,
    actor: &Actor,
    ctx: &crate::services::trust_preset::IssueTrustContext,
) -> Result<(), ApiError> {
    let Some(trust_actor) = agent_trust_actor(actor) else {
        return Ok(());
    };
    crate::services::trust_preset::resolve_actor_source_trust_state(
        &state.store,
        ctx,
        &trust_actor,
    )
    .await
    .map_err(|deny| ApiError::forbidden(deny.detail))?;
    Ok(())
}

/// Read gate against a loaded case (S1.4 point 4 shape): agent
/// readers resolve against the work-link issue, absent link the
/// pseudo-context `{company, projectId}`. Used by case-document
/// reads (Phase 11 S2) so the gate applies unchanged.
pub(crate) async fn assert_case_read_trusted_for_loaded(
    state: &AppState,
    actor: &Actor,
    loaded: &LoadedCase,
) -> Result<(), ApiError> {
    let read_ctx = match case_work_context(state, loaded).await? {
        Some(work) => work,
        None => crate::services::trust_preset::IssueTrustContext {
            issue_id: loaded.company_id,
            company_id: loaded.company_id,
            project_id: case_project_id(loaded),
        },
    };
    assert_case_read_trusted(state, actor, &read_ctx).await
}

/// Agent case writes (patch/link): run mismatch, low/unverified
/// resolution against work-issue or pseudo-context, or denied
/// resolution answers 403 `CASE_TRUST_ERROR` (bounded port).
pub(crate) async fn assert_case_write_trusted(
    state: &AppState,
    actor: &Actor,
    loaded: &LoadedCase,
) -> Result<(), ApiError> {
    let Some(trust_actor) = agent_trust_actor(actor) else {
        return Ok(());
    };
    let work = case_work_context(state, loaded).await?;
    crate::services::trust_preset::assert_agent_can_write_case(
        &state.store,
        loaded.company_id,
        case_project_id(loaded),
        work.as_ref(),
        &trust_actor,
    )
    .await
    .map_err(|deny| ApiError::forbidden(deny.detail))
}

async fn load_case_links(state: &AppState, loaded: &LoadedCase) -> Result<Value, ApiError> {
    let rows = sqlx::query(
        "SELECT id,company_id,case_id,issue_id,role,created_by_run_id,created_at,updated_at FROM case_issue_links WHERE company_id = ? AND case_id = ? ORDER BY created_at ASC, id ASC",
    )
    .bind(loaded.company_id.to_string())
    .bind(loaded.case_id.to_string())
    .fetch_all(state.store.pool())
    .await
    .map_err(|e| ApiError::from(paperclip_db::StoreError::Database(e)))?;
    let mut links = Vec::with_capacity(rows.len());
    for row in &rows {
        let text =
            |key: &str| -> Option<String> { sqlx::Row::try_get(row, key).unwrap_or_default() };
        links.push(json!({
            "id": text("id"),
            "companyId": text("company_id"),
            "caseId": text("case_id"),
            "issueId": text("issue_id"),
            "role": text("role"),
            "createdByRunId": text("created_by_run_id"),
            "createdAt": text("created_at"),
            "updatedAt": text("updated_at"),
        }));
    }
    Ok(Value::Array(links))
}

// -- body validation -------------------------------------------------------------

pub(crate) fn body_object(body: &Value) -> Result<&Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| ApiError::validation("request body must be a JSON object"))
}

pub(crate) fn reject_only_keys(body: &Value, allowed: &[&str]) -> Result<(), ApiError> {
    if let Some(object) = body.as_object() {
        for key in object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(ApiError::validation(format!("unknown field: {key}")));
            }
        }
    }
    Ok(())
}

pub(crate) fn present(body: &Value, key: &str) -> bool {
    body.as_object().is_some_and(|o| o.contains_key(key))
}

pub(crate) fn req_trimmed(
    body: &Value,
    key: &str,
    min: usize,
    max: usize,
) -> Result<String, ApiError> {
    match body.get(key) {
        Some(Value::String(raw)) => {
            let text = raw.trim();
            let len = text.chars().count();
            if len < min || len > max {
                return Err(ApiError::validation(format!(
                    "field {key} must be a string of {min} to {max} characters"
                )));
            }
            Ok(text.to_owned())
        }
        _ => Err(ApiError::validation(format!("field {key} is required"))),
    }
}

pub(crate) fn opt_trimmed_nullable(
    body: &Value,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let text = raw.trim();
            let len = text.chars().count();
            if len < min || len > max {
                return Err(ApiError::validation(format!(
                    "field {key} must be a string of {min} to {max} characters"
                )));
            }
            Ok(Some(text.to_owned()))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a string"
        ))),
    }
}

fn opt_raw_string_max(body: &Value, key: &str, max: usize) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) if raw.chars().count() <= max => Ok(Some(raw.clone())),
        Some(Value::String(_)) => Err(ApiError::validation(format!(
            "field {key} must be at most {max} characters"
        ))),
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a string"
        ))),
    }
}

pub(crate) fn opt_uuid(body: &Value, key: &str) -> Result<Option<Uuid>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => Uuid::parse_str(raw)
            .map(Some)
            .map_err(|_| ApiError::validation(format!("field {key} must be a UUID string"))),
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a UUID string or null"
        ))),
    }
}

fn opt_status(body: &Value) -> Result<Option<String>, ApiError> {
    match body.get("status") {
        None => Ok(None),
        Some(Value::String(s)) if CASE_STATUSES.contains(&s.as_str()) => Ok(Some(s.clone())),
        _ => Err(ApiError::validation(
            "field status must be one of draft, in_progress, in_review, approved, done, cancelled",
        )),
    }
}

async fn assert_project_belongs(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    project_id: Uuid,
) -> Result<(), ApiError> {
    let scope =
        read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    if !state
        .store
        .project_readable(company_id, &scope, project_id)
        .await?
    {
        return Err(ApiError::validation("Project does not belong to company"));
    }
    Ok(())
}

async fn assert_parent_belongs(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    parent_case_id: Uuid,
) -> Result<(), ApiError> {
    if !case_readable(state, actor, company_id, parent_case_id).await? {
        return Err(ApiError::validation(
            "Parent case does not belong to company",
        ));
    }
    Ok(())
}

// -- handlers ------------------------------------------------------------------------

const CREATE_KEYS: [&str; 8] = [
    "projectId",
    "caseType",
    "key",
    "title",
    "summary",
    "status",
    "fields",
    "parentCaseId",
];

async fn create_case(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    body_object(&body)?;
    reject_only_keys(&body, &CREATE_KEYS)?;
    let case_type = req_trimmed(&body, "caseType", 1, 120)?;
    let key = opt_trimmed_nullable(&body, "key", 1, 512)?;
    let title = req_trimmed(&body, "title", 1, 500)?;
    let summary = opt_raw_string_max(&body, "summary", 8_000)?;
    let status = opt_status(&body)?;
    let project_id = opt_uuid(&body, "projectId")?;
    let parent_case_id = opt_uuid(&body, "parentCaseId")?;
    let fields = match body.get("fields") {
        None => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        Some(_) => {
            return Err(ApiError::validation("field fields must be an object"));
        }
    };
    if let Some(project_id) = project_id {
        assert_project_belongs(&state, &actor, company_id, project_id).await?;
    }
    if let Some(parent_id) = parent_case_id {
        assert_parent_belongs(&state, &actor, company_id, parent_id).await?;
    }
    // One of this type and key is there already and is updated, which the
    // caller must be able to read; the same answer as for any key taken.
    let taken: Option<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM cases WHERE company_id = ? AND case_type = ? \
           AND COALESCE(key, '') = ? ORDER BY created_at, id LIMIT 1",
    )
    .bind(company_id.to_string())
    .bind(case_type.clone())
    .bind(key.clone().unwrap_or_default())
    .fetch_optional(state.store.pool())
    .await
    .map_err(|err| ApiError::from(paperclip_db::StoreError::Database(err)))?;
    if let Some((id, current)) = taken
        && let Ok(id) = Uuid::parse_str(&id)
    {
        if !case_readable(&state, &actor, company_id, id).await? {
            return Err(ApiError::conflict("Case key is already in use"));
        }
        let of = (id, current.as_str());
        may_set_status(&state, &actor, company_id, of, status.as_deref()).await?;
    }
    // Agent case creation goes through the same trust gate as
    // patch/link writes (gap-fix LOW): low/unverified/denied
    // resolution against the pseudo-context answers 403. Board
    // callers pass.
    if let Some(trust_actor) = agent_trust_actor(&actor) {
        crate::services::trust_preset::assert_agent_can_write_case(
            &state.store,
            company_id,
            project_id,
            None,
            &trust_actor,
        )
        .await
        .map_err(|deny| ApiError::forbidden(deny.detail))?;
    }
    let (_actor_type, user_id, agent_id) = actor_values(&actor);
    let mut input = Map::new();
    input.insert("caseType".to_owned(), json!(case_type));
    input.insert("key".to_owned(), key.map_or(Value::Null, |v| json!(v)));
    input.insert("title".to_owned(), json!(title));
    input.insert(
        "summary".to_owned(),
        summary.map_or(Value::Null, |v| json!(v)),
    );
    input.insert(
        "status".to_owned(),
        status.map_or(Value::Null, |v| json!(v)),
    );
    input.insert(
        "projectId".to_owned(),
        project_id.map_or(Value::Null, |v| json!(v.to_string())),
    );
    input.insert(
        "parentCaseId".to_owned(),
        parent_case_id.map_or(Value::Null, |v| json!(v.to_string())),
    );
    input.insert("fields".to_owned(), fields.unwrap_or_else(|| json!({})));
    input.insert(
        "createdByAgentId".to_owned(),
        agent_id.map_or(Value::Null, |v| json!(v.to_string())),
    );
    input.insert(
        "createdByUserId".to_owned(),
        user_id.map_or(Value::Null, |v| json!(v)),
    );
    input.insert("createdByRunId".to_owned(), json!(actor_run_id(&actor)));
    let (row, created) = state
        .store
        .create_case_upsert(company_id, &Value::Object(input))
        .await?;
    let new_case_id = row_str(&row, "id")
        .and_then(|s| Uuid::parse_str(&s).ok())
        .ok_or_else(|| ApiError::internal("case row missing id"))?;
    let loaded = LoadedCase {
        row,
        company_id,
        case_id: new_case_id,
    };
    let detail = case_detail(&state, &actor, &loaded, true).await?;
    json_response(
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        detail,
    )
}

async fn list_case_types(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let types = state
        .store
        .list_case_types(company_id, &require_read_scope(&actor)?)
        .await?;
    json_response(StatusCode::OK, json!(types))
}

const LIST_KEYS: [&str; 10] = [
    "type", "status", "project", "q", "parent", "limit", "offset", "sort", "label", "labelId",
];

fn query_int(
    params: &HashMap<String, String>,
    key: &str,
    min: i64,
    max: i64,
    default: i64,
) -> Result<i64, ApiError> {
    match params.get(key) {
        None => Ok(default),
        Some(raw) => {
            let parsed: i64 = raw.parse().map_err(|_| {
                ApiError::validation(format!(
                    "query parameter {key} must be an integer between {min} and {max}"
                ))
            })?;
            if !(min..=max).contains(&parsed) {
                return Err(ApiError::validation(format!(
                    "query parameter {key} must be an integer between {min} and {max}"
                )));
            }
            Ok(parsed)
        }
    }
}

async fn list_cases(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    // Bounded subset only: anything else (includeAncestors,
    // groupBy, sortField/sortDir, ...) is a loud 422, never a
    // silent empty result (contract S3.1). Label filters ship in
    // Phase 11 S2.2 (`labelId ?? label`, unknown id = empty).
    for key in params.keys() {
        if !LIST_KEYS.contains(&key.as_str()) {
            return Err(ApiError::validation(format!(
                "unsupported case filter: {key}"
            )));
        }
    }
    let case_type = match params.get("type") {
        None => None,
        Some(raw) => {
            let text = raw.trim();
            if text.is_empty() || text.chars().count() > 120 {
                return Err(ApiError::validation(
                    "query parameter type must be 1 to 120 characters",
                ));
            }
            Some(text.to_owned())
        }
    };
    let (status_filter, active_only) = match params.get("status").map(String::as_str) {
        None => (None, false),
        Some("active") => (None, true),
        Some(s @ ("draft" | "in_progress" | "in_review" | "approved" | "done" | "cancelled")) => {
            (Some(s.to_owned()), false)
        }
        Some(_) => return Err(ApiError::validation("Invalid case status")),
    };
    let project_id = match params.get("project") {
        None => None,
        Some(raw) => {
            Some(Uuid::parse_str(raw).map_err(|_| ApiError::validation("Invalid project id"))?)
        }
    };
    let parent_id = match params.get("parent") {
        None => None,
        Some(raw) => Some(
            Uuid::parse_str(raw)
                .map_err(|_| ApiError::validation("field parent must be a UUID string"))?,
        ),
    };
    let q = match params.get("q") {
        None => None,
        Some(raw) => {
            let text = raw.trim();
            if text.is_empty() || text.chars().count() > 200 {
                return Err(ApiError::validation(
                    "query parameter q must be 1 to 200 characters",
                ));
            }
            Some(text.to_owned())
        }
    };
    let sort = match params.get("sort").map(String::as_str) {
        None => "updated",
        Some(s @ ("updated" | "created" | "title")) => s,
        Some(_) => {
            return Err(ApiError::validation(
                "query parameter sort must be one of updated, created, title",
            ));
        }
    };
    let limit = query_int(&params, "limit", 1, 200, 100)?;
    let offset = query_int(&params, "offset", 0, 100_000, 0)?;
    // `labelId ?? label` precedence (upstream cases.ts:826);
    // non-UUID is a 422, an unknown UUID filters to empty.
    let label_id = match params.get("labelId").or_else(|| params.get("label")) {
        None => None,
        Some(raw) => {
            Some(Uuid::parse_str(raw).map_err(|_| ApiError::validation("Invalid label id"))?)
        }
    };
    assert_case_read_trusted(
        &state,
        &actor,
        &crate::services::trust_preset::IssueTrustContext {
            issue_id: company_id,
            company_id,
            project_id,
        },
    )
    .await?;
    if let Some(id) = parent_id
        && !case_readable(&state, &actor, company_id, id).await?
    {
        return json_response(StatusCode::OK, json!([]));
    }
    let mut filters = Map::new();
    if let Some(v) = case_type {
        filters.insert("caseType".to_owned(), json!(v));
    }
    if let Some(v) = status_filter {
        filters.insert("status".to_owned(), json!(v));
    }
    if let Some(v) = project_id {
        filters.insert("projectId".to_owned(), json!(v.to_string()));
    }
    if let Some(v) = parent_id {
        filters.insert("parentCaseId".to_owned(), json!(v.to_string()));
    }
    if let Some(v) = q {
        filters.insert("q".to_owned(), json!(v));
    }
    if let Some(v) = label_id {
        filters.insert("labelId".to_owned(), json!(v.to_string()));
    }
    filters.insert("sort".to_owned(), json!(sort));
    let mut rows = state
        .store
        .list_cases(
            company_id,
            &read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?,
            &Value::Object(filters),
            limit,
            offset,
        )
        .await?;
    if active_only {
        // Bounded divergence: the pinned store filters one exact
        // status, so the upstream `active` pseudo-status is
        // post-filtered here (page may short-fill).
        rows.retain(|row| {
            !matches!(
                row.get("status").and_then(Value::as_str),
                Some("done") | Some("cancelled")
            )
        });
    }
    blank_hidden_parents(&state, &actor, company_id, &mut rows).await?;
    show_work(&state, &actor, company_id, &mut rows).await?;
    json_response(StatusCode::OK, Value::Array(rows))
}

/// Say on each case how it is worked on.
async fn show_work(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    rows: &mut [Value],
) -> Result<(), ApiError> {
    let ids: Vec<_> = rows.iter().filter_map(|row| row_str(row, "id")).collect();
    let scope = require_read_scope(actor)?;
    let mut work = state.store.work_on_cases(company, &ids, &scope).await?;
    for row in rows {
        let of = row_str(row, "id").and_then(|id| work.remove(&id));
        for (key, value) in of.iter().filter_map(Value::as_object).flatten() {
            row[key] = value.clone();
        }
    }
    Ok(())
}

/// Refuse to have an agent close or reopen a case that is worked on in a task
/// of others. It is done only together with that task.
async fn may_set_status(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (case, current): (Uuid, &str),
    next: Option<&str>,
) -> Result<(), ApiError> {
    let (Actor::Agent { agent_id, .. }, Some(next)) = (actor, next) else {
        return Ok(());
    };
    let is_closed = |status: &str| ["done", "cancelled"].contains(&status);
    if next == current || !(is_closed(next) || is_closed(current)) {
        return Ok(());
    }
    let Some((task, agent)) = state.store.main_task_of(company, case).await? else {
        return Ok(());
    };
    if agent != Some(*agent_id) {
        return Err(only_its_agent(task, agent));
    }
    let task = crate::routes_issues::load_issue(state, actor, task).await?;
    crate::services::task_giving::may_change(state, actor, &task).await?;
    if next == "done" {
        return Err(ApiError::validation(
            "Close a case that has a primary task with a terminal handoff to done",
        ));
    }
    Ok(())
}

/// Who can close a case, for those who cannot.
pub(crate) fn only_its_agent(task: Uuid, agent: Option<Uuid>) -> ApiError {
    let why = match agent {
        Some(agent) => format!(
            "Agents may complete only their own case work. Agent {agent} has the primary task \
             {task} and records the terminal handoff. Ask that agent there to close the case."
        ),
        None => format!(
            "Agents may complete only their own case work. The primary task {task} has no agent \
             to close the case."
        ),
    };
    ApiError::detailed(
        StatusCode::FORBIDDEN,
        why,
        "case_task_of_another_agent",
        json!({ "primaryTaskId": task, "assigneeAgentId": agent }),
    )
}

/// A readable case does not name a parent the caller may not read.
async fn blank_hidden_parents(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    rows: &mut [Value],
) -> Result<(), ApiError> {
    let parents = rows
        .iter()
        .filter_map(|row| row_uuid(row, "parentCaseId"))
        .collect();
    let readable = state
        .store
        .readable_case_ids(company_id, &require_read_scope(actor)?, &parents)
        .await?;
    for row in rows {
        if row_uuid(row, "parentCaseId").is_some_and(|id| !readable.contains(&id)) {
            row["parentCaseId"] = Value::Null;
        }
    }
    Ok(())
}

async fn get_case(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    if params.contains_key("agentRead") {
        return Err(ApiError::validation(
            "agentRead is deferred in this bounded slice",
        ));
    }
    let loaded = load_case(&state, &actor, &id).await?;
    let read_ctx = match case_work_context(&state, &loaded).await? {
        Some(work) => work,
        None => crate::services::trust_preset::IssueTrustContext {
            issue_id: loaded.company_id,
            company_id: loaded.company_id,
            project_id: case_project_id(&loaded),
        },
    };
    assert_case_read_trusted(&state, &actor, &read_ctx).await?;
    let include_bodies = parse_include_document_bodies(&params)?;
    json_response(
        StatusCode::OK,
        case_detail(&state, &actor, &loaded, include_bodies).await?,
    )
}

const PATCH_KEYS: [&str; 8] = [
    "projectId",
    "title",
    "summary",
    "status",
    "fields",
    "parentCaseId",
    "labels",
    "labelIds",
];

/// PATCH label set (Phase 11 S2.2): `labelIds` wins over
/// `labels` (upstream `body.labelIds ?? body.labels`); each entry
/// must be a UUID string, at most 100. Returns the deduped ids.
fn parse_label_ids(body: &Value) -> Result<Option<Vec<Uuid>>, ApiError> {
    let (field, raw): (&str, Option<&Value>) = match body.get("labelIds") {
        Some(value @ Value::Array(_)) => ("labelIds", Some(value)),
        Some(_) if body.get("labelIds").is_some_and(|v| !v.is_null()) => {
            return Err(ApiError::validation(
                "field labelIds must be an array of UUID strings",
            ));
        }
        _ => ("labels", body.get("labels")),
    };
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            if items.len() > 100 {
                return Err(ApiError::validation(format!(
                    "field {field} must have at most 100 entries"
                )));
            }
            let mut ids: Vec<Uuid> = Vec::new();
            for item in items {
                let parsed = item
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .ok_or_else(|| {
                        ApiError::validation(format!(
                            "field {field} must be an array of UUID strings"
                        ))
                    })?;
                if !ids.contains(&parsed) {
                    ids.push(parsed);
                }
            }
            Ok(Some(ids))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be an array of UUID strings"
        ))),
    }
}

async fn patch_case_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    body_object(&body)?;
    // Trust gate (S1.4): an agent presenting a non-null
    // `sourceTrust` key fails closed before any other handling.
    if matches!(actor, Actor::Agent { .. })
        && (body.get("sourceTrust").is_some_and(|v| !v.is_null())
            || body.get("source_trust").is_some_and(|v| !v.is_null()))
    {
        return Err(ApiError::forbidden(
            crate::services::trust_preset::CASE_TRUST_ERROR,
        ));
    }
    reject_only_keys(&body, &PATCH_KEYS)?;
    let label_ids = parse_label_ids(&body)?;
    let mut set = Map::new();
    if present(&body, "title") {
        let title = req_trimmed(&body, "title", 1, 500)?;
        set.insert("title".to_owned(), json!(title));
    }
    if present(&body, "summary") {
        let summary = opt_raw_string_max(&body, "summary", 8_000)?;
        set.insert(
            "summary".to_owned(),
            summary.map_or(Value::Null, |v| json!(v)),
        );
    }
    if let Some(status) = opt_status(&body)? {
        set.insert("status".to_owned(), json!(status));
    }
    if present(&body, "fields") {
        match body.get("fields") {
            Some(value @ Value::Object(_)) => {
                set.insert("fields".to_owned(), value.clone());
            }
            _ => {
                return Err(ApiError::validation("field fields must be an object"));
            }
        }
    }
    let project_id = if present(&body, "projectId") {
        let parsed = opt_uuid(&body, "projectId")?;
        set.insert(
            "projectId".to_owned(),
            parsed.map_or(Value::Null, |v| json!(v.to_string())),
        );
        parsed
    } else {
        None
    };
    let parent_case_id = if present(&body, "parentCaseId") {
        let parsed = opt_uuid(&body, "parentCaseId")?;
        set.insert(
            "parentCaseId".to_owned(),
            parsed.map_or(Value::Null, |v| json!(v.to_string())),
        );
        parsed
    } else {
        None
    };

    let loaded = load_case(&state, &actor, &id).await?;
    assert_case_write_trusted(&state, &actor, &loaded).await?;
    let current = row_str(&loaded.row, "status").unwrap_or_default();
    let of = (loaded.case_id, current.as_str());
    let next = set.get("status").and_then(Value::as_str);
    may_set_status(&state, &actor, loaded.company_id, of, next).await?;
    if let Some(project_id) = project_id {
        assert_project_belongs(&state, &actor, loaded.company_id, project_id).await?;
    }
    if let Some(parent_id) = parent_case_id {
        if parent_id == loaded.case_id {
            return Err(ApiError::validation("A case cannot be its own parent"));
        }
        assert_parent_belongs(&state, &actor, loaded.company_id, parent_id).await?;
    } else if let Some(current) = row_uuid(&loaded.row, "parentCaseId")
        && !case_readable(&state, &actor, loaded.company_id, current).await?
    {
        // The caller was shown no parent, so sending none back is not
        // an answer about this one.
        set.remove("parentCaseId");
    }
    // Actor ride-along read by the pinned patch op for its event.
    let (actor_type, user_id, agent_id) = actor_values(&actor);
    set.insert("actorType".to_owned(), json!(actor_type));
    set.insert(
        "actorUserId".to_owned(),
        user_id.clone().map_or(Value::Null, |v| json!(v)),
    );
    set.insert(
        "actorAgentId".to_owned(),
        agent_id.map_or(Value::Null, |v| json!(v.to_string())),
    );
    set.insert("actorRunId".to_owned(), json!(actor_run_id(&actor)));
    if let Some(ids) = &label_ids {
        set.insert(
            "labelIds".to_owned(),
            Value::Array(ids.iter().map(|id| json!(id.to_string())).collect()),
        );
    }
    let updated = state
        .store
        .patch_case(loaded.company_id, loaded.case_id, &Value::Object(set))
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::InvalidData(_, msg)
                if msg.contains("do not belong to company") =>
            {
                ApiError::validation("One or more labels do not belong to company")
            }
            other => ApiError::from(other),
        })?;
    if let Some(parent_id) = parent_case_id {
        // The pinned op writes updated/status_changed/
        // fields_changed only; record the child link with its
        // own event (upstream writes child_linked instead).
        if let Err(err) = state
            .store
            .insert_case_event(
                loaded.company_id,
                loaded.case_id,
                "child_linked",
                actor_type,
                agent_id,
                &json!({ "parentCaseId": parent_id.to_string() }),
            )
            .await
        {
            tracing::warn!(%err, "case child_linked event write failed");
        }
    }
    let reloaded = LoadedCase {
        row: updated,
        company_id: loaded.company_id,
        case_id: loaded.case_id,
    };
    let include_bodies = parse_include_document_bodies(&params)?;
    json_response(
        StatusCode::OK,
        case_detail(&state, &actor, &reloaded, include_bodies).await?,
    )
}

async fn create_case_link(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    body_object(&body)?;
    reject_only_keys(&body, &["issueId", "role"])?;
    let issue_id = match body.get("issueId") {
        Some(Value::String(raw)) => Uuid::parse_str(raw)
            .map_err(|_| ApiError::validation("field issueId must be a UUID string"))?,
        _ => return Err(ApiError::validation("field issueId is required")),
    };
    let role = match body.get("role") {
        Some(Value::String(s)) if LINK_ROLES.contains(&s.as_str()) => s.clone(),
        _ => {
            return Err(ApiError::validation(
                "field role must be one of origin, work, reference",
            ));
        }
    };
    let loaded = load_case(&state, &actor, &id).await?;
    assert_case_write_trusted(&state, &actor, &loaded).await?;
    let issue = state
        .store
        .get_issue(issue_id)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                ApiError::validation("Issue does not belong to case company")
            }
            other => ApiError::from(other),
        })?;
    if issue.company_id != loaded.company_id
        || !issue_readable(&state.store, &actor, &issue).await?
    {
        return Err(ApiError::validation(
            "Issue does not belong to case company",
        ));
    }
    // A mention does not make the task a source of the case.
    let retain_source = role != "reference";
    let link = state
        .store
        .create_case_link(
            loaded.company_id,
            loaded.case_id,
            issue_id,
            &role,
            retain_source,
            actor_run_id(&actor),
        )
        .await?;
    json_response(StatusCode::CREATED, link)
}

async fn list_case_events(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    for key in params.keys() {
        if key != "limit" {
            return Err(ApiError::validation("Invalid case events query"));
        }
    }
    let limit = query_int(&params, "limit", 1, 500, 100)
        .map_err(|_| ApiError::validation("Invalid case events query"))?;
    let loaded = load_case(&state, &actor, &id).await?;
    // Denied agent readers answer 403 (gap-fix LOW, same gate as
    // case detail/list reads).
    assert_case_read_trusted_for_loaded(&state, &actor, &loaded).await?;
    let mut events = state.store.list_case_events(loaded.case_id, limit).await?;
    // What was linked is named only to whoever may read it.
    let scope = require_read_scope(&actor)?;
    let named = |key: &str| -> BTreeSet<Uuid> {
        events
            .iter()
            .filter_map(|event| row_uuid(&event["payload"], key))
            .collect()
    };
    let issues = state
        .store
        .readable_issue_ids(loaded.company_id, &scope, &named("issueId"))
        .await?;
    let parents = state
        .store
        .readable_case_ids(loaded.company_id, &scope, &named("parentCaseId"))
        .await?;
    for event in &mut events {
        for (key, readable) in [("issueId", &issues), ("parentCaseId", &parents)] {
            if row_uuid(&event["payload"], key).is_some_and(|id| !readable.contains(&id)) {
                event["payload"][key] = Value::Null;
            }
        }
    }
    json_response(StatusCode::OK, Value::Array(events))
}

async fn list_cases_for_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue_id): Path<String>,
    Query(_params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let issue = crate::routes_issues::load_issue_by_ref(&state, &actor, issue_id.trim()).await?;
    assert_case_read_trusted(
        &state,
        &actor,
        &crate::services::trust_preset::IssueTrustContext {
            issue_id: issue.id,
            company_id: issue.company_id,
            project_id: issue.project_id,
        },
    )
    .await?;
    // Bounded divergence: the pinned op returns full case rows;
    // upstream wraps each in {link id, role, createdAt, case}.
    let mut rows = state
        .store
        .list_cases_for_issue(issue.company_id, issue.id)
        .await?;
    let ids = rows.iter().filter_map(|row| row_uuid(row, "id")).collect();
    let readable = state
        .store
        .readable_case_ids(issue.company_id, &require_read_scope(&actor)?, &ids)
        .await?;
    rows.retain(|row| row_uuid(row, "id").is_some_and(|id| readable.contains(&id)));
    blank_hidden_parents(&state, &actor, issue.company_id, &mut rows).await?;
    show_work(&state, &actor, issue.company_id, &mut rows).await?;
    json_response(StatusCode::OK, Value::Array(rows))
}

// -- labels (Phase 11 S2.2; NOT behind enableCases) ----------------------------

async fn log_label_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    label: &Value,
) {
    let (actor_type, user_id, agent_id) = actor_values(actor);
    let actor_id = user_id
        .clone()
        .or_else(|| agent_id.map(|id| id.to_string()))
        .unwrap_or_default();
    let run_id = match actor {
        Actor::Agent { run_id, .. } => *run_id,
        _ => None,
    };
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            "label",
            label.get("id").and_then(Value::as_str).unwrap_or_default(),
            agent_id,
            run_id,
            &json!({
                "name": label.get("name").cloned().unwrap_or(Value::Null),
                "color": label.get("color").cloned().unwrap_or(Value::Null),
            }),
        )
        .await
    {
        tracing::warn!(%err, %action, "label activity log failed");
    }
}

async fn list_labels_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let labels = state.store.list_labels(company_id).await?;
    json_response(StatusCode::OK, Value::Array(labels))
}

async fn create_label_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    body_object(&body)?;
    reject_only_keys(&body, &["name", "color"])?;
    let name = req_trimmed(&body, "name", 1, 48)?;
    let color = match body.get("color") {
        Some(Value::String(raw))
            if raw.len() == 7
                && raw.starts_with('#')
                && raw[1..].bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            raw.clone()
        }
        _ => {
            return Err(ApiError::validation("Color must be a 6-digit hex value"));
        }
    };
    let label = state.store.create_label(company_id, &name, &color).await?;
    log_label_activity(&state, &actor, company_id, "label.created", &label).await;
    json_response(StatusCode::CREATED, label)
}

async fn delete_label_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let label_id = Uuid::parse_str(&id).map_err(|_| ApiError::resource_not_found())?;
    let found = sqlx::query("SELECT company_id FROM labels WHERE id = ? LIMIT 1")
        .bind(label_id.to_string())
        .fetch_optional(state.store.pool())
        .await
        .map_err(|e| ApiError::from(paperclip_db::StoreError::Database(e)))?;
    let Some(found) = found else {
        return Err(ApiError::resource_not_found());
    };
    let company_raw: String = sqlx::Row::try_get(&found, "company_id").unwrap_or_default();
    let company_id = Uuid::parse_str(&company_raw).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company_id)?;
    let removed = state
        .store
        .delete_label(company_id, label_id)
        .await?
        .ok_or_else(ApiError::resource_not_found)?;
    log_label_activity(&state, &actor, company_id, "label.deleted", &removed).await;
    json_response(StatusCode::OK, removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    use crate::auth::hash_agent_key;
    use crate::config::Config;

    #[allow(dead_code)]
    struct Seed {
        company_a: Uuid,
        company_b: Uuid,
        agent_a: Uuid,
        project_a: Uuid,
        project_b: Uuid,
        issue_a: Uuid,
        issue_b: Uuid,
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    async fn make_agent(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        key: &str,
    ) -> Uuid {
        let agent = store
            .create_agent(
                company_id,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(agent.id, company_id, "t", &hash_agent_key(key), "user-1")
            .await
            .expect("agent key");
        agent.id
    }

    async fn make_issue(store: &paperclip_db::Store, company_id: Uuid, title: &str) -> Uuid {
        store
            .create_issue(
                company_id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue")
            .id
    }

    async fn setup(enabled: bool) -> (Router, paperclip_db::Store, Seed) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let company_a = store
            .create_company("Alpha", "ALA")
            .await
            .expect("company a");
        let company_b = store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let agent_a = make_agent(&store, company_a.id, "Worker", "key-a").await;
        let _agent_b = make_agent(&store, company_b.id, "Outsider", "key-b").await;
        let project_a = store
            .create_project(company_a.id, None, "Proj A", None)
            .await
            .expect("project a")
            .id;
        let project_b = store
            .create_project(company_b.id, None, "Proj B", None)
            .await
            .expect("project b")
            .id;
        let issue_a = make_issue(&store, company_a.id, "Issue A").await;
        let issue_b = make_issue(&store, company_b.id, "Issue B").await;
        if enabled {
            store
                .set_instance_experimental(&json!({ "enableCases": true }))
                .await
                .expect("flag on");
        }
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        let router = Router::new()
            .merge(routes())
            .merge(crate::routes_case_documents::routes())
            .merge(crate::routes_environments::routes())
            .with_state(state);
        (
            router,
            store,
            Seed {
                company_a: company_a.id,
                company_b: company_b.id,
                agent_a,
                project_a,
                project_b,
                issue_a,
                issue_b,
            },
        )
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

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn cases_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/cases")
    }

    fn case_uri(id: &str) -> String {
        format!("/api/cases/{id}")
    }

    async fn create_case_http(router: &Router, cid: Uuid, payload: Value) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(Method::POST, &cases_uri(cid), Some(payload)),
        )
        .await
    }

    #[tokio::test]
    async fn flag_off_cases_disabled_then_public_setter() {
        let (router, _store, seed) = setup(false).await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}/types", cases_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("cases_disabled"));

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings/experimental",
                Some(json!({ "enableCases": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enableCases"], json!(true));

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}/types", cases_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));
    }

    #[tokio::test]
    async fn create_upsert_identity_types_safe_and_detail_by_ref() {
        let (router, _store, seed) = setup(true).await;
        let (status, first) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "key": "acme", "title": "Acme" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        assert_eq!(first["identifier"], json!("ALA-C1"));
        assert_eq!(first["caseNumber"], json!(1));
        assert_eq!(first["status"], json!("draft"));
        assert_eq!(first["documents"], json!([]));
        assert_eq!(first["workIssue"], Value::Null);
        assert_eq!(first["parent"], Value::Null);
        assert_eq!(first["links"], json!([]));
        let first_id = first["id"].as_str().expect("id").to_owned();

        // Same (type, key) upserts the same row at 200.
        let (status, again) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "key": "acme", "title": "Acme Renamed" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], json!(first_id));
        assert_eq!(again["title"], json!("Acme Renamed"));
        assert_eq!(again["identifier"], json!("ALA-C1"));

        // No key -> fresh row, next number in the same type.
        let (status, second) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Beta" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        assert_eq!(second["identifier"], json!("ALA-C2"));

        // The identifier counter is per-company (global across types).
        let (status, support) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "support", "title": "Ticket" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{support}");
        assert_eq!(support["identifier"], json!("ALA-C3"));

        // Types list is distinct + sorted.
        let (status, types) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}/types", cases_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{types}");
        assert_eq!(types, json!(["deal", "support"]));

        // Detail by UUID and by lowercase identifier both resolve.
        for reference in [first_id.as_str(), "ala-c1"] {
            let (status, detail) = send(
                router.clone(),
                board_request(Method::GET, &case_uri(reference), None),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{reference} {detail}");
            assert_eq!(detail["id"], json!(first_id));
        }
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, &case_uri("ALA-C99"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Cross-company agent cannot read the case (404).
        let (status, _) = send(
            router.clone(),
            agent_request(Method::GET, &case_uri(&first_id), "key-b", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_filters_sort_and_unsupported_keys_422() {
        let (router, _store, seed) = setup(true).await;
        for payload in [
            json!({ "caseType": "deal", "key": "acme", "title": "Acme", "status": "done" }),
            json!({ "caseType": "deal", "key": "beta", "title": "Beta" }),
            json!({
                "caseType": "support", "title": "Gamma ticket",
                "status": "in_progress", "projectId": seed.project_a.to_string(),
            }),
        ] {
            let (status, body) = create_case_http(&router, seed.company_a, payload).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
        async fn list(router: Router, cid: Uuid, suffix: &str) -> (StatusCode, Value) {
            send(
                router,
                board_request(Method::GET, &format!("{}{suffix}", cases_uri(cid)), None),
            )
            .await
        }

        let (status, body) = list(router.clone(), seed.company_a, "?type=deal").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("rows").len(), 2);

        let (_status, body) = list(router.clone(), seed.company_a, "?status=done").await;
        assert_eq!(body.as_array().expect("rows").len(), 1, "{body}");
        assert_eq!(body[0]["status"], json!("done"));

        let (_status, body) = list(router.clone(), seed.company_a, "?status=active").await;
        assert_eq!(body.as_array().expect("rows").len(), 2, "{body}");

        let (status, body) = list(router.clone(), seed.company_a, "?status=bogus").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Invalid case status"));

        let (status, body) = list(router.clone(), seed.company_a, "?q=acm").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.as_array()
                .expect("rows")
                .iter()
                .any(|row| row["identifier"] == json!("ALA-C1")),
            "{body}"
        );

        let (_status, body) = list(
            router.clone(),
            seed.company_a,
            &format!("?project={}", seed.project_a),
        )
        .await;
        assert_eq!(body.as_array().expect("rows").len(), 1, "{body}");

        let (_status, body) = list(router.clone(), seed.company_a, "?sort=title").await;
        let titles: Vec<&str> = body
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row["title"].as_str().expect("title"))
            .collect();
        assert_eq!(titles, vec!["Acme", "Beta", "Gamma ticket"]);

        let (_status, body) = list(router.clone(), seed.company_a, "?limit=1&offset=1").await;
        assert_eq!(body.as_array().expect("rows").len(), 1, "{body}");

        for suffix in [
            "?includeAncestors=true",
            "?groupBy=type",
            "?limit=0",
            "?limit=201",
            "?offset=-1",
        ] {
            let (status, body) = list(router.clone(), seed.company_a, suffix).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{suffix} {body}");
        }
    }

    #[tokio::test]
    async fn patch_completed_at_events_and_parent_rules() {
        let (router, store, seed) = setup(true).await;
        let (status, case) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Acme" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{case}");
        let case_id = case["id"].as_str().expect("id").to_owned();
        let uri = case_uri(&case_id);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "status": "done", "title": "Acme Closed" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("done"));
        assert_eq!(body["title"], json!("Acme Closed"));
        assert!(body["completedAt"].is_string(), "{body}");

        let (status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/events"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{events}");
        let kinds: Vec<&str> = events
            .as_array()
            .expect("events")
            .iter()
            .map(|e| e["kind"].as_str().expect("kind"))
            .collect();
        assert!(kinds.contains(&"created"), "{kinds:?}");
        assert!(kinds.contains(&"status_changed"), "{kinds:?}");

        // Fields-only patch records fields_changed.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "fields": { "amount": 5 } })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/events"), None),
        )
        .await;
        assert!(
            events
                .as_array()
                .expect("events")
                .iter()
                .any(|e| e["kind"] == json!("fields_changed"))
        );

        // Leaving done clears completedAt.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "status": "in_progress" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["completedAt"], Value::Null);

        // Labels on patch: Phase 11 S2 ships the set semantics;
        // an empty array clears (no labels set yet -> still []).
        let (status, body) = send(
            router.clone(),
            board_request(Method::PATCH, &uri, Some(json!({ "labels": [] }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["labels"], json!([]));

        // Self-parent and cross-company parent both 422.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "parentCaseId": case_id })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        let (foreign, _) = store
            .create_case_upsert(
                seed.company_b,
                &json!({
                    "caseType": "deal", "title": "Foreign",
                    "createdByAgentId": null, "createdByUserId": null,
                }),
            )
            .await
            .expect("foreign case");
        let foreign_id = foreign["id"].as_str().expect("foreign id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "parentCaseId": foreign_id })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Parent case does not belong to company")
        );

        // Valid parent links and records child_linked.
        let (status, parent) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "support", "title": "Parent" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{parent}");
        let parent_id = parent["id"].as_str().expect("parent id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "parentCaseId": parent_id })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["parentCaseId"], json!(parent_id));
        assert_eq!(body["parent"]["id"], json!(parent_id));
        let (_status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/events"), None),
        )
        .await;
        assert!(
            events
                .as_array()
                .expect("events")
                .iter()
                .any(|e| e["kind"] == json!("child_linked"))
        );
    }

    #[tokio::test]
    async fn links_retain_source_and_issue_cases_listing() {
        let (router, store, seed) = setup(true).await;
        let (status, case) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Acme" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{case}");
        let case_id = case["id"].as_str().expect("id").to_owned();
        let links_uri = format!("{}/links", case_uri(&case_id));

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "issueId": seed.issue_a.to_string(), "role": "work" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["role"], json!("work"));
        assert_eq!(body["issueId"], json!(seed.issue_a.to_string()));

        // Retain substrate row written by the store.
        let retained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM case_access_sources WHERE company_id = ? AND case_id = ?",
        )
        .bind(seed.company_a.to_string())
        .bind(&case_id)
        .fetch_one(store.pool())
        .await
        .expect("retain count");
        assert_eq!(retained, 1);

        // Cross-company issue: 422.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "issueId": seed.issue_b.to_string(), "role": "work" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Issue does not belong to case company")
        );

        // Bad role: 422.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "issueId": seed.issue_a.to_string(), "role": "owner" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Issue -> cases listing contains the case.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/issues/{}/cases", seed.issue_a),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.as_array()
                .expect("rows")
                .iter()
                .any(|row| row["id"] == json!(case_id))
        );

        // Cross-company issue cases read: 404 for company-A agent.
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("/api/issues/{}/cases", seed.issue_b),
                "key-a",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Link event recorded by the store op.
        let (status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{}/events", case_uri(&case_id)), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{events}");
        assert!(
            events
                .as_array()
                .expect("events")
                .iter()
                .any(|e| e["kind"] == json!("issue_linked"))
        );
    }

    // Phase 20 B1 pin 2(c): the detail `links` embed projects a
    // linked row's eight reader fields through the public GET.
    #[tokio::test]
    async fn case_detail_links_projection_eight_fields() {
        let (router, _store, seed) = setup(true).await;
        let (status, case) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Link projection" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{case}");
        let case_id = case["id"].as_str().expect("id").to_owned();
        let (status, link) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/links", case_uri(&case_id)),
                Some(json!({ "issueId": seed.issue_a.to_string(), "role": "work" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{link}");
        let link_id = link["id"].as_str().expect("link id").to_owned();

        let (status, detail) = send(
            router.clone(),
            board_request(Method::GET, &case_uri(&case_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        let links = detail["links"].as_array().expect("links array");
        assert_eq!(links.len(), 1, "{detail}");
        let got = &links[0];
        assert_eq!(got.as_object().expect("link object").len(), 8, "{got}");
        assert_eq!(got["id"], json!(link_id));
        assert_eq!(got["companyId"], json!(seed.company_a.to_string()));
        assert_eq!(got["caseId"], json!(case_id));
        assert_eq!(got["issueId"], json!(seed.issue_a.to_string()));
        assert_eq!(got["role"], json!("work"));
        assert_eq!(got["createdByRunId"], Value::Null);
        assert!(
            got["createdAt"].as_str().is_some_and(|s| !s.is_empty()),
            "{got}"
        );
        assert!(
            got["updatedAt"].as_str().is_some_and(|s| !s.is_empty()),
            "{got}"
        );
    }

    #[tokio::test]
    async fn agent_create_actor_and_belongs_guards() {
        let (router, _store, seed) = setup(true).await;

        // Agent-created case records the agent actor.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &cases_uri(seed.company_a),
                "key-a",
                Some(json!({ "caseType": "deal", "title": "Via agent" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["createdByAgentId"], json!(seed.agent_a.to_string()));

        // Cross-company create: 404.
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &cases_uri(seed.company_a),
                "key-b",
                Some(json!({ "caseType": "deal", "title": "Nope" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Foreign project: 422 belongs rule.
        let (status, body) = create_case_http(
            &router,
            seed.company_a,
            json!({
                "caseType": "deal", "title": "Wrong project",
                "projectId": seed.project_b.to_string(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Project does not belong to company"));

        // Unknown key and missing title: 422.
        let (status, _) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "T", "bogus": 1 }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) =
            create_case_http(&router, seed.company_a, json!({ "caseType": "deal" })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn s1_case_trust_gate_low_write_and_denied_read() {
        let (router, store, seed) = setup(true).await;
        let (status, case) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Trust case" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{case}");
        let case_id = case["id"].as_str().expect("id").to_owned();
        let uri = case_uri(&case_id);
        // Work-link the standard issue, then make it low-trust.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/links"),
                Some(json!({ "issueId": seed.issue_a.to_string(), "role": "work" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        store
            .set_issue_execution_policy(
                seed.company_a,
                seed.issue_a,
                &json!({
                    "authorizationPolicy": {
                        "trustPreset": "low_trust_review",
                        "trustBoundary": {
                            "mode": "low_trust_review",
                            "companyId": seed.company_a.to_string(),
                            "rootIssueId": seed.issue_a.to_string(),
                        }
                    }
                }),
            )
            .await
            .expect("low issue policy");

        // Low-trust agent write fails closed with the case message.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PATCH,
                &uri,
                "key-a",
                Some(json!({ "title": " agent edit" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!(
                "Low-trust work must use its governed review path before writing or executing case work"
            )
        );

        // Agent presenting a sourceTrust key also fails closed.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PATCH,
                &uri,
                "key-a",
                Some(json!({ "title": "x", "sourceTrust": {"preset": "standard"} })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Board writes unaffected.
        let (status, body) = send(
            router.clone(),
            board_request(Method::PATCH, &uri, Some(json!({ "title": "Board edit" }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Denied resolution (low preset, no boundary): agent read 403.
        store
            .set_issue_execution_policy(
                seed.company_a,
                seed.issue_a,
                &json!({ "trustPreset": "low_trust_review" }),
            )
            .await
            .expect("denied issue policy");
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri, "key-a", None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn gapfix_case_events_and_create_trust_gates() {
        let (router, store, seed) = setup(true).await;
        let (status, case) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Gate case" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{case}");
        let case_id = case["id"].as_str().expect("id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/links", case_uri(&case_id)),
                Some(json!({ "issueId": seed.issue_a.to_string(), "role": "work" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // Denied resolution on the work issue: events read 403 too.
        store
            .set_issue_execution_policy(
                seed.company_a,
                seed.issue_a,
                &json!({ "trustPreset": "low_trust_review" }),
            )
            .await
            .expect("denied issue policy");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("{}/events", case_uri(&case_id)),
                "key-a",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &format!("{}/events", case_uri(&case_id)), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Agent case creation under a denied project policy: 403
        // before any row is written.
        store
            .set_project_execution_policy(
                seed.company_a,
                seed.project_a,
                &json!({ "trustPreset": "low_trust_review" }),
            )
            .await
            .expect("denied project policy");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &format!("/api/companies/{}/cases", seed.company_a),
                "key-a",
                Some(json!({
                    "caseType": "deal",
                    "title": "Denied create",
                    "projectId": seed.project_a.to_string(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!(
                "Low-trust work must use its governed review path before writing or executing case work"
            )
        );
    }

    // -- Phase 11 S2: case documents + labels -------------------------

    fn doc_uri(case_id: &str, key: &str) -> String {
        format!("/api/cases/{case_id}/documents/{key}")
    }

    async fn make_case(router: &Router, seed: &Seed) -> String {
        let (status, body) = create_case_http(
            router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Doc Case" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().expect("case id").to_owned()
    }

    #[tokio::test]
    async fn case_documents_flag_off_first_but_labels_ungated() {
        let (router, _store, seed) = setup(false).await;
        let case_id = Uuid::new_v4().to_string();
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &doc_uri(&case_id, "plan"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("cases_disabled"));

        // Labels are NOT behind enableCases (upstream ungated).
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{}/labels", seed.company_a),
                Some(json!({ "name": "ops", "color": "#112233" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["name"], json!("ops"));
    }

    #[tokio::test]
    async fn case_document_crud_lock_restore_and_revisions() {
        let (router, _store, seed) = setup(true).await;
        let case_id = make_case(&router, &seed).await;
        let uri = doc_uri(&case_id, "plan");

        // Create without base -> 200 {document{latestBody, no key/body}, revision}.
        let (status, created) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({ "title": "Plan v1", "body": "first body" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(created["document"]["title"], json!("Plan v1"));
        assert_eq!(created["document"]["latestBody"], json!("first body"));
        assert_eq!(created["document"]["key"], Value::Null);
        assert_eq!(created["document"]["body"], Value::Null);
        assert_eq!(created["revision"]["revisionNumber"], json!(1));
        assert_eq!(created["revision"]["body"], json!("first body"));
        let rev1 = created["revision"]["id"].as_str().expect("rev1").to_owned();

        // GET flat shape incl. BOTH latestBody and body + key.
        let (status, got) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{got}");
        assert_eq!(got["key"], json!("plan"));
        assert_eq!(got["body"], json!("first body"));
        assert_eq!(got["latestBody"], json!("first body"));
        assert_eq!(got["latestRevisionNumber"], json!(1));

        // Update missing base -> 409; mismatched base -> 409;
        // base on missing document -> 409.
        let (status, body) = send(
            router.clone(),
            board_request(Method::PUT, &uri, Some(json!({ "body": "second" }))),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({
                    "body": "second",
                    "baseRevisionId": Uuid::new_v4().to_string(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &doc_uri(&case_id, "fresh"),
                Some(json!({
                    "body": "x",
                    "baseRevisionId": Uuid::new_v4().to_string(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Correct base updates; title absent keeps existing title.
        let (status, updated) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({
                    "body": "second body",
                    "baseRevisionId": rev1,
                    "changeSummary": "edit",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(updated["document"]["title"], json!("Plan v1"));
        assert_eq!(updated["revision"]["revisionNumber"], json!(2));
        assert_eq!(updated["revision"]["changeSummary"], json!("edit"));
        let rev2 = updated["revision"]["id"].as_str().expect("rev2").to_owned();

        // Lock: idempotent; PUT while locked -> 409.
        let (status, locked) = send(
            router.clone(),
            board_request(Method::POST, &format!("{uri}/lock"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{locked}");
        assert!(locked["lockedAt"].is_string(), "{locked}");
        assert_eq!(locked["key"], json!("plan"));
        let (status, locked_again) = send(
            router.clone(),
            board_request(Method::POST, &format!("{uri}/lock"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{locked_again}");
        assert_eq!(locked_again["lockedAt"], locked["lockedAt"]);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({ "body": "third", "baseRevisionId": rev2 })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        // DELETE while locked -> 409.
        let (status, body) = send(router.clone(), board_request(Method::DELETE, &uri, None)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Unlock idempotent; restore rev1 round-trips.
        let (status, unlocked) = send(
            router.clone(),
            board_request(Method::POST, &format!("{uri}/unlock"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{unlocked}");
        assert_eq!(unlocked["lockedAt"], Value::Null);
        let (status, restored) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/revisions/{rev1}/restore"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{restored}");
        assert_eq!(restored["document"]["body"], json!("first body"));
        assert_eq!(restored["document"]["latestBody"], json!("first body"));
        assert_eq!(restored["revision"]["revisionNumber"], json!(3));
        assert_eq!(
            restored["revision"]["changeSummary"],
            json!("Restored from revision 1")
        );
        assert_eq!(restored["restoredFromRevisionId"], json!(rev1));
        assert_eq!(restored["restoredFromRevisionNumber"], json!(1));
        let rev3 = restored["revision"]["id"]
            .as_str()
            .expect("rev3")
            .to_owned();

        // Restore already-latest -> 409; foreign revision -> 404.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/revisions/{rev3}/restore"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/revisions/{}/restore", Uuid::new_v4()),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Revisions envelope DESC with honest-null enrichment.
        let (status, env) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/revisions"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{env}");
        assert_eq!(env["key"], json!("plan"));
        assert_eq!(env["document"]["latestRevisionNumber"], json!(3));
        let revs = env["revisions"].as_array().expect("revisions");
        assert_eq!(revs.len(), 3, "{env}");
        assert_eq!(revs[0]["revisionNumber"], json!(3));
        assert_eq!(revs[0]["actorAgentName"], Value::Null);
        assert_eq!(revs[0]["issue"], Value::Null);
        assert_eq!(revs[2]["revisionNumber"], json!(1));

        // Detail embed ordered + bodies switch.
        let (status, detail) = send(
            router.clone(),
            board_request(Method::GET, &case_uri(&case_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        let docs = detail["documents"].as_array().expect("documents");
        assert_eq!(docs.len(), 1, "{detail}");
        assert_eq!(docs[0]["key"], json!("plan"));
        assert_eq!(docs[0]["document"]["latestBody"], json!("first body"));
        let (status, detail) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}?includeDocumentBodies=false", case_uri(&case_id)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        let docs = detail["documents"].as_array().expect("documents");
        assert_eq!(docs[0]["document"]["latestBody"], Value::Null);
        assert_eq!(docs[0]["document"]["title"], json!("Plan v1"));

        // document_revised events recorded.
        let (status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{}/events", case_uri(&case_id)), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{events}");
        let revised = events
            .as_array()
            .expect("events")
            .iter()
            .filter(|e| e["kind"] == json!("document_revised"))
            .count();
        assert_eq!(revised, 3, "{events}");

        // DELETE missing -> 200 {ok:true}; then real delete -> GET 404.
        let (status, body) = send(
            router.clone(),
            board_request(Method::DELETE, &doc_uri(&case_id, "ghost"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "ok": true }));
        let (status, body) = send(router.clone(), board_request(Method::DELETE, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Invalid key -> 422; cross-company case -> 404.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &doc_uri(&case_id, "bad%20key"), None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, foreign) = create_case_http(
            &router,
            seed.company_b,
            json!({ "caseType": "deal", "title": "Foreign" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{foreign}");
        let foreign_id = foreign["id"].as_str().expect("foreign id");
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &doc_uri(foreign_id, "plan"), "key-a", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Standard API-key agent write passes the S1 gate (no
        // low-trust policy applies; stamp resolves None) and is
        // authored by the agent. Denied/low-trust run-token
        // agents fail closed per the S1 patch gate suite.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &doc_uri(&case_id, "agent-doc"),
                "key-a",
                Some(json!({ "body": "agent attempt" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["document"]["createdByAgentId"],
            json!(seed.agent_a.to_string())
        );
    }

    #[tokio::test]
    async fn case_document_concurrent_create_exactly_one_wins() {
        let (router, store, seed) = setup(true).await;
        let case_id = make_case(&router, &seed).await;
        let case_uuid: Uuid = case_id.parse().expect("case uuid");
        let mk = |body: &'static str| {
            store.put_case_document(
                seed.company_a,
                case_uuid,
                "race-doc",
                None,
                "markdown",
                body,
                None,
                None,
                "user",
                Some("local-board"),
                None,
                None,
            )
        };
        let (first, second) = tokio::join!(mk("alpha"), mk("beta"));
        let oks = [first, second].iter().filter(|r| r.is_ok()).count();
        assert_eq!(oks, 1, "exactly one concurrent create wins");
    }

    #[tokio::test]
    async fn labels_crud_patch_set_filter_and_detail() {
        let (router, _store, seed) = setup(true).await;
        let labels_uri = format!("/api/companies/{}/labels", seed.company_a);

        // Validation matrix: long name, bad color, unknown key -> 422.
        for payload in [
            json!({ "name": "x".repeat(49), "color": "#112233" }),
            json!({ "name": "ok", "color": "112233" }),
            json!({ "name": "ok", "color": "#11223g" }),
            json!({ "name": "ok", "color": "#112233", "extra": 1 }),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::POST, &labels_uri, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        let mut label_ids = Vec::new();
        for (name, color) in [("zeta", "#aa0000"), ("alpha", "#00bb00")] {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &labels_uri,
                    Some(json!({ "name": name, "color": color })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            label_ids.push(body["id"].as_str().expect("label id").to_owned());
        }
        // Duplicate name -> 409.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &labels_uri,
                Some(json!({ "name": "alpha", "color": "#000000" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // List ordered by name ASC.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &labels_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let names: Vec<&str> = body
            .as_array()
            .expect("labels")
            .iter()
            .map(|l| l["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, vec!["alpha", "zeta"]);

        let case_id = make_case(&router, &seed).await;
        let uri = case_uri(&case_id);
        // labelIds wins over labels when both present.
        let other = {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &labels_uri,
                    Some(json!({ "name": "mid", "color": "#123456" })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            body["id"].as_str().expect("mid id").to_owned()
        };
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({
                    "labels": [other],
                    "labelIds": label_ids,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let detail_names: Vec<&str> = body["labels"]
            .as_array()
            .expect("detail labels")
            .iter()
            .map(|l| l["name"].as_str().expect("name"))
            .collect();
        assert_eq!(detail_names, vec!["alpha", "zeta"], "{body}");

        // Foreign label rolls the whole patch back (title unchanged).
        let (status, foreign_label) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{}/labels", seed.company_b),
                Some(json!({ "name": "foreign", "color": "#abcdef" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{foreign_label}");
        let foreign_id = foreign_label["id"].as_str().expect("foreign label id");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({
                    "title": "Must Not Stick",
                    "labelIds": [foreign_id],
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("One or more labels do not belong to company")
        );
        let (status, after) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{after}");
        assert_eq!(after["title"], json!("Doc Case"), "{after}");
        assert_eq!(after["labels"].as_array().expect("labels").len(), 2);

        // label_added events recorded.
        let (status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/events"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{events}");
        let added = events
            .as_array()
            .expect("events")
            .iter()
            .filter(|e| e["kind"] == json!("label_added"))
            .count();
        assert_eq!(added, 2, "{events}");

        // List filter: labelId hits one case; unknown UUID -> empty;
        // non-UUID -> 422; label alias works.
        let list = |suffix: String| {
            let router = router.clone();
            let cid = seed.company_a;
            async move {
                send(
                    router,
                    board_request(
                        Method::GET,
                        &format!("/api/companies/{cid}/cases{suffix}"),
                        None,
                    ),
                )
                .await
            }
        };
        let (status, body) = list(format!("?labelId={}", label_ids[0])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("rows").len(), 1, "{body}");
        let (status, body) = list(format!("?label={}", label_ids[1])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("rows").len(), 1, "{body}");
        let (status, body) = list(format!("?labelId={}", Uuid::new_v4())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("rows").len(), 0, "{body}");
        let (status, body) = list("?label=ops".to_owned()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Empty array clears; label_removed events recorded.
        let (status, body) = send(
            router.clone(),
            board_request(Method::PATCH, &uri, Some(json!({ "labelIds": [] }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["labels"], json!([]));
        let (status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/events"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{events}");
        let removed = events
            .as_array()
            .expect("events")
            .iter()
            .filter(|e| e["kind"] == json!("label_removed"))
            .count();
        assert_eq!(removed, 2, "{events}");

        // DELETE label: cross-company actor 404s; owner deletes and
        // the row returns; second delete 404s.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::DELETE,
                &format!("/api/labels/{}", label_ids[0]),
                "key-b",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("/api/labels/{}", label_ids[0]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], json!("zeta"));
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("/api/labels/{}", label_ids[0]),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
}
