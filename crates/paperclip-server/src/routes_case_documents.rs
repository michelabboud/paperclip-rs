//! Case documents bounded-core routes (Phase 11 contract S2.1):
//! GET/PUT/DELETE, lock/unlock, revisions list, and restore for
//! `/api/cases/{id}/documents/{key}` — all behind `enableCases`
//! (checked FIRST, then the D3 company gate via `load_case`),
//! with the S1.4 case trust gate applied to reads/writes
//! unchanged. Parity order: load -> key validate -> body
//! validate -> locked 409 -> base-revision rules (locked/base
//! live in the store op). Case annotations (Phase 12 S4)
//! live in `routes_case_annotations`; PUT/restore here remap
//! open case-thread anchors handler-side.
//!
//! Response shapes are upstream-verbatim: GET/lock/unlock and
//! restore's document are the flat row with `key`, `body`, and
//! `latestBody`; PUT returns `{document, revision}` with no
//! `key`/`body` alias; revisions carry honest-null enrichment
//! (`actorAgentName`, `issue`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_cases::{
    actor_values, assert_case_read_trusted_for_loaded, assert_case_write_trusted, assert_enabled,
    body_object, load_case, opt_trimmed_nullable, opt_uuid, reject_only_keys,
};
use crate::routes_mcp4::actor_run_id;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/cases/{id}/documents/{key}",
            get(get_case_document)
                .put(put_case_document)
                .delete(delete_case_document),
        )
        .route(
            "/api/cases/{id}/documents/{key}/lock",
            post(lock_case_document),
        )
        .route(
            "/api/cases/{id}/documents/{key}/unlock",
            post(unlock_case_document),
        )
        .route(
            "/api/cases/{id}/documents/{key}/revisions",
            get(list_case_document_revisions),
        )
        .route(
            "/api/cases/{id}/documents/{key}/revisions/{revisionId}/restore",
            post(restore_case_document),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

/// Document key PIN (contract S2.1): the RAW segment (no
/// trim/lowercase), 1..120 chars matching
/// `^[A-Za-z0-9_.:-]+$`; 422 here vs upstream 400 (house
/// precedent, recorded).
pub(crate) fn validate_document_key(raw: &str) -> Result<String, ApiError> {
    let valid = !raw.is_empty()
        && raw.chars().count() <= 120
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'));
    if valid {
        Ok(raw.to_owned())
    } else {
        Err(ApiError::validation("Invalid document key"))
    }
}

struct PutBody {
    title: Option<String>,
    format: String,
    body: String,
    change_summary: Option<String>,
    base_revision_id: Option<Uuid>,
}

fn parse_put_body(body: &Value) -> Result<PutBody, ApiError> {
    body_object(body)?;
    reject_only_keys(
        body,
        &["title", "format", "body", "changeSummary", "baseRevisionId"],
    )?;
    let title = match body.get("title") {
        None => None,
        Some(Value::String(raw)) => {
            let text = raw.trim();
            if text.is_empty() || text.chars().count() > 200 {
                return Err(ApiError::validation(
                    "field title must be a string of 1 to 200 characters",
                ));
            }
            Some(text.to_owned())
        }
        Some(_) => {
            return Err(ApiError::validation(
                "field title must be a string of 1 to 200 characters",
            ));
        }
    };
    let format = match body.get("format") {
        None => "markdown".to_owned(),
        Some(Value::String(raw)) => {
            let text = raw.trim();
            if text.is_empty() || text.chars().count() > 80 {
                return Err(ApiError::validation(
                    "field format must be a string of 1 to 80 characters",
                ));
            }
            text.to_owned()
        }
        Some(_) => {
            return Err(ApiError::validation(
                "field format must be a string of 1 to 80 characters",
            ));
        }
    };
    // Body is required, stored verbatim: no trim or multiline
    // normalization on the case path (contract S2.1 PIN).
    let text = match body.get("body") {
        Some(Value::String(raw)) if raw.chars().count() <= 200_000 => raw.clone(),
        Some(Value::String(_)) => {
            return Err(ApiError::validation(
                "field body must be at most 200000 characters",
            ));
        }
        _ => {
            return Err(ApiError::validation("field body is required"));
        }
    };
    Ok(PutBody {
        title,
        format,
        body: text,
        change_summary: opt_trimmed_nullable(body, "changeSummary", 0, 1000)?,
        base_revision_id: opt_uuid(body, "baseRevisionId")?,
    })
}

async fn log_case_document_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    case_id: Uuid,
    key: &str,
    result: &Value,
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
    let mut details = json!({
        "key": key,
        "documentKey": key,
        "documentId": result.get("document").and_then(|d| d.get("id")).cloned().unwrap_or(Value::Null),
        "revisionId": result.get("revision").and_then(|r| r.get("id")).cloned().unwrap_or(Value::Null),
        "revisionNumber": result.get("revision").and_then(|r| r.get("revisionNumber")).cloned().unwrap_or(Value::Null),
    });
    if let Some(restored) = result.get("restoredFromRevisionId")
        && let Some(obj) = details.as_object_mut()
    {
        obj.insert("restoredFromRevisionId".to_owned(), restored.clone());
        obj.insert(
            "restoredFromRevisionNumber".to_owned(),
            result
                .get("restoredFromRevisionNumber")
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            "case.document_revised",
            "case",
            &case_id.to_string(),
            agent_id,
            run_id,
            &details,
        )
        .await
    {
        tracing::warn!(%err, "case document activity log failed");
    }
}

async fn get_case_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, raw_key)): Path<(String, String)>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_case(&state, &actor, &id).await?;
    let key = validate_document_key(&raw_key)?;
    assert_case_read_trusted_for_loaded(&state, &actor, &loaded).await?;
    let document = state
        .store
        .get_case_document(loaded.company_id, loaded.case_id, &key)
        .await?
        .ok_or_else(|| ApiError::not_found("Case document not found"))?;
    json_response(StatusCode::OK, document)
}

async fn put_case_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, raw_key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_case(&state, &actor, &id).await?;
    let key = validate_document_key(&raw_key)?;
    let parsed = parse_put_body(&body)?;
    assert_case_write_trusted(&state, &actor, &loaded).await?;
    // Previous body for annotation remap (Phase 12 S4):
    // captured pre-write; remap runs only for an existing
    // document whose body actually changed.
    let previous = state
        .store
        .get_case_document(loaded.company_id, loaded.case_id, &key)
        .await?;
    let (actor_type, user_id, agent_id) = actor_values(&actor);
    let result = state
        .store
        .put_case_document(
            loaded.company_id,
            loaded.case_id,
            &key,
            parsed.title.as_deref(),
            &parsed.format,
            &parsed.body,
            parsed.change_summary.as_deref(),
            parsed.base_revision_id,
            actor_type,
            user_id.as_deref(),
            agent_id,
            actor_run_id(&actor),
        )
        .await?;
    if let Some(previous) = &previous {
        let previous_body = previous.get("latestBody").and_then(Value::as_str);
        let previous_id = previous
            .get("id")
            .and_then(Value::as_str)
            .and_then(|text| Uuid::parse_str(text).ok());
        if let (Some(previous_body), Some(previous_id)) = (previous_body, previous_id)
            && previous_body != parsed.body
        {
            crate::routes_case_annotations::remap_open_case_annotations(
                &state,
                loaded.company_id,
                loaded.case_id,
                previous_id,
                previous_body,
                &parsed.body,
            )
            .await?;
        }
    }
    log_case_document_activity(
        &state,
        &actor,
        loaded.company_id,
        loaded.case_id,
        &key,
        &result,
    )
    .await;
    json_response(StatusCode::OK, result)
}

async fn delete_case_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, raw_key)): Path<(String, String)>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_case(&state, &actor, &id).await?;
    let key = validate_document_key(&raw_key)?;
    assert_case_write_trusted(&state, &actor, &loaded).await?;
    state
        .store
        .delete_case_document(
            loaded.company_id,
            loaded.case_id,
            &key,
            actor_run_id(&actor),
        )
        .await?;
    json_response(StatusCode::OK, json!({ "ok": true }))
}

async fn set_lock(
    state: &AppState,
    actor: &Actor,
    id: &str,
    raw_key: &str,
    locked: bool,
) -> HandlerResult {
    assert_enabled(state).await?;
    let loaded = load_case(state, actor, id).await?;
    let key = validate_document_key(raw_key)?;
    assert_case_write_trusted(state, actor, &loaded).await?;
    let (_actor_type, user_id, agent_id) = actor_values(actor);
    let document = state
        .store
        .set_case_document_lock(
            loaded.company_id,
            loaded.case_id,
            &key,
            locked,
            agent_id,
            user_id.as_deref(),
            actor_run_id(actor),
        )
        .await?;
    json_response(StatusCode::OK, document)
}

async fn lock_case_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
) -> HandlerResult {
    set_lock(&state, &actor, &id, &key, true).await
}

async fn unlock_case_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
) -> HandlerResult {
    set_lock(&state, &actor, &id, &key, false).await
}

async fn list_case_document_revisions(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, raw_key)): Path<(String, String)>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_case(&state, &actor, &id).await?;
    let key = validate_document_key(&raw_key)?;
    assert_case_read_trusted_for_loaded(&state, &actor, &loaded).await?;
    let envelope = state
        .store
        .list_case_document_revisions(loaded.company_id, loaded.case_id, &key)
        .await?
        .ok_or_else(|| ApiError::not_found("Case document not found"))?;
    json_response(StatusCode::OK, envelope)
}

async fn restore_case_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, raw_key, raw_revision)): Path<(String, String, String)>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let loaded = load_case(&state, &actor, &id).await?;
    let key = validate_document_key(&raw_key)?;
    let revision_id = Uuid::parse_str(&raw_revision)
        .map_err(|_| ApiError::not_found("Case document revision not found"))?;
    assert_case_write_trusted(&state, &actor, &loaded).await?;
    // Previous body for annotation remap (Phase 12 S4).
    let previous = state
        .store
        .get_case_document(loaded.company_id, loaded.case_id, &key)
        .await?;
    let (actor_type, user_id, agent_id) = actor_values(&actor);
    let result = state
        .store
        .restore_case_document(
            loaded.company_id,
            loaded.case_id,
            &key,
            revision_id,
            actor_type,
            user_id.as_deref(),
            agent_id,
            actor_run_id(&actor),
        )
        .await?;
    if let Some(previous) = &previous {
        let previous_body = previous.get("latestBody").and_then(Value::as_str);
        let previous_id = previous
            .get("id")
            .and_then(Value::as_str)
            .and_then(|text| Uuid::parse_str(text).ok());
        let restored = state
            .store
            .get_case_document(loaded.company_id, loaded.case_id, &key)
            .await?;
        let restored_body = restored
            .as_ref()
            .and_then(|doc| doc.get("latestBody"))
            .and_then(Value::as_str);
        if let (Some(previous_body), Some(previous_id), Some(restored_body)) =
            (previous_body, previous_id, restored_body)
            && previous_body != restored_body
        {
            crate::routes_case_annotations::remap_open_case_annotations(
                &state,
                loaded.company_id,
                loaded.case_id,
                previous_id,
                previous_body,
                restored_body,
            )
            .await?;
        }
    }
    log_case_document_activity(
        &state,
        &actor,
        loaded.company_id,
        loaded.case_id,
        &key,
        &result,
    )
    .await;
    json_response(StatusCode::OK, result)
}
