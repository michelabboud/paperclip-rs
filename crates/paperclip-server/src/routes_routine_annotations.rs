//! Routine description annotations (P11, migration 0065): the
//! seven annotation routes over a routine's description,
//! mirroring the case-document vertical in
//! `routes_case_annotations` with routine gates instead of
//! case gates. Handler order pin: signed-in (401) -> path id
//! (404) -> routine target (404) -> company gate (404/403) ->
//! agent assignee gate (403) -> body -> store -> activity.
//! Every op scopes by `(company, routine)` resolved from the
//! routine row — never the threadId alone.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use paperclip_domain::new_id;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::document_anchors;
use crate::error::ApiError;
use crate::routes_cases::{actor_values, body_object, reject_only_keys};
use crate::routes_mcp4::{
    ANNOTATION_REACTIONS, actor_run_id, annotation_actor_fields, parse_annotation_body,
    parse_annotation_selector, path_uuid, value_uuid,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/routines/{id}/description/annotations",
            get(list_routine_annotations).post(create_routine_annotation),
        )
        .route(
            "/api/routines/{id}/description/annotations/{threadId}",
            get(get_routine_annotation).patch(patch_routine_annotation),
        )
        .route(
            "/api/routines/{id}/description/annotations/{threadId}/comments",
            post(add_routine_annotation_comment),
        )
        .route(
            "/api/routines/{id}/description/annotations/{threadId}/comments/{commentId}/reactions/{reaction}",
            put(set_routine_annotation_reaction_present)
                .delete(set_routine_annotation_reaction_absent),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

struct RoutineTarget {
    company_id: Uuid,
    routine_id: Uuid,
    description: String,
    latest_revision_id: Option<Uuid>,
    latest_revision_number: i64,
}

/// Shared gate chain: signed-in -> path id -> routine target
/// -> company gate -> agent assignee gate.
async fn load_routine_target(
    state: &AppState,
    actor: &Actor,
    id_raw: &str,
    write: bool,
) -> Result<RoutineTarget, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let routine_id = path_uuid(id_raw)?;
    let row = state
        .store
        .get_routine_annotation_target(routine_id)
        .await
        .map_err(ApiError::from)?;
    let company_id = value_uuid(&row, "companyId")
        .ok_or_else(|| ApiError::internal("routine row missing companyId"))?;
    if write {
        actor.require_company(company_id)?;
    } else if !actor.can_access_company(company_id) {
        return Err(ApiError::resource_not_found());
    }
    let assignee_agent_id = value_uuid(&row, "assigneeAgentId");
    if let Actor::Agent { agent_id, .. } = actor
        && assignee_agent_id != Some(*agent_id)
    {
        return Err(ApiError::forbidden(
            "only the board or the assigned agent may do this",
        ));
    }
    Ok(RoutineTarget {
        company_id,
        routine_id,
        description: row
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        latest_revision_id: value_uuid(&row, "latestRevisionId"),
        latest_revision_number: row
            .get("latestRevisionNumber")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    })
}

async fn log_routine_annotation_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    routine_id: Uuid,
    action: &str,
    details: Value,
) {
    let (actor_type, user_id, agent_id) = actor_values(actor);
    let actor_id = user_id
        .clone()
        .or_else(|| agent_id.map(|id| id.to_string()))
        .unwrap_or_default();
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            "routine",
            &routine_id.to_string(),
            agent_id,
            actor_run_id(actor),
            &details,
        )
        .await
    {
        tracing::warn!(%err, "routine annotation activity log failed");
    }
}

async fn list_routine_annotations(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let target = load_routine_target(&state, &actor, &id, false).await?;
    let status = match query.get("status").map(String::as_str) {
        Some("resolved") => Some("resolved"),
        Some("all") => None,
        _ => Some("open"),
    };
    let include_comments = matches!(
        query.get("includeComments").map(String::as_str),
        Some("true" | "1")
    );
    let (_agent, _user, viewer_type, viewer_id) = annotation_actor_fields(&actor);
    let threads = state
        .store
        .list_routine_annotation_threads(
            target.company_id,
            target.routine_id,
            status,
            include_comments,
            viewer_type,
            &viewer_id,
        )
        .await
        .map_err(ApiError::from)?;
    json_response(StatusCode::OK, Value::Array(threads))
}

fn routine_comment_value(
    target: &RoutineTarget,
    thread_id: Uuid,
    body_text: &str,
    actor: &Actor,
) -> Value {
    let (agent_id, user_id, actor_type, _actor_id) = annotation_actor_fields(actor);
    json!({
        "id": new_id(),
        "companyId": target.company_id,
        "routineId": target.routine_id,
        "threadId": thread_id,
        "body": body_text,
        "authorType": actor_type,
        "authorAgentId": agent_id,
        "authorUserId": user_id,
        "createdByRunId": actor_run_id(actor),
    })
}

async fn create_routine_annotation(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let target = load_routine_target(&state, &actor, &id, true).await?;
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
    if target.latest_revision_id != Some(base_revision_id)
        || target.latest_revision_number != base_revision_number
    {
        return Err(ApiError::conflict(
            "Annotation anchor requires the current document revision",
        ));
    }
    let snapshot = document_anchors::verify_anchor(&target.description, &selector)?;
    let (agent_id, user_id, _actor_type, _actor_id) = annotation_actor_fields(&actor);
    let thread_id = new_id();
    let thread_value = json!({
        "id": thread_id,
        "companyId": target.company_id,
        "routineId": target.routine_id,
        "documentKey": "description",
        "status": "open",
        "anchorState": "active",
        "anchorConfidence": "exact",
        "originalRevisionId": target.latest_revision_id,
        "originalRevisionNumber": target.latest_revision_number,
        "currentRevisionId": target.latest_revision_id,
        "currentRevisionNumber": target.latest_revision_number,
        "anchorSelector": selector,
        "selectedText": snapshot["selectedText"],
        "prefixText": snapshot["prefixText"],
        "suffixText": snapshot["suffixText"],
        "normalizedStart": snapshot["normalizedStart"],
        "normalizedEnd": snapshot["normalizedEnd"],
        "markdownStart": snapshot["markdownStart"],
        "markdownEnd": snapshot["markdownEnd"],
        "createdByAgentId": agent_id,
        "createdByUserId": user_id,
        "createdByRunId": actor_run_id(&actor),
    });
    let comment_value = routine_comment_value(&target, thread_id, &comment_body, &actor);
    let thread = state
        .store
        .create_routine_annotation_thread(&thread_value, &comment_value)
        .await
        .map_err(ApiError::from)?;
    let comment_id = value_uuid(&comment_value, "id")
        .ok_or_else(|| ApiError::internal("generated comment id missing"))?;
    let quote: String = snapshot["selectedText"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(240)
        .collect();
    log_routine_annotation_activity(
        &state,
        &actor,
        target.company_id,
        target.routine_id,
        "routine.document_annotation_thread_created",
        json!({
            "key": "description",
            "documentKey": "description",
            "documentId": Value::Null,
            "threadId": thread_id,
            "commentId": comment_id,
            "revisionNumber": target.latest_revision_number,
            "quote": quote,
        }),
    )
    .await;
    json_response(StatusCode::CREATED, thread)
}

async fn load_routine_thread(
    state: &AppState,
    target: &RoutineTarget,
    actor_type: &str,
    viewer_id: &str,
    thread_raw: &str,
) -> Result<Value, ApiError> {
    let thread_id = path_uuid(thread_raw)?;
    state
        .store
        .get_routine_annotation_thread(
            target.company_id,
            target.routine_id,
            thread_id,
            actor_type,
            viewer_id,
        )
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Annotation thread not found"))
}

async fn get_routine_annotation(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, thread_id)): Path<(String, String)>,
) -> HandlerResult {
    let target = load_routine_target(&state, &actor, &id, false).await?;
    let (_a, _u, viewer_type, viewer_id) = annotation_actor_fields(&actor);
    let thread = load_routine_thread(&state, &target, viewer_type, &viewer_id, &thread_id).await?;
    json_response(StatusCode::OK, thread)
}

async fn add_routine_annotation_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, thread_raw)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let target = load_routine_target(&state, &actor, &id, true).await?;
    body_object(&body)?;
    reject_only_keys(&body, &["body", "issueCommentId"])?;
    let comment_body = parse_annotation_body(&body)?;
    let thread_id = path_uuid(&thread_raw)?;
    let comment_value = routine_comment_value(&target, thread_id, &comment_body, &actor);
    let comment = state
        .store
        .add_routine_annotation_comment(
            target.company_id,
            target.routine_id,
            thread_id,
            &comment_value,
        )
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Annotation thread not found"))?;
    let comment_id = value_uuid(&comment, "id")
        .ok_or_else(|| ApiError::internal("annotation comment row missing id"))?;
    let snippet: String = comment_body.chars().take(120).collect();
    log_routine_annotation_activity(
        &state,
        &actor,
        target.company_id,
        target.routine_id,
        "routine.document_annotation_comment_added",
        json!({
            "key": "description",
            "documentKey": "description",
            "threadId": thread_id,
            "commentId": comment_id,
            "bodySnippet": snippet,
        }),
    )
    .await;
    json_response(StatusCode::CREATED, comment)
}

async fn patch_routine_annotation(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, thread_raw)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let target = load_routine_target(&state, &actor, &id, true).await?;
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
    let thread_id = path_uuid(&thread_raw)?;
    let (agent_id, user_id, _kind, _actor_id) = annotation_actor_fields(&actor);
    let (updated, changed) = state
        .store
        .update_routine_annotation_thread_status(
            target.company_id,
            target.routine_id,
            thread_id,
            &status,
            agent_id,
            user_id.as_deref(),
        )
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Annotation thread not found"))?;
    if changed {
        log_routine_annotation_activity(
            &state,
            &actor,
            target.company_id,
            target.routine_id,
            if status == "resolved" {
                "routine.document_annotation_thread_resolved"
            } else {
                "routine.document_annotation_thread_reopened"
            },
            json!({
                "key": "description",
                "documentKey": "description",
                "documentId": Value::Null,
                "threadId": thread_id,
                "status": status,
            }),
        )
        .await;
    }
    json_response(StatusCode::OK, updated)
}

#[allow(clippy::too_many_arguments)]
async fn set_routine_annotation_reaction_inner(
    state: &AppState,
    actor: &Actor,
    id: &str,
    thread_raw: &str,
    comment_raw: &str,
    reaction_raw: &str,
    present: bool,
) -> HandlerResult {
    let target = load_routine_target(state, actor, id, true).await?;
    if !ANNOTATION_REACTIONS.contains(&reaction_raw) {
        return Err(ApiError::validation("Invalid reaction"));
    }
    let (_a, _u, viewer_type, viewer_id) = annotation_actor_fields(actor);
    let _thread = load_routine_thread(state, &target, viewer_type, &viewer_id, thread_raw).await?;
    let thread_id = path_uuid(thread_raw)?;
    let comment_id = path_uuid(comment_raw)?;
    let (_agent, _user, actor_type, actor_id) = annotation_actor_fields(actor);
    let (comment, changed) = state
        .store
        .set_routine_annotation_reaction(
            target.company_id,
            target.routine_id,
            thread_id,
            comment_id,
            reaction_raw,
            actor_type,
            &actor_id,
            present,
        )
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Annotation comment not found"))?;
    if changed {
        log_routine_annotation_activity(
            state,
            actor,
            target.company_id,
            target.routine_id,
            if present {
                "routine.document_annotation_comment_reaction_added"
            } else {
                "routine.document_annotation_comment_reaction_removed"
            },
            json!({
                "key": "description",
                "documentKey": "description",
                "documentId": Value::Null,
                "threadId": thread_id,
                "commentId": comment_id,
                "reaction": reaction_raw,
            }),
        )
        .await;
    }
    json_response(StatusCode::OK, comment)
}

async fn set_routine_annotation_reaction_present(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, thread_id, comment_id, reaction)): Path<(String, String, String, String)>,
) -> HandlerResult {
    set_routine_annotation_reaction_inner(
        &state,
        &actor,
        &id,
        &thread_id,
        &comment_id,
        &reaction,
        true,
    )
    .await
}

async fn set_routine_annotation_reaction_absent(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, thread_id, comment_id, reaction)): Path<(String, String, String, String)>,
) -> HandlerResult {
    set_routine_annotation_reaction_inner(
        &state,
        &actor,
        &id,
        &thread_id,
        &comment_id,
        &reaction,
        false,
    )
    .await
}

/// Recompute open routine-thread anchors after a routine
/// description write (pure remap per thread, then the pinned
/// remap op). No activity is logged here. Wired by the P10
/// routine-write routes; exported now for the remap test.
#[allow(dead_code)]
pub(crate) async fn remap_open_routine_annotations(
    state: &AppState,
    company_id: Uuid,
    routine_id: Uuid,
    next_revision_id: Option<Uuid>,
    next_revision_number: i64,
    previous_body: &str,
    next_body: &str,
) -> Result<(), ApiError> {
    let threads = state
        .store
        .list_open_routine_annotation_threads(company_id, routine_id)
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
            _ => json!({}),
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
        let fields = if remapped["anchor"].is_null() {
            json!({
                "selectedText": thread["selectedText"],
                "prefixText": thread["prefixText"],
                "suffixText": thread["suffixText"],
                "normalizedStart": thread["normalizedStart"],
                "normalizedEnd": thread["normalizedEnd"],
                "markdownStart": thread["markdownStart"],
                "markdownEnd": thread["markdownEnd"],
            })
        } else {
            remapped["anchor"].clone()
        };
        updates.push((
            thread_id,
            json!({
                "threadId": thread_id,
                "anchor": anchor_value,
                "selectedText": fields["selectedText"],
                "prefixText": fields["prefixText"],
                "suffixText": fields["suffixText"],
                "normalizedStart": fields["normalizedStart"],
                "normalizedEnd": fields["normalizedEnd"],
                "markdownStart": fields["markdownStart"],
                "markdownEnd": fields["markdownEnd"],
                "anchorState": remapped["anchorState"],
                "anchorConfidence": remapped["anchorConfidence"],
                "anchorReason": remapped["anchorReason"],
            }),
        ));
    }
    state
        .store
        .remap_open_routine_annotation_threads(
            company_id,
            routine_id,
            next_revision_id,
            next_revision_number,
            &updates,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use paperclip_domain::IssuePriority;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use sqlx::Row;
    use tower::ServiceExt;

    const DESC: &str = "Alpha bravo charlie delta echo";
    const STAMP: &str = "2026-01-01T00:00:00.000Z";

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-routine-annotations-test-{}-{}",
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
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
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

    fn session_user(user_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn viewer(user_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company_id],
            read_only_companies: vec![company_id],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(agent_id: Uuid, company_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id: "user-1".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn create_company(router: &Router, prefix: &str) -> Uuid {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        value_uuid(&company, "id").expect("company id")
    }

    async fn seed_agent(state: &AppState, company_id: Uuid, name: &str) -> Uuid {
        let id = new_id();
        sqlx::query(
            "INSERT INTO agents (id, company_id, name, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(name)
        .bind(STAMP)
        .bind(STAMP)
        .execute(state.store.pool())
        .await
        .expect("seed agent");
        id
    }

    /// Create a routine with `DESC` as revision 1 (the store
    /// target reads the revision row first). Returns
    /// `(routine_id, revision_id)`.
    async fn seed_routine(
        state: &AppState,
        company_id: Uuid,
        assignee: Option<Uuid>,
    ) -> (Uuid, Uuid) {
        let routine = state
            .store
            .create_routine(
                company_id,
                "Weekly sync",
                None,
                None,
                assignee,
                IssuePriority::Medium,
            )
            .await
            .expect("create routine");
        let routine_id = value_uuid(&routine, "id").expect("routine id");
        sqlx::query("UPDATE routines SET description = ? WHERE id = ?")
            .bind(DESC)
            .bind(routine_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("seed description");
        let revision_id = new_id();
        sqlx::query(
            "INSERT INTO routine_revisions \
                 (id, company_id, routine_id, revision_number, title, description, snapshot, created_at) \
             VALUES (?, ?, ?, 1, ?, ?, '{}', ?) \
             ON CONFLICT (routine_id, revision_number) DO UPDATE SET \
               id = excluded.id, description = excluded.description",
        )
        .bind(revision_id.to_string())
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind("Weekly sync")
        .bind(DESC)
        .bind(STAMP)
        .execute(state.store.pool())
        .await
        .expect("seed revision");
        (routine_id, revision_id)
    }

    fn selector() -> Value {
        json!({
            "quote": {
                "exact": "bravo charlie",
                "prefix": "Alpha ",
                "suffix": " delta",
            },
            "position": {
                "normalizedStart": 6,
                "normalizedEnd": 19,
                "markdownStart": 6,
                "markdownEnd": 19,
            },
        })
    }

    fn create_body(revision_id: Uuid, revision_number: i64) -> Value {
        json!({
            "baseRevisionId": revision_id,
            "baseRevisionNumber": revision_number,
            "selector": selector(),
            "body": "please fix this wording",
        })
    }

    async fn count_table(state: &AppState, sql: &'static str) -> i64 {
        let row = sqlx::query(sql)
            .fetch_one(state.store.pool())
            .await
            .expect("count query");
        row.try_get::<i64, _>("c").expect("count column")
    }

    async fn activity_count(state: &AppState, action: &str) -> i64 {
        let row = sqlx::query("SELECT COUNT(*) AS c FROM activity_log WHERE action = ?")
            .bind(action)
            .fetch_one(state.store.pool())
            .await
            .expect("activity count");
        row.try_get::<i64, _>("c").expect("count column")
    }

    async fn create_thread(
        state: &AppState,
        actor: Actor,
        routine_id: Uuid,
        revision_id: Uuid,
    ) -> (StatusCode, Value) {
        finish(
            create_routine_annotation(
                State(state.clone()),
                actor,
                Path(routine_id.to_string()),
                Json(create_body(revision_id, 1)),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn create_list_get_comment_resolve_and_reopen() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "RA").await;
        let (routine_id, revision_id) = seed_routine(&state, company_id, None).await;

        let (status, thread) = create_thread(&state, local_board(), routine_id, revision_id).await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        assert_eq!(thread["status"], "open");
        assert_eq!(thread["documentKey"], "description");
        assert_eq!(thread["documentId"], Value::Null);
        assert_eq!(thread["issueId"], Value::Null);
        assert_eq!(thread["routineId"], routine_id.to_string());
        assert_eq!(thread["selectedText"], "bravo charlie");
        assert_eq!(thread["comments"].as_array().map(Vec::len), Some(1));
        assert_eq!(thread["comments"][0]["body"], "please fix this wording");
        let thread_id = value_uuid(&thread, "id").expect("thread id");

        // List open with comments.
        let (status, list) = finish(
            list_routine_annotations(
                State(state.clone()),
                local_board(),
                Path(routine_id.to_string()),
                Query(HashMap::from([(
                    "includeComments".to_owned(),
                    "true".to_owned(),
                )])),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list.as_array().map(Vec::len), Some(1));
        assert_eq!(list[0]["comments"].as_array().map(Vec::len), Some(1));

        // List without comments omits the key; status=all sees it.
        let (status, list) = finish(
            list_routine_annotations(
                State(state.clone()),
                local_board(),
                Path(routine_id.to_string()),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert!(list[0].get("comments").is_none(), "{list}");

        // GET one carries comments.
        let (status, one) = finish(
            get_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), thread_id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{one}");
        assert_eq!(one["comments"].as_array().map(Vec::len), Some(1));

        // Comment bumps thread updatedAt (rewind first so the
        // stamp proves the bump deterministically).
        sqlx::query("UPDATE routine_annotation_threads SET updated_at = ? WHERE id = ?")
            .bind("2000-01-01T00:00:00.000Z")
            .bind(thread_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("rewind thread stamp");
        let (status, comment) = finish(
            add_routine_annotation_comment(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), thread_id.to_string())),
                Json(json!({ "body": "seconded" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{comment}");
        assert_eq!(comment["reactions"], json!([]));
        let (status, one) = finish(
            get_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), thread_id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{one}");
        assert_ne!(one["updatedAt"], "2000-01-01T00:00:00.000Z");
        assert_eq!(one["comments"].as_array().map(Vec::len), Some(2));

        // Resolve: 200 without comments, activity once.
        let (status, patched) = finish(
            patch_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), thread_id.to_string())),
                Json(json!({ "status": "resolved" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["status"], "resolved");
        assert_eq!(patched["resolvedByUserId"], "local-board");
        assert!(patched.get("comments").is_none(), "{patched}");
        assert_eq!(
            activity_count(&state, "routine.document_annotation_thread_resolved").await,
            1
        );
        // Re-resolve is a no-op status-wise: no second activity.
        let (status, _) = finish(
            patch_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), thread_id.to_string())),
                Json(json!({ "status": "resolved" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            activity_count(&state, "routine.document_annotation_thread_resolved").await,
            1
        );

        // Open list drops it; resolved list keeps it.
        for (filter, expected) in [("open", 0usize), ("resolved", 1usize)] {
            let (status, list) = finish(
                list_routine_annotations(
                    State(state.clone()),
                    local_board(),
                    Path(routine_id.to_string()),
                    Query(HashMap::from([("status".to_owned(), filter.to_owned())])),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{list}");
            assert_eq!(list.as_array().map(Vec::len), Some(expected), "{list}");
        }

        // Reopen clears the resolver stamps and logs once.
        let (status, patched) = finish(
            patch_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), thread_id.to_string())),
                Json(json!({ "status": "open" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["status"], "open");
        assert_eq!(patched["resolvedByUserId"], Value::Null);
        assert_eq!(patched["resolvedAt"], Value::Null);
        assert_eq!(
            activity_count(&state, "routine.document_annotation_thread_reopened").await,
            1
        );
        assert_eq!(
            activity_count(&state, "routine.document_annotation_thread_created").await,
            1
        );
        assert_eq!(
            activity_count(&state, "routine.document_annotation_comment_added").await,
            1
        );
    }

    #[tokio::test]
    async fn stale_revision_and_bad_anchors_are_refused() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "RB").await;
        let (routine_id, revision_id) = seed_routine(&state, company_id, None).await;

        // Wrong revision number.
        let (status, body) = finish(
            create_routine_annotation(
                State(state.clone()),
                local_board(),
                Path(routine_id.to_string()),
                Json(create_body(revision_id, 2)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Wrong revision id.
        let (status, body) = finish(
            create_routine_annotation(
                State(state.clone()),
                local_board(),
                Path(routine_id.to_string()),
                Json(create_body(new_id(), 1)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Quote that does not occur at the claimed position.
        let mut bad_quote = create_body(revision_id, 1);
        bad_quote["selector"]["quote"]["exact"] = json!("zebra stripes");
        let (status, body) = finish(
            create_routine_annotation(
                State(state.clone()),
                local_board(),
                Path(routine_id.to_string()),
                Json(bad_quote),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Correct quote, wrong position.
        let mut bad_position = create_body(revision_id, 1);
        bad_position["selector"]["position"]["normalizedStart"] = json!(0);
        bad_position["selector"]["position"]["normalizedEnd"] = json!(13);
        let (status, body) = finish(
            create_routine_annotation(
                State(state.clone()),
                local_board(),
                Path(routine_id.to_string()),
                Json(bad_position),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_threads"
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn bad_bodies_and_reactions_are_refused() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "RC").await;
        let (routine_id, revision_id) = seed_routine(&state, company_id, None).await;
        let (status, thread) = create_thread(&state, local_board(), routine_id, revision_id).await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        let thread_id = value_uuid(&thread, "id").expect("thread id");
        let comment_id = value_uuid(&thread["comments"][0], "id").expect("comment id");

        async fn create_status(state: &AppState, routine_id: Uuid, body: Value) -> StatusCode {
            finish(
                create_routine_annotation(
                    State(state.clone()),
                    local_board(),
                    Path(routine_id.to_string()),
                    Json(body),
                )
                .await,
            )
            .await
            .0
        }

        // Non-object body.
        assert_eq!(
            create_status(&state, routine_id, json!([])).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Unknown key.
        let mut unknown = create_body(revision_id, 1);
        unknown["bogus"] = json!(1);
        assert_eq!(
            create_status(&state, routine_id, unknown).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Missing baseRevisionId.
        let mut missing = create_body(revision_id, 1);
        missing
            .as_object_mut()
            .expect("object")
            .remove("baseRevisionId");
        assert_eq!(
            create_status(&state, routine_id, missing).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Malformed baseRevisionId.
        let mut malformed = create_body(revision_id, 1);
        malformed["baseRevisionId"] = json!("nope");
        assert_eq!(
            create_status(&state, routine_id, malformed).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Non-positive baseRevisionNumber.
        let zero = create_body(revision_id, 0);
        assert_eq!(
            create_status(&state, routine_id, zero).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Empty comment body.
        let mut empty = create_body(revision_id, 1);
        empty["body"] = json!("");
        assert_eq!(
            create_status(&state, routine_id, empty).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );

        // PATCH shape refusals.
        for body in [
            json!({}),
            json!({ "status": null }),
            json!({ "status": "bogus" }),
        ] {
            let (status, _) = finish(
                patch_routine_annotation(
                    State(state.clone()),
                    local_board(),
                    Path((routine_id.to_string(), thread_id.to_string())),
                    Json(body),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        // PATCH a missing (but well-formed) thread.
        let (status, body) = finish(
            patch_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), new_id().to_string())),
                Json(json!({ "status": "resolved" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Invalid reaction name.
        let (status, _) = finish(
            set_routine_annotation_reaction_present(
                State(state.clone()),
                local_board(),
                Path((
                    routine_id.to_string(),
                    thread_id.to_string(),
                    comment_id.to_string(),
                    "bogus".to_owned(),
                )),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Malformed path ids answer 404.
        let (status, _) = finish(
            list_routine_annotations(
                State(state.clone()),
                local_board(),
                Path("nope".to_owned()),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = finish(
            get_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), "nope".to_owned())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Nothing extra was written.
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_threads"
            )
            .await,
            1
        );
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_comments"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn reactions_are_idempotent_and_per_viewer() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "RD").await;
        let (routine_id, revision_id) = seed_routine(&state, company_id, None).await;
        let (status, thread) = create_thread(&state, local_board(), routine_id, revision_id).await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        let thread_id = value_uuid(&thread, "id").expect("thread id");
        let comment_id = value_uuid(&thread["comments"][0], "id").expect("comment id");
        let second_user = new_id();

        async fn react(
            state: &AppState,
            actor: Actor,
            routine_id: Uuid,
            thread_id: Uuid,
            comment_id: Uuid,
            present: bool,
        ) -> (StatusCode, Value) {
            let path = (
                routine_id.to_string(),
                thread_id.to_string(),
                comment_id.to_string(),
                "done".to_owned(),
            );
            if present {
                finish(
                    set_routine_annotation_reaction_present(
                        State(state.clone()),
                        actor,
                        Path(path),
                    )
                    .await,
                )
                .await
            } else {
                finish(
                    set_routine_annotation_reaction_absent(State(state.clone()), actor, Path(path))
                        .await,
                )
                .await
            }
        }

        // Board reacts: count 1, reactedByMe true for the board.
        let (status, comment) = react(
            &state,
            local_board(),
            routine_id,
            thread_id,
            comment_id,
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{comment}");
        assert_eq!(comment["reactions"].as_array().map(Vec::len), Some(1));
        assert_eq!(comment["reactions"][0]["reaction"], "done");
        assert_eq!(comment["reactions"][0]["count"], 1);
        assert_eq!(comment["reactions"][0]["reactedByMe"], true);
        assert_eq!(comment["reactions"][0]["actors"][0]["actorType"], "user");
        assert_eq!(comment["reactions"][0]["actors"][0]["agentId"], Value::Null);

        // Repeat PUT is idempotent and writes no second activity.
        let (status, comment) = react(
            &state,
            local_board(),
            routine_id,
            thread_id,
            comment_id,
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{comment}");
        assert_eq!(comment["reactions"][0]["count"], 1);
        assert_eq!(
            activity_count(&state, "routine.document_annotation_comment_reaction_added").await,
            1
        );

        // Second user reads reactedByMe=false, then reacts too.
        let (status, one) = finish(
            get_routine_annotation(
                State(state.clone()),
                session_user(second_user, company_id),
                Path((routine_id.to_string(), thread_id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{one}");
        assert_eq!(one["comments"][0]["reactions"][0]["reactedByMe"], false);
        let (status, comment) = react(
            &state,
            session_user(second_user, company_id),
            routine_id,
            thread_id,
            comment_id,
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{comment}");
        assert_eq!(comment["reactions"][0]["count"], 2);
        assert_eq!(comment["reactions"][0]["reactedByMe"], true);
        assert_eq!(
            activity_count(&state, "routine.document_annotation_comment_reaction_added").await,
            2
        );

        // Board removes once: activity once, second user's row stays.
        let (status, comment) = react(
            &state,
            local_board(),
            routine_id,
            thread_id,
            comment_id,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{comment}");
        assert_eq!(comment["reactions"][0]["count"], 1);
        assert_eq!(comment["reactions"][0]["reactedByMe"], false);
        let (status, comment) = react(
            &state,
            local_board(),
            routine_id,
            thread_id,
            comment_id,
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{comment}");
        assert_eq!(
            activity_count(
                &state,
                "routine.document_annotation_comment_reaction_removed"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn scoped_to_company_routine_and_thread() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "RE").await;
        let other_company = create_company(&router, "RF").await;
        let (routine_id, revision_id) = seed_routine(&state, company_id, None).await;
        let (sibling_id, sibling_revision) = seed_routine(&state, company_id, None).await;
        let (foreign_id, _foreign_revision) = seed_routine(&state, other_company, None).await;
        let member = session_user(new_id(), company_id);

        let (status, thread) = create_thread(&state, local_board(), routine_id, revision_id).await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        let thread_id = value_uuid(&thread, "id").expect("thread id");
        let comment_id = value_uuid(&thread["comments"][0], "id").expect("comment id");
        assert!(!sibling_revision.is_nil());

        // Cross-company routine answers 404 to a member of company one.
        let (status, _) = finish(
            list_routine_annotations(
                State(state.clone()),
                member.clone(),
                Path(foreign_id.to_string()),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Thread under a sibling routine answers 404.
        let (status, _) = finish(
            get_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((sibling_id.to_string(), thread_id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = finish(
            add_routine_annotation_comment(
                State(state.clone()),
                local_board(),
                Path((sibling_id.to_string(), thread_id.to_string())),
                Json(json!({ "body": "wrong routine" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Comment under a different thread of the same routine: 404.
        let (status, other) = create_thread(&state, local_board(), routine_id, revision_id).await;
        assert_eq!(status, StatusCode::CREATED, "{other}");
        let other_thread = value_uuid(&other, "id").expect("other thread id");
        let (status, _) = finish(
            set_routine_annotation_reaction_present(
                State(state.clone()),
                local_board(),
                Path((
                    routine_id.to_string(),
                    other_thread.to_string(),
                    comment_id.to_string(),
                    "done".to_owned(),
                )),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Nothing was written by the refused calls.
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_comments"
            )
            .await,
            2
        );
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_comment_reactions"
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn rights_refuse_signed_out_unassigned_and_viewers() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "RG").await;
        let other_company = create_company(&router, "RH").await;
        let assigned = seed_agent(&state, company_id, "Assigned").await;
        let unassigned = seed_agent(&state, company_id, "Other").await;
        let foreign = seed_agent(&state, other_company, "Foreign").await;
        let (routine_id, revision_id) = seed_routine(&state, company_id, Some(assigned)).await;

        // Signed out: 401 on reads and writes.
        let (status, _) = finish(
            list_routine_annotations(
                State(state.clone()),
                Actor::None,
                Path(routine_id.to_string()),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = create_thread(&state, Actor::None, routine_id, revision_id).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Unassigned agent of this company: 403 read and write.
        let (status, body) = finish(
            list_routine_annotations(
                State(state.clone()),
                agent_actor(unassigned, company_id),
                Path(routine_id.to_string()),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, _) = create_thread(
            &state,
            agent_actor(unassigned, company_id),
            routine_id,
            revision_id,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Assigned agent may write; authorship stamps the agent.
        let (status, thread) = create_thread(
            &state,
            agent_actor(assigned, company_id),
            routine_id,
            revision_id,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        assert_eq!(thread["comments"][0]["authorType"], "agent");
        assert_eq!(thread["comments"][0]["authorAgentId"], assigned.to_string());

        // Viewer: 200 on reads, 403 on writes.
        let viewer_actor = viewer(new_id(), company_id);
        let (status, _) = finish(
            list_routine_annotations(
                State(state.clone()),
                viewer_actor.clone(),
                Path(routine_id.to_string()),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) =
            create_thread(&state, viewer_actor.clone(), routine_id, revision_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let thread_id = value_uuid(&thread, "id").expect("thread id");
        let (status, _) = finish(
            patch_routine_annotation(
                State(state.clone()),
                viewer_actor,
                Path((routine_id.to_string(), thread_id.to_string())),
                Json(json!({ "status": "resolved" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Cross-company agent: 404 on reads and writes.
        let (status, _) = finish(
            list_routine_annotations(
                State(state.clone()),
                agent_actor(foreign, other_company),
                Path(routine_id.to_string()),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = create_thread(
            &state,
            agent_actor(foreign, other_company),
            routine_id,
            revision_id,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A plain member of the company may read and write.
        let (status, _) = finish(
            list_routine_annotations(
                State(state.clone()),
                session_user(new_id(), company_id),
                Path(routine_id.to_string()),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn remap_open_threads_on_description_update() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "RI").await;
        let (routine_id, revision_id) = seed_routine(&state, company_id, None).await;
        let (status, thread) = create_thread(&state, local_board(), routine_id, revision_id).await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        let open_id = value_uuid(&thread, "id").expect("open thread id");

        // A second, resolved thread must stay untouched by remap.
        let delta_body = json!({
            "baseRevisionId": revision_id,
            "baseRevisionNumber": 1,
            "selector": {
                "quote": { "exact": "delta echo", "prefix": "charlie ", "suffix": "" },
                "position": {
                    "normalizedStart": 20,
                    "normalizedEnd": 30,
                    "markdownStart": 20,
                    "markdownEnd": 30,
                },
            },
            "body": "resolved note",
        });
        let (status, resolved) = finish(
            create_routine_annotation(
                State(state.clone()),
                local_board(),
                Path(routine_id.to_string()),
                Json(delta_body),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{resolved}");
        let resolved_id = value_uuid(&resolved, "id").expect("resolved thread id");
        let (status, _) = finish(
            patch_routine_annotation(
                State(state.clone()),
                local_board(),
                Path((routine_id.to_string(), resolved_id.to_string())),
                Json(json!({ "status": "resolved" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Prepending three chars shifts the open thread only.
        let shifted = format!("00 {DESC}");
        remap_open_routine_annotations(
            &state,
            company_id,
            routine_id,
            Some(new_id()),
            2,
            DESC,
            &shifted,
        )
        .await
        .expect("remap shifted");
        let open = state
            .store
            .get_routine_annotation_thread(company_id, routine_id, open_id, "user", "")
            .await
            .expect("read open thread")
            .expect("open thread exists");
        assert_eq!(open["normalizedStart"], 9);
        assert_eq!(open["currentRevisionNumber"], 2);
        let resolved_after = state
            .store
            .get_routine_annotation_thread(company_id, routine_id, resolved_id, "user", "")
            .await
            .expect("read resolved thread")
            .expect("resolved thread exists");
        assert_eq!(resolved_after["normalizedStart"], 20);
        assert_eq!(resolved_after["currentRevisionNumber"], 1);

        // Removing the quoted text orphans the open thread.
        remap_open_routine_annotations(
            &state,
            company_id,
            routine_id,
            Some(new_id()),
            3,
            &shifted,
            "nothing relevant remains",
        )
        .await
        .expect("remap orphaned");
        let open = state
            .store
            .get_routine_annotation_thread(company_id, routine_id, open_id, "user", "")
            .await
            .expect("read orphaned thread")
            .expect("open thread exists");
        assert_eq!(open["anchorState"], "orphaned");
    }

    #[tokio::test]
    async fn deleting_routine_cascades_notes() {
        let (router, state) = setup().await;
        let company_id = create_company(&router, "RJ").await;
        let (routine_id, revision_id) = seed_routine(&state, company_id, None).await;
        let (status, thread) = create_thread(&state, local_board(), routine_id, revision_id).await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        let thread_id = value_uuid(&thread, "id").expect("thread id");
        let comment_id = value_uuid(&thread["comments"][0], "id").expect("comment id");
        let (status, _) = finish(
            set_routine_annotation_reaction_present(
                State(state.clone()),
                local_board(),
                Path((
                    routine_id.to_string(),
                    thread_id.to_string(),
                    comment_id.to_string(),
                    "done".to_owned(),
                )),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_threads"
            )
            .await,
            1
        );
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_comments"
            )
            .await,
            1
        );
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_comment_reactions"
            )
            .await,
            1
        );

        sqlx::query("DELETE FROM routines WHERE id = ?")
            .bind(routine_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("delete routine");

        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_threads"
            )
            .await,
            0
        );
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_comments"
            )
            .await,
            0
        );
        assert_eq!(
            count_table(
                &state,
                "SELECT COUNT(*) AS c FROM routine_annotation_comment_reactions"
            )
            .await,
            0
        );
    }
}
