//! Case document annotations (Phase 12 contract S4, migration
//! 0037): the seven annotation routes over case documents,
//! mirroring the issue-annotation vertical in `routes_mcp4`
//! with case gates instead of issue gates. Handler order pin:
//! `assert_enabled` -> `load_case` -> document-key validate
//! (422) -> trust gate -> document 404 -> body -> store ->
//! activity. Every op scopes by the triple `(company, case,
//! document)` resolved from the case-document link — never
//! the threadId alone.
//!
//! Bounded divergences (recorded): `issueCommentId` in create/
//! comment bodies is accepted-ignored and forced null (no
//! case-comment link substrate); comment `sourceTrust` stamps
//! null in this slice (the write gate still applies; stamping
//! re-entry is the security lane's). Anchor remap on document
//! PUT/restore lives in `routes_case_documents` via
//! `remap_open_case_annotations` here.
//!
//! Wiring: INT registers this module + `app()` merge +
//! `ROUTE_CATALOG` rows (contract sections 4/10).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use paperclip_domain::{new_id, now};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::document_anchors;
use crate::error::ApiError;
use crate::routes_case_documents::validate_document_key;
use crate::routes_cases::{
    LoadedCase, actor_values, assert_case_read_trusted_for_loaded, assert_case_write_trusted,
    assert_enabled, body_object, load_case, reject_only_keys,
};
use crate::routes_mcp4::{
    ANNOTATION_REACTIONS, actor_run_id, annotation_actor_fields, annotation_comment_value,
    fetch_annotation_comment_with_reactions, parse_annotation_body, parse_annotation_selector,
    path_uuid, value_uuid,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/cases/{id}/documents/{key}/annotations",
            get(list_case_annotations).post(create_case_annotation),
        )
        .route(
            "/api/cases/{id}/documents/{key}/annotations/{threadId}",
            get(get_case_annotation).patch(patch_case_annotation),
        )
        .route(
            "/api/cases/{id}/documents/{key}/annotations/{threadId}/comments",
            post(add_case_annotation_comment),
        )
        .route(
            "/api/cases/{id}/documents/{key}/annotations/{threadId}/comments/{commentId}/reactions/{reaction}",
            put(set_case_annotation_reaction_present)
                .delete(set_case_annotation_reaction_absent),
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

/// Shared gate chain: enabled -> load -> key -> trust ->
/// document 404. Returns the loaded case, validated key, and
/// the document row (id/latest revision/body fields).
async fn load_case_document(
    state: &AppState,
    actor: &Actor,
    id: &str,
    raw_key: &str,
    write: bool,
) -> Result<(LoadedCase, String, Value), ApiError> {
    assert_enabled(state).await?;
    let loaded = load_case(state, actor, id).await?;
    let key = validate_document_key(raw_key)?;
    if write {
        assert_case_write_trusted(state, actor, &loaded).await?;
    } else {
        assert_case_read_trusted_for_loaded(state, actor, &loaded).await?;
    }
    let document = state
        .store
        .get_case_document(loaded.company_id, loaded.case_id, &key)
        .await?
        .ok_or_else(|| ApiError::not_found("Case document not found"))?;
    Ok((loaded, key, document))
}

fn document_id(document: &Value) -> Result<Uuid, ApiError> {
    value_uuid(document, "id").ok_or_else(|| ApiError::internal("case document row missing id"))
}

/// Fetch one thread scoped to this case+document: the store
/// read is company-scoped, so a mismatched case/document (or an
/// issue-owned thread) answers 404 like cross-company.
async fn load_case_annotation_thread(
    state: &AppState,
    loaded: &LoadedCase,
    document: &Value,
    thread_raw: &str,
) -> Result<Value, ApiError> {
    let thread_id = path_uuid(thread_raw)?;
    let thread = state
        .store
        .get_annotation_thread(loaded.company_id, thread_id)
        .await
        .map_err(ApiError::from)?;
    let doc_id = document_id(document)?;
    if value_uuid(&thread, "caseId") != Some(loaded.case_id)
        || value_uuid(&thread, "documentId") != Some(doc_id)
    {
        return Err(ApiError::not_found("Annotation thread not found"));
    }
    Ok(thread)
}

async fn log_case_annotation_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    case_id: Uuid,
    action: &str,
    details: Value,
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
            "case",
            &case_id.to_string(),
            agent_id,
            run_id,
            &details,
        )
        .await
    {
        tracing::warn!(%err, "case annotation activity log failed");
    }
}

async fn list_case_annotations(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let (loaded, _key, document) = load_case_document(&state, &actor, &id, &key, false).await?;
    let status = match query.get("status").map(String::as_str) {
        Some("resolved") => Some("resolved"),
        Some("all") => None,
        _ => Some("open"),
    };
    let include_comments = matches!(
        query.get("includeComments").map(String::as_str),
        Some("true" | "1")
    );
    let threads = state
        .store
        .list_case_annotation_threads(
            loaded.company_id,
            loaded.case_id,
            document_id(&document)?,
            status,
            include_comments,
        )
        .await
        .map_err(ApiError::from)?;
    json_response(StatusCode::OK, Value::Array(threads))
}

async fn get_case_annotation(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, thread_id)): Path<(String, String, String)>,
) -> HandlerResult {
    let (loaded, _key, document) = load_case_document(&state, &actor, &id, &key, false).await?;
    let thread = load_case_annotation_thread(&state, &loaded, &document, &thread_id).await?;
    json_response(StatusCode::OK, thread)
}

/// Case-scoped comment value: the lifted issue builder plus
/// the widened owner stamps (`caseId`/`documentId`); the
/// store validates them against the thread owners. The
/// linked issue comment is forced null on the case path.
fn case_comment_value(
    company_id: Uuid,
    case_id: Uuid,
    doc_id: Uuid,
    thread_id: Uuid,
    body_text: &str,
    actor: &Actor,
    stamp: &str,
) -> Value {
    let mut value = annotation_comment_value(
        company_id,
        thread_id,
        body_text,
        actor,
        None,
        stamp,
        actor_run_id(actor),
        None,
    );
    if let Some(object) = value.as_object_mut() {
        object.insert("caseId".to_owned(), json!(case_id.to_string()));
        object.insert("documentId".to_owned(), json!(doc_id.to_string()));
    }
    value
}

async fn create_case_annotation(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, raw_key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let (loaded, key, document) = load_case_document(&state, &actor, &id, &raw_key, true).await?;
    body_object(&body)?;
    reject_only_keys(
        &body,
        &[
            "baseRevisionId",
            "baseRevisionNumber",
            "selector",
            "body",
            "issueCommentId",
        ],
    )?;
    let base_revision_id = match body.get("baseRevisionId") {
        Some(Value::String(text)) => Uuid::parse_str(text.trim())
            .map_err(|_| ApiError::validation("field baseRevisionId must be a UUID"))?,
        _ => {
            return Err(ApiError::validation(
                "missing or invalid required field: baseRevisionId",
            ));
        }
    };
    let base_revision_number = body
        .get("baseRevisionNumber")
        .and_then(Value::as_i64)
        .filter(|number| *number > 0)
        .ok_or_else(|| {
            ApiError::validation("field baseRevisionNumber must be a positive integer")
        })?;
    let selector = parse_annotation_selector(&body)?;
    let comment_body = parse_annotation_body(&body)?;
    let doc_id = document_id(&document)?;
    let latest_revision_id = value_uuid(&document, "latestRevisionId");
    let latest_revision_number = document
        .get("latestRevisionNumber")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if latest_revision_id != Some(base_revision_id)
        || latest_revision_number != base_revision_number
    {
        return Err(ApiError::conflict(
            "Annotation anchor requires the current document revision",
        ));
    }
    let latest_body = document
        .get("latestBody")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let snapshot = document_anchors::verify_anchor(latest_body, &selector)?;
    let (agent_id, user_id, _actor_type, _actor_id) = annotation_actor_fields(&actor);
    let stamp = fmt_time(now());
    let thread_id = new_id();
    let thread_value = json!({
        "id": thread_id,
        "companyId": loaded.company_id,
        "caseId": loaded.case_id,
        "documentId": doc_id,
        "documentKey": key,
        "status": "open",
        "anchorState": "active",
        "anchorConfidence": "exact",
        "baseRevisionId": base_revision_id,
        "baseRevisionNumber": base_revision_number,
        "originalRevisionId": latest_revision_id,
        "originalRevisionNumber": latest_revision_number,
        "currentRevisionId": latest_revision_id,
        "currentRevisionNumber": latest_revision_number,
        "anchorSelector": selector,
        "anchorSelectorJson": selector.to_string(),
        "selectedText": snapshot["selectedText"],
        "quote": snapshot["selectedText"],
        "prefixText": snapshot["prefixText"],
        "prefix": snapshot["prefixText"],
        "suffixText": snapshot["suffixText"],
        "suffix": snapshot["suffixText"],
        "normalizedStart": snapshot["normalizedStart"],
        "normalizedEnd": snapshot["normalizedEnd"],
        "markdownStart": snapshot["markdownStart"],
        "markdownEnd": snapshot["markdownEnd"],
        "position": {
            "normalizedStart": snapshot["normalizedStart"],
            "normalizedEnd": snapshot["normalizedEnd"],
            "markdownStart": snapshot["markdownStart"],
            "markdownEnd": snapshot["markdownEnd"],
        },
        "createdByAgentId": agent_id,
        "createdByUserId": user_id,
        "createdByRunId": actor_run_id(&actor),
        "resolvedByAgentId": Value::Null,
        "resolvedByUserId": Value::Null,
        "resolvedAt": Value::Null,
        "createdAt": stamp,
        "updatedAt": stamp,
    });
    retain_run_source(&state, &actor, &loaded).await?;
    let thread = state
        .store
        .create_annotation_thread(&thread_value)
        .await
        .map_err(ApiError::from)?;
    let comment_value = case_comment_value(
        loaded.company_id,
        loaded.case_id,
        doc_id,
        thread_id,
        &comment_body,
        &actor,
        &stamp,
    );
    let comment = state
        .store
        .add_annotation_comment(&comment_value)
        .await
        .map_err(ApiError::from)?;
    let comment_id = value_uuid(&comment, "id").unwrap_or_else(|| {
        Uuid::parse_str(comment_value["id"].as_str().expect("generated comment id"))
            .expect("generated comment id uuid")
    });
    let quote: String = snapshot["selectedText"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(240)
        .collect();
    log_case_annotation_activity(
        &state,
        &actor,
        loaded.company_id,
        loaded.case_id,
        "case.document_annotation_thread_created",
        json!({
            "key": key,
            "documentKey": key,
            "documentId": doc_id,
            "threadId": thread_id,
            "commentId": comment_id,
            "revisionNumber": latest_revision_number,
            "quote": quote,
        }),
    )
    .await;
    let mut response = thread;
    if let Some(object) = response.as_object_mut() {
        object.insert("comments".to_owned(), json!([comment]));
    }
    json_response(StatusCode::CREATED, response)
}

/// An agent's words come from the task it is working on, which becomes
/// a source of the case first: they must never be readable without it.
async fn retain_run_source(
    state: &AppState,
    actor: &Actor,
    loaded: &LoadedCase,
) -> Result<(), ApiError> {
    if let Some(run_id) = actor_run_id(actor) {
        state
            .store
            .retain_case_run_source(loaded.company_id, loaded.case_id, run_id)
            .await?;
    }
    Ok(())
}

async fn add_case_annotation_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, raw_key, thread_raw)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let (loaded, key, document) = load_case_document(&state, &actor, &id, &raw_key, true).await?;
    body_object(&body)?;
    reject_only_keys(&body, &["body", "issueCommentId"])?;
    let comment_body = parse_annotation_body(&body)?;
    let thread = load_case_annotation_thread(&state, &loaded, &document, &thread_raw).await?;
    let thread_id = value_uuid(&thread, "id")
        .ok_or_else(|| ApiError::internal("annotation thread row missing id"))?;
    let doc_id = document_id(&document)?;
    let stamp = fmt_time(now());
    let comment_value = case_comment_value(
        loaded.company_id,
        loaded.case_id,
        doc_id,
        thread_id,
        &comment_body,
        &actor,
        &stamp,
    );
    retain_run_source(&state, &actor, &loaded).await?;
    let comment = state
        .store
        .add_annotation_comment(&comment_value)
        .await
        .map_err(ApiError::from)?;
    let comment_id = value_uuid(&comment, "id").unwrap_or_else(|| {
        Uuid::parse_str(comment_value["id"].as_str().expect("generated comment id"))
            .expect("generated comment id uuid")
    });
    let snippet: String = comment_body.chars().take(120).collect();
    log_case_annotation_activity(
        &state,
        &actor,
        loaded.company_id,
        loaded.case_id,
        "case.document_annotation_comment_added",
        json!({
            "key": key,
            "documentKey": key,
            "threadId": thread_id,
            "commentId": comment_id,
            "bodySnippet": snippet,
        }),
    )
    .await;
    json_response(StatusCode::CREATED, comment)
}

async fn patch_case_annotation(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, raw_key, thread_raw)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let (loaded, key, document) = load_case_document(&state, &actor, &id, &raw_key, true).await?;
    body_object(&body)?;
    reject_only_keys(&body, &["status"])?;
    let status = match body.get("status") {
        Some(Value::String(text)) if text == "open" || text == "resolved" => text.clone(),
        Some(Value::Null) | None => {
            return Err(ApiError::validation("At least one field must be provided"));
        }
        _ => {
            return Err(ApiError::validation(
                "field status must be open or resolved",
            ));
        }
    };
    let thread = load_case_annotation_thread(&state, &loaded, &document, &thread_raw).await?;
    let thread_id = value_uuid(&thread, "id")
        .ok_or_else(|| ApiError::internal("annotation thread row missing id"))?;
    let doc_id = document_id(&document)?;
    let (_agent, _user, _kind, actor_id) = annotation_actor_fields(&actor);
    retain_run_source(&state, &actor, &loaded).await?;
    let updated = state
        .store
        .update_annotation_thread_status(loaded.company_id, thread_id, &status, &actor_id)
        .await
        .map_err(ApiError::from)?;
    log_case_annotation_activity(
        &state,
        &actor,
        loaded.company_id,
        loaded.case_id,
        if status == "resolved" {
            "case.document_annotation_thread_resolved"
        } else {
            "case.document_annotation_thread_reopened"
        },
        json!({
            "key": key,
            "documentKey": key,
            "documentId": doc_id,
            "threadId": thread_id,
            "status": status,
        }),
    )
    .await;
    json_response(StatusCode::OK, updated)
}

#[allow(clippy::too_many_arguments)]
async fn set_case_annotation_reaction_inner(
    state: &AppState,
    actor: &Actor,
    id: &str,
    raw_key: &str,
    thread_raw: &str,
    comment_raw: &str,
    reaction_raw: &str,
    present: bool,
) -> HandlerResult {
    let (loaded, key, document) = load_case_document(state, actor, id, raw_key, true).await?;
    if !ANNOTATION_REACTIONS.contains(&reaction_raw) {
        return Err(ApiError::validation("Invalid reaction"));
    }
    let thread = load_case_annotation_thread(state, &loaded, &document, thread_raw).await?;
    let thread_id = value_uuid(&thread, "id")
        .ok_or_else(|| ApiError::internal("annotation thread row missing id"))?;
    let doc_id = document_id(&document)?;
    let comment_id = path_uuid(comment_raw)?;
    // Scoped existence check (comment must sit on this thread).
    let _ = fetch_annotation_comment_with_reactions(
        state,
        loaded.company_id,
        thread_id,
        comment_id,
        "",
        "",
    )
    .await?;
    let (_agent, _user, actor_type, actor_id) = annotation_actor_fields(actor);
    retain_run_source(state, actor, &loaded).await?;
    let changed = state
        .store
        .set_annotation_reaction(
            loaded.company_id,
            comment_id,
            reaction_raw,
            actor_type,
            &actor_id,
            present,
        )
        .await
        .map_err(ApiError::from)?;
    if changed {
        log_case_annotation_activity(
            state,
            actor,
            loaded.company_id,
            loaded.case_id,
            if present {
                "case.document_annotation_comment_reaction_added"
            } else {
                "case.document_annotation_comment_reaction_removed"
            },
            json!({
                "key": key,
                "documentKey": key,
                "documentId": doc_id,
                "threadId": thread_id,
                "commentId": comment_id,
                "reaction": reaction_raw,
            }),
        )
        .await;
    }
    let mut comment = fetch_annotation_comment_with_reactions(
        state,
        loaded.company_id,
        thread_id,
        comment_id,
        actor_type,
        &actor_id,
    )
    .await?;
    if let Some(object) = comment.as_object_mut() {
        object.insert("caseId".to_owned(), json!(loaded.case_id.to_string()));
        object.insert("documentId".to_owned(), json!(doc_id.to_string()));
        let author_type = if object.get("authorAgentId").is_some_and(|v| !v.is_null()) {
            "agent"
        } else {
            "user"
        };
        object.insert("authorType".to_owned(), json!(author_type));
    }
    json_response(StatusCode::OK, comment)
}

async fn set_case_annotation_reaction_present(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, thread_id, comment_id, reaction)): Path<(
        String,
        String,
        String,
        String,
        String,
    )>,
) -> HandlerResult {
    set_case_annotation_reaction_inner(
        &state,
        &actor,
        &id,
        &key,
        &thread_id,
        &comment_id,
        &reaction,
        true,
    )
    .await
}

async fn set_case_annotation_reaction_absent(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, thread_id, comment_id, reaction)): Path<(
        String,
        String,
        String,
        String,
        String,
    )>,
) -> HandlerResult {
    set_case_annotation_reaction_inner(
        &state,
        &actor,
        &id,
        &key,
        &thread_id,
        &comment_id,
        &reaction,
        false,
    )
    .await
}

/// Recompute open case-thread anchors after a case-document
/// write (contract S4 remap wiring): pure remap per thread,
/// then the owner-agnostic pinned remap op. Called handler-
/// side from case PUT (existing documents only) and restore;
/// no activity is logged here (the document write already
/// logged `case.document_revised`, without any snapshotId).
pub(crate) async fn remap_open_case_annotations(
    state: &AppState,
    company_id: Uuid,
    case_id: Uuid,
    document_id: Uuid,
    previous_body: &str,
    next_body: &str,
) -> Result<(), ApiError> {
    let threads = state
        .store
        .list_open_case_annotation_threads(company_id, case_id, document_id)
        .await
        .map_err(ApiError::from)?;
    if threads.is_empty() {
        return Ok(());
    }
    let mut updates: Vec<(Uuid, Value)> = Vec::with_capacity(threads.len());
    for thread in &threads {
        let thread_id = value_uuid(thread, "id")
            .ok_or_else(|| ApiError::internal("annotation thread row missing id"))?;
        let previous_anchor = match thread.get("anchorSelector") {
            Some(value @ Value::Object(_)) => value.clone(),
            _ => match thread.get("anchorSelectorJson").and_then(Value::as_str) {
                Some(text) => serde_json::from_str(text).unwrap_or_else(|_| thread.clone()),
                None => thread.clone(),
            },
        };
        let remapped = document_anchors::remap_anchor(previous_body, &previous_anchor, next_body);
        let anchor_value = if remapped["anchor"].is_null() {
            previous_anchor.clone()
        } else {
            let anchor = &remapped["anchor"];
            json!({
                "quote": {
                    "exact": anchor["selectedText"],
                    "prefix": anchor["prefixText"],
                    "suffix": anchor["suffixText"],
                },
                "position": {
                    "normalizedStart": anchor["normalizedStart"],
                    "normalizedEnd": anchor["normalizedEnd"],
                    "markdownStart": anchor["markdownStart"],
                    "markdownEnd": anchor["markdownEnd"],
                },
            })
        };
        updates.push((
            thread_id,
            json!({
                "threadId": thread_id,
                "anchor": anchor_value,
                "anchorState": remapped["anchorState"],
                "anchorConfidence": remapped["anchorConfidence"],
                "anchorReason": remapped["anchorReason"],
            }),
        ));
    }
    state
        .store
        .remap_open_annotation_threads(company_id, &updates)
        .await
        .map_err(ApiError::from)?;
    Ok(())
}
