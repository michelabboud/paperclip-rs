//! Phase 7 S2 MCP tranche-4 core routes (contract section 5):
//! issue documents (full read/write core + board locks IN-LITE)
//! and issue-thread interactions (create + list), plus Phase 8
//! S2 resolve/wake endpoints and S3 document follow-ups
//! (DELETE + agent locked-redirect; contract sections 4/5), plus
//! Phase 9 S2 evaluator pure widening and S3 annotation
//! vertical + reference sync (contract sections 4/5; store ops
//! per contract 2.5, migrations 0019/0020 from the DB lane).
//!
//! Integration: wired by INT in `lib.rs` (`pub mod routes_mcp4;`,
//! `app()` merge, `ROUTE_CATALOG` rows) over migrations
//! `0010_issue_documents.sql` / `0011_issue_thread_interactions.sql`.
//! Until Lane D lands those migrations this lane writes handlers
//! against the contract DDL (section 5.1) via raw SQL over
//! `Store::pool()` — the `routes_mcp3` precedent — with the DDL
//! fixture applied in the inline tests. When 0010/0011 register,
//! INT drops the fixture (the swap need is recorded in the lane
//! evidence); SQL text is unchanged.
//!
//! Auth (contract 5.2): every handler fetches the issue first, then
//! `actor.require_company(issue.company_id)` — cross-tenant answers
//! 404, never 403; malformed issue UUIDs answer 404. Key validation
//! runs AFTER the load. Authorship is always server-derived from the
//! `Actor`; body author fields are ignored. Document/interaction
//! writes are CORE-lite: board always; an agent only when it is the
//! issue assignee or the issue has no agent assignee (403 otherwise).
//! Document bodies are stored VERBATIM by decision (contract 5.2);
//! the caps are the abuse bound, and bodies never enter activity
//! details. `sourceTrust` is column-only, always NULL. Phase 8:
//! resolve endpoints run the server evaluator, a terminal-once
//! claim op, and a post-commit wake enqueue (sections 4.1–4.3);
//! deferred verbs/kinds (suggest-tasks effects, governed
//! branches) stay loud 422s, never stubbed. Phase 13 T3 added
//! `request_item_verdicts` submission (partial merges stay
//! pending). An agent records an answer given in a comment (P42).
//! Document DELETE is
//! board-only; an agent PUT on a locked document without
//! `baseRevisionId` redirects to the next free key (section 5).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use paperclip_db::board_events::EventActor;
use paperclip_db::task_questions::{Answered, NewAnswer};
use paperclip_db::worded_answers::{AnswerAt, AnswerFacts};
use paperclip_domain::{Issue, new_id, now};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::issue_change;
use crate::routes_privacy::note_change;
use crate::routes_program_posts::board_event_actor;
use crate::routes_tool_gateway_execution::{
    approve_action_request_inner, decline_action_request_inner,
};
use crate::services::attention::{is_governed, is_set};
use crate::services::attention_receipts::Handled;
use crate::services::task_wakes;
use crate::services::trust_preset::{
    Exposure, IssueTrustContext, LOW_TRUST_QUARANTINED_BODY, TrustDeny, is_low_trust_quarantined,
};

/// Phase 9 pure modules (contract 5.1/5.2): registered as
/// crate-root modules by INT (contract 2.1) and re-exported here
/// so existing `routes_mcp4::document_anchors` /
/// `routes_mcp4::issue_references` paths keep resolving.
pub use crate::document_anchors;
pub use crate::issue_references;
pub use crate::routes_catalog;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/issues/{id}/documents", get(list_documents))
        .route(
            "/api/issues/{id}/documents/{key}",
            get(get_document)
                .put(upsert_document)
                .delete(delete_document),
        )
        .route(
            "/api/issues/{id}/documents/{key}/revisions",
            get(list_document_revisions),
        )
        .route(
            "/api/issues/{id}/documents/{key}/revisions/{revisionId}",
            get(get_document_revision),
        )
        .route(
            "/api/issues/{id}/documents/{key}/revisions/{revisionId}/restore",
            post(restore_document_revision),
        )
        .route("/api/issues/{id}/documents/{key}/lock", post(lock_document))
        .route(
            "/api/issues/{id}/documents/{key}/unlock",
            post(unlock_document),
        )
        .route(
            "/api/issues/{id}/documents/{key}/annotations",
            get(list_annotations).post(create_annotation_thread),
        )
        .route(
            "/api/issues/{id}/documents/{key}/annotations/{threadId}",
            get(get_annotation_thread).patch(patch_annotation_thread),
        )
        .route(
            "/api/issues/{id}/documents/{key}/annotations/{threadId}/comments",
            post(add_annotation_comment),
        )
        .route(
            "/api/issues/{id}/documents/{key}/annotations/{threadId}/comments/{commentId}/reactions/{reaction}",
            put(set_annotation_reaction_present).delete(set_annotation_reaction_absent),
        )
        .route("/api/issues/{id}/related-work", get(get_related_work))
        .route(
            "/api/issues/{id}/interactions",
            get(list_interactions).post(create_interaction),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/accept",
            post(accept_interaction),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/reject",
            post(reject_interaction),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/resolve-from-comment",
            post(resolve_from_comment),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/respond",
            post(respond_interaction),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/withdraw",
            post(withdraw_interaction),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/dismiss",
            post(dismiss_interaction),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/skip",
            post(skip_interaction),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/cancel",
            post(cancel_interaction),
        )
        .route(
            "/api/issues/{id}/interactions/{interactionId}/verdicts",
            post(submit_interaction_verdicts),
        )
}

// -- helpers ---------------------------------------------------------------

fn db_err(err: sqlx::Error) -> ApiError {
    ApiError::from(paperclip_db::StoreError::Database(err))
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

fn created(value: Value) -> JsonResult {
    Ok((StatusCode::CREATED, Json(value)))
}

/// Path UUIDs: anything unparseable is 404 (no oracle about the shape).
pub(crate) fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

pub(crate) fn fmt_time(value: OffsetDateTime) -> String {
    // Canonical form matching the store (UTC, fixed millisecond
    // width, trailing Z): lexical order equals chronological order.
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

/// Server-derived authorship for writes: agents stamp their agent
/// id, board actors stamp their user id. Request-body author fields
/// are never consulted.
fn authorship(actor: &Actor) -> Result<(Option<Uuid>, Option<String>), ApiError> {
    match actor {
        Actor::Agent { agent_id, .. } => Ok((Some(*agent_id), None)),
        Actor::Board { .. } => Ok((None, Some(board_user_id(actor)))),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Best-effort activity write mirroring upstream `logActivity`
/// calls. The mutation is already committed when this runs, so a
/// failure is logged loudly and never converts success into an
/// error (a retry would duplicate the write). Details carry ids
/// only — never document bodies (contract 5.2).
pub(crate) async fn log_activity_best_effort(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    entity_type: &str,
    entity_id: Uuid,
    details: Value,
) {
    let (actor_type, actor_id, agent_id) = match actor {
        Actor::Agent { agent_id: own, .. } => ("agent", own.to_string(), Some(*own)),
        Actor::Board { .. } => ("user", board_user_id(actor), None),
        Actor::None => return,
    };
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            entity_type,
            &entity_id.to_string(),
            agent_id,
            actor.run_id(),
            &details,
        )
        .await
    {
        tracing::error!(%err, action, %entity_id, "mcp4 activity log failed");
    }
}

/// Fetch by id, then cross-company actors get 404 via
/// `require_company` (sibling pattern, e.g. `load_issue` in
/// `routes_mcp3`).
async fn load_issue(state: &AppState, actor: &Actor, id: Uuid) -> Result<Issue, ApiError> {
    let issue = state.store.get_issue(id).await?;
    crate::services::authorization::require_readable_issue(&state.store, actor, issue).await
}

fn row_text(row: &sqlx::any::AnyRow, column: &str) -> Result<String, ApiError> {
    row.try_get::<String, _>(column).map_err(db_err)
}

fn row_opt_text(row: &sqlx::any::AnyRow, column: &str) -> Result<Option<String>, ApiError> {
    row.try_get::<Option<String>, _>(column).map_err(db_err)
}

fn row_uuid(row: &sqlx::any::AnyRow, column: &str) -> Result<Uuid, ApiError> {
    let text = row_text(row, column)?;
    Uuid::parse_str(&text).map_err(|_| ApiError::internal("stored id is not a UUID"))
}

fn row_opt_uuid(row: &sqlx::any::AnyRow, column: &str) -> Result<Option<Uuid>, ApiError> {
    match row_opt_text(row, column)? {
        Some(text) => Uuid::parse_str(&text)
            .map(Some)
            .map_err(|_| ApiError::internal("stored id is not a UUID")),
        None => Ok(None),
    }
}

/// Character count (Unicode code points), matching upstream zod
/// `.length` semantics on trimmed strings.
fn char_count(text: &str) -> usize {
    text.chars().count()
}

fn validation(message: impl Into<String>) -> ApiError {
    ApiError::validation(message)
}

/// Document key: trim + lowercase, then 1-64 chars matching
/// `^[a-z0-9][a-z0-9_-]*$` (hand byte-scan; contract 5.2). Invalid
/// answers 422 — upstream splits 400 (route) / 422 (service); the
/// 422 keeps tranche consistency, recorded deviation.
pub(crate) fn normalize_key(raw: &str) -> Result<String, ApiError> {
    let normalized = raw.trim().to_lowercase();
    let mut chars = normalized.chars();
    let valid = match (chars.next(), normalized.chars().count()) {
        (Some(first), len) if (1..=64).contains(&len) => {
            (first.is_ascii_lowercase() || first.is_ascii_digit())
                && normalized
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        }
        _ => false,
    };
    if valid {
        Ok(normalized)
    } else {
        Err(validation("invalid document key"))
    }
}

/// Upstream `normalizeEscapedLineBreaks` (validators/text.ts): a
/// body with no real CR/LF recovers literal `\r\n`/`\n`/`\r`
/// escapes; a real multiline body is returned untouched.
fn normalize_multiline(raw: &str) -> String {
    if raw.contains('\n') || raw.contains('\r') {
        return raw.to_owned();
    }
    raw.replace("\\r\\n", "\n")
        .replace("\\n", "\n")
        .replace("\\r", "\n")
}

/// Optional nullable string field: absent/null -> None; a string is
/// trimmed and its trimmed length must be <= `max`; any other type
/// is 422. Returns the trimmed value (stored form for scalar
/// fields like title/summary).
fn opt_trimmed_field(body: &Value, field: &str, max: usize) -> Result<Option<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if char_count(trimmed) > max {
                return Err(validation(format!(
                    "field {field} exceeds {max} characters"
                )));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(validation(format!("field {field} must be a string"))),
    }
}

/// Optional nullable UUID field: absent/null -> None; a string must
/// parse as a UUID (after trim) else 422.
fn opt_uuid_field(body: &Value, field: &str) -> Result<Option<Uuid>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Uuid::parse_str(text.trim())
            .map(Some)
            .map_err(|_| validation(format!("field {field} must be a UUID"))),
        Some(_) => Err(validation(format!("field {field} must be a UUID"))),
    }
}

/// CORE-lite write gate (contract 5.2): board always; an agent only
/// when it is the issue's agent assignee or the issue has no agent
/// assignee. Runs after `load_issue` + `require_company`.
pub(crate) fn require_write_access(actor: &Actor, issue: &Issue) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { agent_id, .. } => {
            if issue.assignee_agent_id == Some(*agent_id) || issue.assignee_agent_id.is_none() {
                Ok(())
            } else {
                Err(ApiError::forbidden(
                    "agent is not the assignee of this issue",
                ))
            }
        }
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

// -- sourceTrust helpers (Phase 11 S1.3/S1.4) -------------------

fn trust_ctx(issue: &Issue) -> IssueTrustContext {
    IssueTrustContext {
        issue_id: issue.id,
        company_id: issue.company_id,
        project_id: issue.project_id,
    }
}

async fn document_exposure(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<Exposure, TrustDeny> {
    crate::services::trust_preset::reader_exposure(&state.store, actor, &trust_ctx(issue)).await
}

pub(crate) fn trust_forbidden(deny: TrustDeny) -> ApiError {
    ApiError::forbidden(deny.detail)
}

fn doc_quarantined(document: &DocumentRow) -> bool {
    match &document.source_trust {
        Some(text) => {
            let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
            crate::services::trust_preset::is_low_trust_quarantined(Some(&parsed))
        }
        None => false,
    }
}

/// Revision read decision (contract S1.4 point 2): the latest
/// revision follows the document stamp; non-latest revisions
/// re-derive the writer's state (user-authored reads raw;
/// cannot-derive withholds fail-closed; denied re-derive
/// withholds, never 403s mid-list).
async fn revision_redact(
    state: &AppState,
    issue: &Issue,
    document: &DocumentRow,
    revision: &RevisionRow,
    exposure: &Result<Exposure, TrustDeny>,
) -> bool {
    if document.latest_revision_id == Some(revision.id) {
        // Fail closed: a denied reader never sees the latest body
        // raw (the handlers also 403 denied readers outright).
        return match exposure {
            Ok(Exposure::Redact) => doc_quarantined(document),
            Ok(Exposure::Raw) => false,
            Err(_) => true,
        };
    }
    if revision.created_by_user_id.is_some() {
        // User-authored revisions read raw for resolved readers;
        // a denied reader is withheld fail-closed.
        return exposure.is_err();
    }
    match exposure {
        Err(_) => true,
        Ok(Exposure::Raw) => false,
        Ok(Exposure::Redact) => match revision.created_by_agent_id {
            Some(writer) => {
                let derived = crate::services::trust_preset::resolve_actor_source_trust_state(
                    &state.store,
                    &trust_ctx(issue),
                    &crate::services::trust_preset::SourceTrustActor {
                        agent_id: Some(writer),
                        run_id: revision.created_by_run_id,
                    },
                )
                .await;
                match derived {
                    Ok(state_) => !matches!(
                        state_,
                        crate::services::trust_preset::ActorSourceTrustState::Standard
                    ),
                    Err(_) => true,
                }
            }
            None => true,
        },
    }
}

fn redact_revision_value(mut value: Value, redact: bool) -> Value {
    if redact && let Some(map) = value.as_object_mut() {
        map.insert(
            "body".to_owned(),
            Value::String(LOW_TRUST_QUARANTINED_BODY.to_owned()),
        );
        map.insert("title".to_owned(), Value::Null);
    }
    value
}

fn redact_thread_comments(value: &Value, exposure: Exposure, document_quarantined: bool) -> Value {
    if exposure != Exposure::Redact {
        return value.clone();
    }
    let mut out = value.clone();
    if document_quarantined && let Some(map) = out.as_object_mut() {
        // The selector excerpts are verbatim document text: a
        // redacted reader must not recover the quarantined body
        // through quote/prefix/suffix/anchorSelector.
        for key in ["quote", "prefix", "suffix", "anchorSelector"] {
            if let Some(slot) = map.get_mut(key) {
                *slot = Value::Null;
            }
        }
    }
    if let Some(comments) = out
        .as_object_mut()
        .and_then(|map| map.get_mut("comments"))
        .and_then(Value::as_array_mut)
    {
        for comment in comments.iter_mut() {
            *comment = crate::services::trust_preset::sanitize_quarantined_comment(comment);
        }
    }
    out
}

// -- documents -------------------------------------------------------------

const SYSTEM_KEYS: [&str; 2] = ["continuation-summary", "pipeline-case-body"];

struct DocumentRow {
    id: Uuid,
    company_id: Uuid,
    issue_id: Uuid,
    key: String,
    title: Option<String>,
    format: String,
    latest_body: String,
    latest_revision_id: Option<Uuid>,
    latest_revision_number: i64,
    created_by_agent_id: Option<Uuid>,
    created_by_user_id: Option<String>,
    updated_by_agent_id: Option<Uuid>,
    updated_by_user_id: Option<String>,
    locked_at: Option<String>,
    locked_by_agent_id: Option<Uuid>,
    locked_by_user_id: Option<String>,
    source_trust: Option<String>,
    created_at: String,
    updated_at: String,
}

impl DocumentRow {
    /// Upstream `mapIssueDocumentRow` shape (contract 5.2).
    /// `sourceTrust` is column-only in CORE (always NULL); a stored
    /// JSON text, if one ever appears, is returned parsed.
    fn to_value(&self) -> Value {
        let source_trust: Value = match &self.source_trust {
            Some(text) => serde_json::from_str(text).unwrap_or(Value::Null),
            None => Value::Null,
        };
        json!({
            "id": self.id,
            "companyId": self.company_id,
            "issueId": self.issue_id,
            "key": self.key,
            "title": self.title,
            "format": self.format,
            "body": self.latest_body,
            "latestRevisionId": self.latest_revision_id,
            "latestRevisionNumber": self.latest_revision_number,
            "createdByAgentId": self.created_by_agent_id,
            "createdByUserId": self.created_by_user_id,
            "updatedByAgentId": self.updated_by_agent_id,
            "updatedByUserId": self.updated_by_user_id,
            "lockedAt": self.locked_at,
            "lockedByAgentId": self.locked_by_agent_id,
            "lockedByUserId": self.locked_by_user_id,
            "sourceTrust": source_trust,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
        })
    }
}

fn document_from_row(row: &sqlx::any::AnyRow) -> Result<DocumentRow, ApiError> {
    Ok(DocumentRow {
        id: row_uuid(row, "id")?,
        company_id: row_uuid(row, "company_id")?,
        issue_id: row_uuid(row, "issue_id")?,
        key: row_text(row, "key")?,
        title: row_opt_text(row, "title")?,
        format: row_text(row, "format")?,
        latest_body: row_text(row, "latest_body")?,
        latest_revision_id: row_opt_uuid(row, "latest_revision_id")?,
        latest_revision_number: row
            .try_get::<i64, _>("latest_revision_number")
            .map_err(db_err)?,
        created_by_agent_id: row_opt_uuid(row, "created_by_agent_id")?,
        created_by_user_id: row_opt_text(row, "created_by_user_id")?,
        updated_by_agent_id: row_opt_uuid(row, "updated_by_agent_id")?,
        updated_by_user_id: row_opt_text(row, "updated_by_user_id")?,
        locked_at: row_opt_text(row, "locked_at")?,
        locked_by_agent_id: row_opt_uuid(row, "locked_by_agent_id")?,
        locked_by_user_id: row_opt_text(row, "locked_by_user_id")?,
        source_trust: row_opt_text(row, "source_trust")?,
        created_at: row_text(row, "created_at")?,
        updated_at: row_text(row, "updated_at")?,
    })
}

const DOCUMENT_SELECT: &str = "SELECT d.id AS id, d.company_id AS company_id, \
     idoc.issue_id AS issue_id, idoc.key AS key, d.title AS title, \
     d.format AS format, d.latest_body AS latest_body, \
     d.latest_revision_id AS latest_revision_id, \
     d.latest_revision_number AS latest_revision_number, \
     d.created_by_agent_id AS created_by_agent_id, \
     d.created_by_user_id AS created_by_user_id, \
     d.updated_by_agent_id AS updated_by_agent_id, \
     d.updated_by_user_id AS updated_by_user_id, \
     d.locked_at AS locked_at, d.locked_by_agent_id AS locked_by_agent_id, \
     d.locked_by_user_id AS locked_by_user_id, d.source_trust AS source_trust, \
     d.created_at AS created_at, d.updated_at AS updated_at \
     FROM issue_documents idoc JOIN documents d ON d.id = idoc.document_id";

struct RevisionRow {
    id: Uuid,
    company_id: Uuid,
    document_id: Uuid,
    issue_id: Uuid,
    key: String,
    revision_number: i64,
    title: Option<String>,
    format: String,
    body: String,
    change_summary: Option<String>,
    created_by_agent_id: Option<Uuid>,
    created_by_user_id: Option<String>,
    created_by_run_id: Option<Uuid>,
    created_at: String,
}

impl RevisionRow {
    fn to_value(&self, is_latest: Option<bool>) -> Value {
        let mut value = json!({
            "id": self.id,
            "companyId": self.company_id,
            "documentId": self.document_id,
            "issueId": self.issue_id,
            "key": self.key,
            "revisionNumber": self.revision_number,
            "title": self.title,
            "format": self.format,
            "body": self.body,
            "changeSummary": self.change_summary,
            "createdByAgentId": self.created_by_agent_id,
            "createdByUserId": self.created_by_user_id,
            "createdByRunId": self.created_by_run_id,
            "createdAt": self.created_at,
        });
        if let Some(latest) = is_latest {
            value["isLatest"] = json!(latest);
        }
        value
    }
}

fn revision_from_row(row: &sqlx::any::AnyRow) -> Result<RevisionRow, ApiError> {
    Ok(RevisionRow {
        id: row_uuid(row, "id")?,
        company_id: row_uuid(row, "company_id")?,
        document_id: row_uuid(row, "document_id")?,
        issue_id: row_uuid(row, "issue_id")?,
        key: row_text(row, "key")?,
        revision_number: row.try_get::<i64, _>("revision_number").map_err(db_err)?,
        title: row_opt_text(row, "title")?,
        format: row_text(row, "format")?,
        body: row_text(row, "body")?,
        change_summary: row_opt_text(row, "change_summary")?,
        created_by_agent_id: row_opt_uuid(row, "created_by_agent_id")?,
        created_by_user_id: row_opt_text(row, "created_by_user_id")?,
        created_by_run_id: row_opt_uuid(row, "created_by_run_id")?,
        created_at: row_text(row, "created_at")?,
    })
}

const REVISION_SELECT: &str = "SELECT r.id AS id, r.company_id AS company_id, \
     r.document_id AS document_id, idoc.issue_id AS issue_id, idoc.key AS key, \
     r.revision_number AS revision_number, r.title AS title, r.format AS format, \
     r.body AS body, r.change_summary AS change_summary, \
     r.created_by_agent_id AS created_by_agent_id, \
     r.created_by_user_id AS created_by_user_id, \
     r.created_by_run_id AS created_by_run_id, r.created_at AS created_at \
     FROM document_revisions r \
     JOIN issue_documents idoc ON idoc.document_id = r.document_id";

async fn fetch_document<'e, E>(
    executor: E,
    company_id: Uuid,
    issue_id: Uuid,
    key: &str,
) -> Result<Option<DocumentRow>, ApiError>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(DOCUMENT_SELECT);
    builder
        .push(" WHERE idoc.company_id = ")
        .push_bind(company_id.to_string())
        .push(" AND idoc.issue_id = ")
        .push_bind(issue_id.to_string())
        .push(" AND idoc.key = ")
        .push_bind(key.to_owned());
    let row = builder
        .build()
        .fetch_optional(executor)
        .await
        .map_err(db_err)?;
    match row {
        Some(row) => Ok(Some(document_from_row(&row)?)),
        None => Ok(None),
    }
}

async fn fetch_document_required(
    state: &AppState,
    issue: &Issue,
    key: &str,
) -> Result<DocumentRow, ApiError> {
    fetch_document(state.store.pool(), issue.company_id, issue.id, key)
        .await?
        .ok_or_else(|| ApiError::not_found("document not found"))
}

async fn fetch_revision<'e, E>(
    executor: E,
    company_id: Uuid,
    document_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<RevisionRow>, ApiError>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(REVISION_SELECT);
    builder
        .push(" WHERE r.company_id = ")
        .push_bind(company_id.to_string())
        .push(" AND r.document_id = ")
        .push_bind(document_id.to_string())
        .push(" AND r.id = ")
        .push_bind(revision_id.to_string());
    let row = builder
        .build()
        .fetch_optional(executor)
        .await
        .map_err(db_err)?;
    match row {
        Some(row) => Ok(Some(revision_from_row(&row)?)),
        None => Ok(None),
    }
}

/// Stale-target expiry, IN-lite (contract 5.2): after a successful
/// document PUT/restore, pending confirmation/checkbox rows whose
/// payload target names this key on this issue with a superseded
/// revisionId flip to `expired` with a `stale_target` result.
/// Pending verdicts rows flip on their PAYLOAD-level target only
/// (per-item targets stay out), carrying their existing result
/// items. Runs on the caller's transaction connection; target
/// parsing is read-tolerant (unparseable payloads are skipped,
/// never fatal).
/// `current_revision_id == None` is the Phase 8 document-DELETE
/// case (section 5.1): every parsed target revision is stale.
async fn flip_stale_targets(
    conn: &mut sqlx::AnyConnection,
    issue: &Issue,
    key: &str,
    current_revision_id: Option<Uuid>,
    actor: &Actor,
    stamp: &str,
) -> Result<(), ApiError> {
    let rows = sqlx::query(
        "SELECT id, kind, payload, result FROM issue_thread_interactions \
         WHERE company_id = ? AND issue_id = ? AND status = 'pending' \
           AND kind IN ('request_confirmation', 'request_checkbox_confirmation', \
                        'request_item_verdicts')",
    )
    .bind(issue.company_id.to_string())
    .bind(issue.id.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let (actor_agent, actor_user) = authorship(actor)?;
    // It tells whom the agent worked for.
    let actor_run = match actor {
        Actor::Agent { run_id, .. } => run_id.map(|id| id.to_string()),
        _ => None,
    };
    for row in &rows {
        let payload: Value = match serde_json::from_str(&row_text(row, "payload")?) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Some(target) = payload.get("target").filter(|t| t.is_object()) else {
            continue;
        };
        if target.get("type").and_then(Value::as_str) != Some("issue_document") {
            continue;
        }
        // Target keys are stored normalized on write (see create
        // validation); compare trimmed+lowercased defensively.
        let target_key = target
            .get("key")
            .and_then(Value::as_str)
            .map(|k| k.trim().to_lowercase());
        if target_key.as_deref() != Some(key) {
            continue;
        }
        let target_issue = match target.get("issueId") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => match Uuid::parse_str(text.trim()) {
                Ok(parsed) => Some(parsed),
                Err(_) => continue,
            },
            Some(_) => continue,
        };
        if target_issue.is_some_and(|id| id != issue.id) {
            continue;
        }
        let target_revision = match target.get("revisionId").and_then(Value::as_str) {
            Some(text) => match Uuid::parse_str(text.trim()) {
                Ok(parsed) => parsed,
                Err(_) => continue,
            },
            None => continue,
        };
        if Some(target_revision) == current_revision_id {
            continue;
        }
        let interaction_id = row_uuid(row, "id")?;
        let result = if row_text(row, "kind")?.as_str() == "request_item_verdicts" {
            let existing_items = row_opt_text(row, "result")?
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| value.get("items").cloned())
                .filter(|items| items.is_array())
                .unwrap_or_else(|| json!([]));
            json!({
                "version": 1,
                "outcome": "stale_target",
                "complete": false,
                "items": existing_items,
                "staleTarget": target.clone(),
            })
        } else {
            json!({
                "version": 1,
                "outcome": "stale_target",
                "staleTarget": target.clone(),
            })
        };
        sqlx::query(
            "UPDATE issue_thread_interactions SET status = 'expired', result = ?, \
             resolved_by_agent_id = ?, resolved_by_run_id = ?, resolved_by_user_id = ?, \
             resolved_at = ?, updated_at = ? WHERE id = ? AND status = 'pending'",
        )
        .bind(result.to_string())
        .bind(actor_agent.map(|id| id.to_string()))
        .bind(actor_run.clone())
        .bind(actor_user.clone())
        .bind(stamp)
        .bind(stamp)
        .bind(interaction_id.to_string())
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

// -- document read handlers --------------------------------------------------

/// Scoped document list with trust redaction (W2-08
/// step 1), optionally including system keys.
pub(crate) async fn read_issue_documents(
    state: &AppState,
    issue: &Issue,
    exposure: Exposure,
    include_system: bool,
) -> Result<Vec<Value>, ApiError> {
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(DOCUMENT_SELECT);
    builder
        .push(" WHERE idoc.company_id = ")
        .push_bind(issue.company_id.to_string())
        .push(" AND idoc.issue_id = ")
        .push_bind(issue.id.to_string())
        .push(" ORDER BY idoc.key ASC, d.updated_at DESC, d.id ASC");
    let rows = builder
        .build()
        .fetch_all(state.store.pool())
        .await
        .map_err(db_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let document = document_from_row(row)?;
        if !include_system && SYSTEM_KEYS.contains(&document.key.as_str()) {
            continue;
        }
        out.push(crate::services::trust_preset::redact_document_value(
            &document.to_value(),
            exposure == Exposure::Redact,
        ));
    }
    Ok(out)
}

/// The documents of this key on these tasks, as they are stored. Without
/// their bodies these are empty.
pub(crate) async fn read_documents_of(
    state: &AppState,
    company: Uuid,
    tasks: &[Uuid],
    key: &str,
    with_body: bool,
) -> Result<Vec<Value>, ApiError> {
    let columns = if with_body {
        DOCUMENT_SELECT.to_owned()
    } else {
        DOCUMENT_SELECT.replace("d.latest_body AS", "'' AS")
    };
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(columns);
    builder
        .push(" WHERE idoc.company_id = ")
        .push_bind(company.to_string())
        .push(" AND idoc.key = ")
        .push_bind(key.to_owned())
        .push(" AND idoc.issue_id IN (");
    let mut ids = builder.separated(", ");
    for task in tasks {
        ids.push_bind(task.to_string());
    }
    builder.push(")");
    let rows = builder.build().fetch_all(state.store.pool()).await;
    let rows = rows.map_err(db_err)?;
    let read = rows.iter().map(document_from_row);
    read.map(|row| Ok(row?.to_value())).collect()
}

async fn list_documents(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let exposure = document_exposure(&state, &actor, &issue)
        .await
        .map_err(trust_forbidden)?;
    let include_system = query.get("includeSystem").map(String::as_str) == Some("true");
    let out = read_issue_documents(&state, &issue, exposure, include_system).await?;
    ok(Value::Array(out))
}

async fn get_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    let document = fetch_document_required(&state, &issue, &key).await?;
    let exposure = document_exposure(&state, &actor, &issue)
        .await
        .map_err(trust_forbidden)?;
    ok(crate::services::trust_preset::redact_document_value(
        &document.to_value(),
        exposure == Exposure::Redact,
    ))
}

async fn list_document_revisions(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    // Upstream parity: revisions of a missing document answer
    // 200 [] (no existence check), unlike single-document GET.
    let Some(document) =
        fetch_document(state.store.pool(), issue.company_id, issue.id, &key).await?
    else {
        return ok(Value::Array(Vec::new()));
    };
    // Bodies included, no limit — upstream parity (contract 5.2,
    // unbounded-bodies risk recorded in contract section 10).
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(REVISION_SELECT);
    builder
        .push(" WHERE r.company_id = ")
        .push_bind(issue.company_id.to_string())
        .push(" AND r.document_id = ")
        .push_bind(document.id.to_string())
        .push(" ORDER BY r.revision_number DESC");
    let rows = builder
        .build()
        .fetch_all(state.store.pool())
        .await
        .map_err(db_err)?;
    // Denied readers answer 403 exactly like document reads:
    // never a raw (or placeholder) revision list.
    let exposure = document_exposure(&state, &actor, &issue)
        .await
        .map_err(trust_forbidden)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let revision = revision_from_row(row)?;
        let redact = revision_redact(&state, &issue, &document, &revision, &Ok(exposure)).await;
        out.push(redact_revision_value(revision.to_value(None), redact));
    }
    ok(Value::Array(out))
}

async fn get_document_revision(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, revision_id)): Path<(String, String, String)>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    let document = fetch_document_required(&state, &issue, &key).await?;
    let revision_id = path_uuid(&revision_id)?;
    let revision = fetch_revision(
        state.store.pool(),
        issue.company_id,
        document.id,
        revision_id,
    )
    .await?
    .ok_or_else(|| ApiError::not_found("document revision not found"))?;
    let is_latest = document.latest_revision_id == Some(revision.id);
    // Denied readers answer 403 exactly like document reads.
    let exposure = document_exposure(&state, &actor, &issue)
        .await
        .map_err(trust_forbidden)?;
    let redact = revision_redact(&state, &issue, &document, &revision, &Ok(exposure)).await;
    ok(redact_revision_value(
        revision.to_value(Some(is_latest)),
        redact,
    ))
}

// -- document write handlers -------------------------------------------------

/// In characters.
pub(crate) const LONGEST_DOCUMENT: usize = 524_288;

struct UpsertInput {
    title: Option<String>,
    body: String,
    change_summary: Option<String>,
    base_revision_id: Option<Uuid>,
}

/// PUT body validation (contract 5.2, all 422): format required and
/// only `markdown`; body required string <=524288 chars AFTER
/// multiline normalization; title/changeSummary optional nullable
/// trimmed caps (title fully replaced each PUT, absent = null);
/// baseRevisionId optional nullable UUID. Unknown fields ignored.
fn parse_upsert(body: &Value) -> Result<UpsertInput, ApiError> {
    match body.get("format") {
        Some(Value::String(format)) if format == "markdown" => {}
        _ => return Err(validation("field format must be \"markdown\"")),
    }
    let raw_body = match body.get("body") {
        Some(Value::String(text)) => text.clone(),
        _ => return Err(validation("missing or invalid required field: body")),
    };
    let normalized = normalize_multiline(&raw_body);
    if char_count(&normalized) > LONGEST_DOCUMENT {
        return Err(validation("field body exceeds 524288 characters"));
    }
    Ok(UpsertInput {
        title: opt_trimmed_field(body, "title", 200)?,
        body: normalized,
        change_summary: opt_trimmed_field(body, "changeSummary", 500)?,
        base_revision_id: opt_uuid_field(body, "baseRevisionId")?,
    })
}

/// Insert a brand-new document (documents row + revision 1 +
/// issue_documents link) under `key`, then flip stale targets for
/// that key. Shared by the create arm and the Phase 8 agent
/// locked-redirect arm (contract 5.2). A concurrent same-key
/// create surfaces as 409 from the issue_documents unique index.
#[allow(clippy::too_many_arguments)]
async fn create_document_row(
    tx: &mut sqlx::AnyConnection,
    issue: &Issue,
    key: &str,
    input: &UpsertInput,
    actor: &Actor,
    actor_agent: Option<Uuid>,
    actor_user: &Option<String>,
    stamp: &str,
    source_trust: &Option<String>,
    created_by_run_id: Option<Uuid>,
) -> Result<(Uuid, Uuid), ApiError> {
    let document_id = new_id();
    let revision_id = new_id();
    sqlx::query(
        "INSERT INTO documents (id, company_id, title, format, latest_body, \
         latest_revision_id, latest_revision_number, created_by_agent_id, \
         created_by_user_id, updated_by_agent_id, updated_by_user_id, \
         locked_at, locked_by_agent_id, locked_by_user_id, source_trust, \
         created_at, updated_at) \
         VALUES (?, ?, ?, 'markdown', ?, ?, 1, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?, ?)",
    )
    .bind(document_id.to_string())
    .bind(issue.company_id.to_string())
    .bind(input.title.clone())
    .bind(input.body.clone())
    .bind(revision_id.to_string())
    .bind(actor_agent.map(|v| v.to_string()))
    .bind(actor_user.clone())
    .bind(actor_agent.map(|v| v.to_string()))
    .bind(actor_user.clone())
    .bind(source_trust.clone())
    .bind(stamp)
    .bind(stamp)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    insert_revision_row(
        tx,
        RevisionInsert {
            id: revision_id,
            company_id: issue.company_id,
            document_id,
            revision_number: 1,
            title: input.title.clone(),
            format: "markdown".to_owned(),
            body: input.body.clone(),
            change_summary: input.change_summary.clone(),
            actor_agent,
            actor_user: actor_user.clone(),
            created_by_run_id,
            stamp,
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(issue.company_id.to_string())
    .bind(issue.id.to_string())
    .bind(document_id.to_string())
    .bind(key.to_owned())
    .bind(stamp)
    .bind(stamp)
    .execute(&mut *tx)
    .await
    .map_err(|err| match err {
        sqlx::Error::Database(db) if db.is_unique_violation() => ApiError::conflict(
            "document was created concurrently; re-GET and retry with baseRevisionId",
        ),
        other => db_err(other),
    })?;
    flip_stale_targets(tx, issue, key, Some(revision_id), actor, stamp).await?;
    Ok((document_id, revision_id))
}

async fn upsert_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    // Order (contract 5.2): load -> key -> validation -> write gate
    // -> locked -> baseRevision (inside the transaction).
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    if body.as_object().is_none() {
        return Err(validation("request body must be a JSON object"));
    }
    let input = parse_upsert(&body)?;
    require_write_access(&actor, &issue)?;
    let (actor_agent, actor_user) = authorship(&actor)?;
    // sourceTrust stamping (Phase 11 S1.3): server-derived only;
    // body `sourceTrust`/`createdByRunId` keys are never read.
    let write_trust = crate::services::trust_preset::resolve_document_write_source_trust(
        &state.store,
        &trust_ctx(&issue),
        &actor,
    )
    .await
    .map_err(trust_forbidden)?;
    let source_trust_text = write_trust.source_trust.as_ref().map(|v| v.to_string());
    let stamp = fmt_time(now());
    let mut tx = state.store.begin_write().await?;
    let existing = fetch_document(&mut *tx, issue.company_id, issue.id, &key).await?;
    // Previous body for annotation remap (Phase 9 contract
    // 5.1); stays None on create, where remap is skipped.
    let mut previous_body: Option<String> = None;
    // Tuple: (document_id, revision_number, is_create,
    // effective_key, redirected_from_locked_key).
    let (document_id, revision_number, is_create, effective_key, redirected_from) = match &existing
    {
        None => {
            if input.base_revision_id.is_some() {
                return Err(ApiError::conflict(
                    "baseRevisionId supplied for a document that does not exist",
                ));
            }
            let (document_id, _revision_id) = create_document_row(
                &mut tx,
                &issue,
                &key,
                &input,
                &actor,
                actor_agent,
                &actor_user,
                &stamp,
                &source_trust_text,
                write_trust.created_by_run_id,
            )
            .await?;
            (document_id, 1_i64, true, key.clone(), None)
        }
        Some(document) => {
            if document.locked_at.is_some() {
                // Phase 8 contract 5.2: an agent PUT on a locked
                // document WITHOUT baseRevisionId redirects to
                // the next free key (key-2, key-3, key-4; bounded
                // retries 3, then 409). Board locked, and agent
                // locked WITH baseRevisionId, stay 409.
                let agent_redirect =
                    matches!(actor, Actor::Agent { .. }) && input.base_revision_id.is_none();
                if !agent_redirect {
                    return Err(ApiError::conflict("document is locked"));
                }
                let mut created_redirect = None;
                for suffix in 2..=4_i64 {
                    let candidate = match normalize_key(&format!("{key}-{suffix}")) {
                        Ok(candidate) => candidate,
                        Err(_) => continue,
                    };
                    if fetch_document(&mut *tx, issue.company_id, issue.id, &candidate)
                        .await?
                        .is_some()
                    {
                        continue;
                    }
                    match create_document_row(
                        &mut tx,
                        &issue,
                        &candidate,
                        &input,
                        &actor,
                        actor_agent,
                        &actor_user,
                        &stamp,
                        &source_trust_text,
                        write_trust.created_by_run_id,
                    )
                    .await
                    {
                        Ok((document_id, _revision_id)) => {
                            created_redirect = Some((document_id, candidate));
                            break;
                        }
                        Err(err) if err.status() == StatusCode::CONFLICT => continue,
                        Err(err) => return Err(err),
                    }
                }
                let Some((document_id, candidate)) = created_redirect else {
                    return Err(ApiError::conflict(
                        "document is locked and no free redirect key is available",
                    ));
                };
                (document_id, 1_i64, true, candidate, Some(key.clone()))
            } else {
                let base = match input.base_revision_id {
                    Some(base) => base,
                    None => {
                        return Err(ApiError::conflict(
                            "baseRevisionId is required to update this document",
                        ));
                    }
                };
                if Some(base) != document.latest_revision_id {
                    return Err(ApiError::conflict(
                        "document was updated by someone else; re-GET before writing",
                    ));
                }
                previous_body = Some(document.latest_body.clone());
                let revision_id = new_id();
                let revision_number = document.latest_revision_number + 1;
                insert_revision_row(
                    &mut tx,
                    RevisionInsert {
                        id: revision_id,
                        company_id: issue.company_id,
                        document_id: document.id,
                        revision_number,
                        title: input.title.clone(),
                        format: "markdown".to_owned(),
                        body: input.body.clone(),
                        change_summary: input.change_summary.clone(),
                        actor_agent,
                        actor_user: actor_user.clone(),
                        created_by_run_id: write_trust.created_by_run_id,
                        stamp: &stamp,
                    },
                )
                .await?;
                let updated = sqlx::query(
                    "UPDATE documents SET title = ?, format = 'markdown', latest_body = ?, \
                 latest_revision_id = ?, latest_revision_number = ?, \
                 updated_by_agent_id = ?, updated_by_user_id = ?, source_trust = ?, \
                 updated_at = ? \
                 WHERE id = ? AND company_id = ? AND latest_revision_id = ?",
                )
                .bind(input.title.clone())
                .bind(input.body.clone())
                .bind(revision_id.to_string())
                .bind(revision_number)
                .bind(actor_agent.map(|v| v.to_string()))
                .bind(actor_user.clone())
                .bind(source_trust_text.clone())
                .bind(&stamp)
                .bind(document.id.to_string())
                .bind(issue.company_id.to_string())
                .bind(base.to_string())
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                // CAS guard above: a concurrent writer that moved latest
                // first makes this update match zero rows. Answer 409
                // and let the tx drop roll back the inserted revision
                // (an orphan revision would wedge every later write).
                if updated.rows_affected() != 1 {
                    return Err(ApiError::conflict(
                        "document was updated by someone else; re-GET before writing",
                    ));
                }
                flip_stale_targets(&mut tx, &issue, &key, Some(revision_id), &actor, &stamp)
                    .await?;
                (document.id, revision_number, false, key.clone(), None)
            }
        }
    };
    tx.commit().await.map_err(db_err)?;
    let document = fetch_document_required(&state, &issue, &effective_key).await?;
    debug_assert_eq!(document.id, document_id);
    // Phase 9 contract 5.1/5.2 hooks (post-commit, loud on
    // failure): remap open annotation anchors on update only,
    // and sync document references on every PUT.
    if !is_create && let Some(previous) = &previous_body {
        remap_open_annotations(&state, &issue, document_id, previous, &input.body).await?;
    }
    sync_reference_source(
        &state,
        issue.company_id,
        issue.id,
        "document",
        &document_id.to_string(),
        Some(&effective_key),
        &input.body,
    )
    .await?;
    let mut activity_details = json!({
        "key": effective_key,
        "documentId": document_id,
        "revisionNumber": revision_number,
    });
    if let Some(from) = &redirected_from {
        activity_details["redirectedFromLockedDocument"] = json!(from);
    }
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        if is_create {
            "issue.document_created"
        } else {
            "issue.document_updated"
        },
        "issue",
        issue.id,
        activity_details,
    )
    .await;
    let mut response_value = document.to_value();
    if let Some(from) = &redirected_from {
        response_value["redirectedFromLockedDocument"] = json!(from);
    }
    if is_create {
        created(response_value)
    } else {
        ok(response_value)
    }
}

/// Materialize (or sync) the stable review document for an
/// attachment-backed work product (W2-05 step 5). Returns
/// `(created, document DTO)`: true only when this call created
/// the document; revision appends and idempotent no-ops are
/// false. The product row is locked in-transaction and
/// compared with the input snapshot; a changed or vanished
/// product answers 409 `document changed while building
/// review`, a changed locked document answers 409 `document
/// is locked`, and an identical document is a no-op 200 even
/// when locked. Post-commit annotation/reference hooks are
/// log-and-swallow.
pub(crate) async fn ensure_work_product_review_document(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    product: &Value,
    body: &str,
    uploader_agent_id: Option<Uuid>,
    uploader_user_id: Option<&str>,
) -> Result<(bool, Value), ApiError> {
    let product_id = product
        .get("id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("internal server error"))?;
    let key = normalize_key(&format!("artifact-review-{product_id}"))?;
    let title = product
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let product_trust = product.get("sourceTrust").cloned().unwrap_or(Value::Null);
    let trust_text: Option<String> = if product_trust.is_null() {
        None
    } else {
        Some(product_trust.to_string())
    };
    let product_run = product
        .get("createdByRunId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok());
    let stamp = fmt_time(now());
    let uploader_user: Option<String> = uploader_user_id.map(str::to_owned);
    let changed_conflict = || ApiError::conflict("document changed while building review");
    let identical = |doc: &DocumentRow| {
        doc.latest_body == body
            && doc.title == title
            && doc.format == "markdown"
            && doc.source_trust == trust_text
            && doc.updated_by_agent_id == uploader_agent_id
            && doc.updated_by_user_id == uploader_user
    };
    let mut tx = state.store.begin_write().await?;
    let locked_product = state
        .store
        .lock_work_product_review_source(&mut tx, issue.company_id, issue.id, product_id)
        .await?;
    let Some(locked_product) = locked_product else {
        return Err(changed_conflict());
    };
    if locked_product != *product {
        return Err(changed_conflict());
    }
    let existing = fetch_document(&mut *tx, issue.company_id, issue.id, &key).await?;
    let mut is_create = false;
    let mut previous_body: Option<String> = None;
    let revision_number: i64;
    match existing {
        None => {
            let input = UpsertInput {
                title: title.clone(),
                body: body.to_owned(),
                change_summary: Some(
                    "Materialized from the Markdown work product attachment".to_owned(),
                ),
                base_revision_id: None,
            };
            match create_document_row(
                &mut tx,
                issue,
                &key,
                &input,
                actor,
                uploader_agent_id,
                &uploader_user,
                &stamp,
                &trust_text,
                product_run,
            )
            .await
            {
                Ok(_) => {
                    is_create = true;
                    revision_number = 1;
                }
                Err(err) if err.status() == StatusCode::CONFLICT => {
                    drop(tx);
                    let reloaded = fetch_document_required(state, issue, &key).await?;
                    if identical(&reloaded) {
                        return Ok((false, reloaded.to_value()));
                    }
                    return Err(changed_conflict());
                }
                Err(err) => return Err(err),
            }
        }
        Some(document) => {
            if identical(&document) {
                return Ok((false, document.to_value()));
            }
            if document.locked_at.is_some() {
                return Err(ApiError::conflict("document is locked"));
            }
            previous_body = Some(document.latest_body.clone());
            let revision_id = new_id();
            let next_number = document.latest_revision_number + 1;
            let inserted = insert_revision_row(
                &mut tx,
                RevisionInsert {
                    id: revision_id,
                    company_id: issue.company_id,
                    document_id: document.id,
                    revision_number: next_number,
                    title: title.clone(),
                    format: "markdown".to_owned(),
                    body: body.to_owned(),
                    change_summary: Some("Synced from the work product attachment".to_owned()),
                    actor_agent: uploader_agent_id,
                    actor_user: uploader_user.clone(),
                    created_by_run_id: product_run,
                    stamp: &stamp,
                },
            )
            .await;
            if inserted.is_err() {
                drop(tx);
                let reloaded = fetch_document_required(state, issue, &key).await?;
                if identical(&reloaded) {
                    return Ok((false, reloaded.to_value()));
                }
                return Err(changed_conflict());
            }
            let updated = sqlx::query(
                "UPDATE documents SET title = ?, format = 'markdown', latest_body = ?, \
                 latest_revision_id = ?, latest_revision_number = ?, \
                 updated_by_agent_id = ?, updated_by_user_id = ?, source_trust = ?, \
                 updated_at = ? \
                 WHERE id = ? AND company_id = ? AND latest_revision_id = ?",
            )
            .bind(title.clone())
            .bind(body.to_owned())
            .bind(revision_id.to_string())
            .bind(next_number)
            .bind(uploader_agent_id.map(|v| v.to_string()))
            .bind(uploader_user.clone())
            .bind(trust_text.clone())
            .bind(&stamp)
            .bind(document.id.to_string())
            .bind(issue.company_id.to_string())
            .bind(document.latest_revision_id.map(|v| v.to_string()))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            if updated.rows_affected() != 1 {
                drop(tx);
                let reloaded = fetch_document_required(state, issue, &key).await?;
                if identical(&reloaded) {
                    return Ok((false, reloaded.to_value()));
                }
                return Err(changed_conflict());
            }
            flip_stale_targets(&mut tx, issue, &key, Some(revision_id), actor, &stamp).await?;
            revision_number = next_number;
        }
    }
    tx.commit().await.map_err(db_err)?;
    let document = fetch_document_required(state, issue, &key).await?;
    if !is_create
        && let Some(previous) = &previous_body
        && let Err(err) = remap_open_annotations(state, issue, document.id, previous, body).await
    {
        tracing::warn!(error = %err, "work product review annotation remap failed");
    }
    if let Err(err) = sync_reference_source(
        state,
        issue.company_id,
        issue.id,
        "document",
        &document.id.to_string(),
        Some(&key),
        body,
    )
    .await
    {
        tracing::warn!(error = %err, "work product review reference sync failed");
    }
    log_activity_best_effort(
        state,
        actor,
        issue.company_id,
        if is_create {
            "issue.document_created"
        } else {
            "issue.document_updated"
        },
        "issue",
        issue.id,
        json!({
            "key": key,
            "documentId": document.id,
            "title": document.title,
            "format": "markdown",
            "revisionNumber": revision_number,
            "workProductId": product_id,
            "artifactReviewDocument": true,
        }),
    )
    .await;
    Ok((is_create, document.to_value()))
}

struct RevisionInsert<'a> {
    id: Uuid,
    company_id: Uuid,
    document_id: Uuid,
    revision_number: i64,
    title: Option<String>,
    format: String,
    body: String,
    change_summary: Option<String>,
    actor_agent: Option<Uuid>,
    actor_user: Option<String>,
    created_by_run_id: Option<Uuid>,
    stamp: &'a str,
}

/// Revision rows are immutable; `created_by_run_id` stays NULL in
/// CORE (contract 5.1; Phase 8 did not pin revision run stamping).
async fn insert_revision_row(
    conn: &mut sqlx::AnyConnection,
    insert: RevisionInsert<'_>,
) -> Result<(), ApiError> {
    sqlx::query(
        "INSERT INTO document_revisions (id, company_id, document_id, revision_number, \
         title, format, body, change_summary, created_by_agent_id, created_by_user_id, \
         created_by_run_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(insert.id.to_string())
    .bind(insert.company_id.to_string())
    .bind(insert.document_id.to_string())
    .bind(insert.revision_number)
    .bind(insert.title)
    .bind(insert.format)
    .bind(insert.body)
    .bind(insert.change_summary)
    .bind(insert.actor_agent.map(|v| v.to_string()))
    .bind(insert.actor_user)
    .bind(insert.created_by_run_id.map(|v| v.to_string()))
    .bind(insert.stamp)
    .execute(&mut *conn)
    .await
    .map_err(|err| match err {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            ApiError::conflict("document was updated concurrently; re-GET and retry")
        }
        other => db_err(other),
    })?;
    Ok(())
}

/// Restore (contract 5.2): body must be a JSON object (`{}` upstream
/// parity); 404 doc/revision mismatch; 409 if the revision is
/// already latest or the document is locked; else a NEW revision
/// copying the source title/format/body with
/// `changeSummary='Restored from revision {n}'`, denormalized
/// latest pointers updated, 200 document.
async fn restore_document_revision(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, revision_id)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    if body.as_object().is_none() {
        return Err(validation("request body must be a JSON object"));
    }
    require_write_access(&actor, &issue)?;
    let revision_id = path_uuid(&revision_id)?;
    let document = fetch_document_required(&state, &issue, &key).await?;
    if document.locked_at.is_some() {
        return Err(ApiError::conflict("document is locked"));
    }
    let source = fetch_revision(
        state.store.pool(),
        issue.company_id,
        document.id,
        revision_id,
    )
    .await?
    .ok_or_else(|| ApiError::not_found("document revision not found"))?;
    if document.latest_revision_id == Some(source.id) {
        return Err(ApiError::conflict(
            "revision is already the latest revision",
        ));
    }
    let (restoring_agent, restoring_user) = authorship(&actor)?;
    // sourceTrust restore (Phase 11 S1.3): actor trust via the
    // write path; board/standard restorers of an agent revision
    // resolve original-author state; preserve-original provenance
    // when the restorer carries no stamp (upstream port).
    let restoring_run = match &actor {
        Actor::Agent { run_id, .. } => *run_id,
        _ => None,
    };
    let restore_trust = crate::services::trust_preset::resolve_restore_source_trust(
        &state.store,
        &trust_ctx(&issue),
        restoring_agent,
        restoring_user,
        restoring_run,
        source.created_by_agent_id,
        source.created_by_run_id,
    )
    .await
    .map_err(trust_forbidden)?;
    let actor_agent = restore_trust.revision_agent_id;
    let actor_user = restore_trust.revision_user_id.clone();
    let restore_run_id = restore_trust.revision_run_id;
    let restore_source_trust = restore_trust.source_trust.as_ref().map(|v| v.to_string());
    let stamp = fmt_time(now());
    let new_revision_id = new_id();
    let change_summary = format!("Restored from revision {}", source.revision_number);
    let mut tx = state.store.begin_write().await?;
    // Re-read inside the tx: the pre-tx locked/latest checks can go
    // stale before this point, and the revision number must be
    // computed from the in-tx latest so a concurrent write loses
    // with 409 (below) instead of a unique-violation 500.
    let current = fetch_document(&mut *tx, issue.company_id, issue.id, &key)
        .await?
        .ok_or_else(|| ApiError::not_found("document not found"))?;
    if current.locked_at.is_some() {
        return Err(ApiError::conflict("document is locked"));
    }
    if current.latest_revision_id == Some(source.id) {
        return Err(ApiError::conflict(
            "revision is already the latest revision",
        ));
    }
    let previous_body = current.latest_body.clone();
    let revision_number = current.latest_revision_number + 1;
    insert_revision_row(
        &mut tx,
        RevisionInsert {
            id: new_revision_id,
            company_id: issue.company_id,
            document_id: document.id,
            revision_number,
            title: source.title.clone(),
            format: source.format.clone(),
            body: source.body.clone(),
            change_summary: Some(change_summary),
            actor_agent,
            actor_user: actor_user.clone(),
            created_by_run_id: restore_run_id,
            stamp: &stamp,
        },
    )
    .await?;
    let updated = sqlx::query(
        "UPDATE documents SET title = ?, format = ?, latest_body = ?, \
         latest_revision_id = ?, latest_revision_number = ?, \
         updated_by_agent_id = ?, updated_by_user_id = ?, source_trust = ?, \
         updated_at = ? \
         WHERE id = ? AND company_id = ? AND latest_revision_number = ?",
    )
    .bind(source.title.clone())
    .bind(source.format.clone())
    .bind(source.body.clone())
    .bind(new_revision_id.to_string())
    .bind(revision_number)
    .bind(actor_agent.map(|v| v.to_string()))
    .bind(actor_user.clone())
    .bind(restore_source_trust.clone())
    .bind(&stamp)
    .bind(document.id.to_string())
    .bind(issue.company_id.to_string())
    .bind(current.latest_revision_number)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    if updated.rows_affected() != 1 {
        return Err(ApiError::conflict(
            "document was updated concurrently; re-GET and retry",
        ));
    }
    flip_stale_targets(&mut tx, &issue, &key, Some(new_revision_id), &actor, &stamp).await?;
    tx.commit().await.map_err(db_err)?;
    let restored = fetch_document_required(&state, &issue, &key).await?;
    // Phase 9 contract 5.1/5.2 hooks: remap open anchors onto
    // the restored body and sync document references.
    remap_open_annotations(&state, &issue, document.id, &previous_body, &source.body).await?;
    sync_reference_source(
        &state,
        issue.company_id,
        issue.id,
        "document",
        &document.id.to_string(),
        Some(&key),
        &source.body,
    )
    .await?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        "issue.document_restored",
        "issue",
        issue.id,
        json!({
            "key": key,
            "documentId": document.id,
            "revisionNumber": revision_number,
            "restoredFromRevisionId": source.id,
            "restoredFromRevisionNumber": source.revision_number,
        }),
    )
    .await;
    // Reader-relative redaction on the response too: a standard
    // restorer must not receive the quarantined body it restored
    // (the stored document re-quarantines; only the echo redacts).
    let exposure = document_exposure(&state, &actor, &issue)
        .await
        .map_err(trust_forbidden)?;
    ok(crate::services::trust_preset::redact_document_value(
        &restored.to_value(),
        exposure == Exposure::Redact,
    ))
}

/// Board-only lock IN-LITE (contract 5.2): lock sets
/// `locked_at`/by-actor, unlock clears; an idempotent no-change
/// returns the document 200. (Phase 8 adds the agent
/// locked-redirect in `upsert_document` and `delete_document`.)
async fn lock_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
) -> JsonResult {
    set_document_lock(state, actor, id, key, true).await
}

async fn unlock_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
) -> JsonResult {
    set_document_lock(state, actor, id, key, false).await
}

async fn set_document_lock(
    state: AppState,
    actor: Actor,
    id: String,
    raw_key: String,
    lock: bool,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&raw_key)?;
    actor.require_board()?;
    let document = fetch_document_required(&state, &issue, &key).await?;
    let is_locked = document.locked_at.is_some();
    if is_locked == lock {
        return ok(document.to_value());
    }
    let (actor_agent, actor_user) = authorship(&actor)?;
    let stamp = fmt_time(now());
    if lock {
        sqlx::query(
            "UPDATE documents SET locked_at = ?, locked_by_agent_id = ?, \
             locked_by_user_id = ?, updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(&stamp)
        .bind(actor_agent.map(|v| v.to_string()))
        .bind(actor_user)
        .bind(&stamp)
        .bind(document.id.to_string())
        .bind(issue.company_id.to_string())
        .execute(state.store.pool())
        .await
        .map_err(db_err)?;
    } else {
        sqlx::query(
            "UPDATE documents SET locked_at = NULL, locked_by_agent_id = NULL, \
             locked_by_user_id = NULL, updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(&stamp)
        .bind(document.id.to_string())
        .bind(issue.company_id.to_string())
        .execute(state.store.pool())
        .await
        .map_err(db_err)?;
    }
    let updated = fetch_document_required(&state, &issue, &key).await?;
    ok(updated.to_value())
}

/// DELETE document (Phase 8 contract 5.1): board-only gate BEFORE
/// the load (agent 403 / anonymous 401); missing key 404; locked
/// 409. One tx deletes revisions + link + document row and flips
/// stale confirmation targets with a null current revision.
/// Cross-company answers 404 via the load. No wake.
async fn delete_document(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
) -> JsonResult {
    actor.require_board()?;
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    let stamp = fmt_time(now());
    let mut tx = state.store.begin_write().await?;
    let document = fetch_document(&mut *tx, issue.company_id, issue.id, &key)
        .await?
        .ok_or_else(|| ApiError::not_found("document not found"))?;
    if document.locked_at.is_some() {
        return Err(ApiError::conflict("document is locked"));
    }
    sqlx::query("DELETE FROM document_revisions WHERE document_id = ? AND company_id = ?")
        .bind(document.id.to_string())
        .bind(issue.company_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sqlx::query("DELETE FROM issue_documents WHERE company_id = ? AND issue_id = ? AND key = ?")
        .bind(issue.company_id.to_string())
        .bind(issue.id.to_string())
        .bind(key.clone())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    sqlx::query("DELETE FROM documents WHERE id = ? AND company_id = ?")
        .bind(document.id.to_string())
        .bind(issue.company_id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    flip_stale_targets(&mut tx, &issue, &key, None, &actor, &stamp).await?;
    tx.commit().await.map_err(db_err)?;
    // Phase 9 contract 5.2: delete this document's reference
    // source rows (empty-text replace for the same tuple).
    sync_reference_source(
        &state,
        issue.company_id,
        issue.id,
        "document",
        &document.id.to_string(),
        Some(&key),
        "",
    )
    .await?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        "issue.document_deleted",
        "issue",
        issue.id,
        json!({ "key": key, "documentId": document.id }),
    )
    .await;
    ok(json!({ "ok": true }))
}

// -- document annotations (Phase 9 AV1, contract 5.1) -------------------------
//
// Issue-owner only. Authorship is server-derived; body author
// fields are unknown keys (422). Comment `source_trust` is
// always written NULL (contract 5.1/5.3 — resolver deferred).

pub(crate) const ANNOTATION_REACTIONS: [&str; 4] = ["done", "check", "thumbs_up", "question"];

fn reject_unknown_keys(body: &Value, allowed: &[&str]) -> Result<(), ApiError> {
    if let Some(object) = body.as_object() {
        for key in object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(validation(format!("unknown field: {key}")));
            }
        }
    }
    Ok(())
}

/// Annotation comment body (upstream `multilineTextSchema` +
/// 1..=20000): escaped line breaks normalized, then length in
/// characters (house `char_count` convention).
pub(crate) fn parse_annotation_body(body: &Value) -> Result<String, ApiError> {
    let raw = match body.get("body") {
        Some(Value::String(text)) => text.clone(),
        _ => return Err(validation("missing or invalid required field: body")),
    };
    let normalized = normalize_multiline(&raw);
    let count = char_count(&normalized);
    if count == 0 || count > 20_000 {
        return Err(validation("field body must be 1..20000 characters"));
    }
    Ok(normalized)
}

fn parse_annotation_position(value: &Value) -> Result<Value, ApiError> {
    let invalid = || validation("invalid anchor selector position");
    let object = value.as_object().ok_or_else(invalid)?;
    reject_unknown_keys(
        value,
        &[
            "normalizedStart",
            "normalizedEnd",
            "markdownStart",
            "markdownEnd",
        ],
    )?;
    let mut numbers = Vec::new();
    for field in [
        "normalizedStart",
        "normalizedEnd",
        "markdownStart",
        "markdownEnd",
    ] {
        let number = object
            .get(field)
            .and_then(Value::as_i64)
            .filter(|number| *number >= 0)
            .ok_or_else(invalid)?;
        numbers.push(number);
    }
    let _ = object;
    if numbers[1] <= numbers[0] || numbers[3] <= numbers[2] {
        return Err(invalid());
    }
    Ok(json!({
        "normalizedStart": numbers[0],
        "normalizedEnd": numbers[1],
        "markdownStart": numbers[2],
        "markdownEnd": numbers[3],
    }))
}

/// Strict selector parse (upstream zod schemas): quote exact
/// 1..=10000 chars, prefix/suffix <=1000 (default ""), position
/// four non-negative integers with end > start.
pub(crate) fn parse_annotation_selector(body: &Value) -> Result<Value, ApiError> {
    let selector = body
        .get("selector")
        .ok_or_else(|| validation("missing or invalid required field: selector"))?;
    reject_unknown_keys(selector, &["quote", "position"])?;
    let quote = selector
        .get("quote")
        .ok_or_else(|| validation("invalid anchor selector quote"))?;
    reject_unknown_keys(quote, &["exact", "prefix", "suffix"])?;
    let exact = quote
        .get("exact")
        .and_then(Value::as_str)
        .ok_or_else(|| validation("invalid anchor selector quote"))?;
    if exact.is_empty() || char_count(exact) > 10_000 {
        return Err(validation("invalid anchor selector quote"));
    }
    let bounded = |field: &str| -> Result<String, ApiError> {
        match quote.get(field) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(text)) if char_count(text) <= 1_000 => Ok(text.clone()),
            _ => Err(validation("invalid anchor selector quote")),
        }
    };
    let position = selector
        .get("position")
        .ok_or_else(|| validation("invalid anchor selector position"))?;
    Ok(json!({
        "quote": {
            "exact": exact,
            "prefix": bounded("prefix")?,
            "suffix": bounded("suffix")?,
        },
        "position": parse_annotation_position(position)?,
    }))
}

fn parse_linked_comment_id(body: &Value) -> Result<Option<Uuid>, ApiError> {
    opt_uuid_field(body, "issueCommentId")
}

/// @upstream `assertLinkedIssueComment`: a supplied link must be
/// a live comment on this issue, else 422.
async fn assert_linked_issue_comment(
    state: &AppState,
    company_id: Uuid,
    issue_id: Uuid,
    linked: Option<Uuid>,
) -> Result<Option<Uuid>, ApiError> {
    let Some(comment_id) = linked else {
        return Ok(None);
    };
    let row = sqlx::query(
        "SELECT issue_id AS issue_id FROM issue_comments \
         WHERE id = ? AND company_id = ? AND deleted_at IS NULL",
    )
    .bind(comment_id.to_string())
    .bind(company_id.to_string())
    .fetch_optional(state.store.pool())
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Err(validation("Linked issue comment must belong to this issue"));
    };
    if row_uuid(&row, "issue_id")? != issue_id {
        return Err(validation("Linked issue comment must belong to this issue"));
    }
    Ok(Some(comment_id))
}

pub(crate) fn actor_run_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Agent { run_id, .. } => *run_id,
        _ => None,
    }
}

/// `(agent_id, user_id, actor_type, actor_id)` for annotation
/// writes; board user id uses the house `board_user_id` form.
pub(crate) fn annotation_actor_fields(
    actor: &Actor,
) -> (Option<Uuid>, Option<String>, &'static str, String) {
    match actor {
        Actor::Agent { agent_id, .. } => (Some(*agent_id), None, "agent", agent_id.to_string()),
        Actor::Board { .. } => (
            None,
            Some(board_user_id(actor)),
            "user",
            board_user_id(actor),
        ),
        Actor::None => (None, None, "user", String::new()),
    }
}

pub(crate) fn value_uuid(value: &Value, field: &str) -> Option<Uuid> {
    value
        .get(field)
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text.trim()).ok())
}

/// Fetch one thread scoped to this issue+document. The store op
/// is company-scoped; mismatched issue/document ids (when the
/// projection carries them) answer 404 like cross-company.
async fn load_annotation_thread(
    state: &AppState,
    issue: &Issue,
    document: &DocumentRow,
    thread_raw: &str,
) -> Result<Value, ApiError> {
    let thread_id = path_uuid(thread_raw)?;
    let thread = state
        .store
        .get_annotation_thread(issue.company_id, thread_id)
        .await
        .map_err(ApiError::from)?;
    if let Some(scoped) = value_uuid(&thread, "issueId")
        && scoped != issue.id
    {
        return Err(ApiError::not_found("Annotation thread not found"));
    }
    if let Some(scoped) = value_uuid(&thread, "documentId")
        && scoped != document.id
    {
        return Err(ApiError::not_found("Annotation thread not found"));
    }
    Ok(thread)
}

async fn load_issue_and_document(
    state: &AppState,
    actor: &Actor,
    issue_raw: &str,
    key_raw: &str,
) -> Result<(Issue, DocumentRow), ApiError> {
    let issue = load_issue(state, actor, path_uuid(issue_raw)?).await?;
    let key = normalize_key(key_raw)?;
    let document = fetch_document_required(state, &issue, &key).await?;
    Ok((issue, document))
}

/// Reference-sync one source through the pure extractor + the
/// pinned replace op (contract 5.2). Resolution of identifiers
/// to issue ids is server-side SQL here; the op never invents
/// targets. Empty text deletes prior rows for the tuple.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_reference_source(
    state: &AppState,
    company_id: Uuid,
    source_issue_id: Uuid,
    source_kind: &str,
    source_record_id: &str,
    document_key: Option<&str>,
    text: &str,
) -> Result<(), ApiError> {
    let rows = sqlx::query(
        "SELECT id AS id, identifier AS identifier FROM issues \
         WHERE company_id = ? AND identifier IS NOT NULL AND identifier <> '' \
         ORDER BY id ASC",
    )
    .bind(company_id.to_string())
    .fetch_all(state.store.pool())
    .await
    .map_err(db_err)?;
    let mut company_issues: Vec<(Uuid, String)> = Vec::with_capacity(rows.len());
    for row in &rows {
        company_issues.push((row_uuid(row, "id")?, row_text(row, "identifier")?));
    }
    let targets =
        issue_references::extract_reference_targets(text, &company_issues, source_issue_id);
    state
        .store
        .replace_issue_reference_mentions(
            company_id,
            source_issue_id,
            source_kind,
            source_record_id,
            document_key,
            &targets,
        )
        .await
        .map_err(ApiError::from)?;
    // W2-11: mirror external-object links for document sources.
    // Best effort only; the reference sync above already succeeded.
    if source_kind == "document"
        && let Ok(document_id) = Uuid::parse_str(source_record_id)
    {
        crate::routes_external_objects::sync_external_source_safely(
            state,
            company_id,
            source_issue_id,
            paperclip_db::external_objects::ExternalSource::Document(document_id),
        )
        .await;
    }
    Ok(())
}

/// Recompute open-thread anchors after a document write
/// (contract 5.1): pure remap per thread, then one pinned
/// remap op. Skipped by callers when the document was created.
async fn remap_open_annotations(
    state: &AppState,
    issue: &Issue,
    document_id: Uuid,
    previous_body: &str,
    next_body: &str,
) -> Result<(), ApiError> {
    let threads = state
        .store
        .list_open_annotation_threads(issue.company_id, issue.id, document_id)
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
        // The store remap op reads selector-shaped anchors
        // (`quote.exact` / `position`); convert the pure
        // module's snapshot shape at this boundary. On orphan
        // the previous selector is preserved (upstream keeps
        // the thread's quote/context columns unchanged).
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
        .remap_open_annotation_threads(issue.company_id, &updates)
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

async fn list_annotations(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    let (issue, document) = load_issue_and_document(&state, &actor, &id, &key).await?;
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
        .list_annotation_threads(
            issue.company_id,
            issue.id,
            document.id,
            status,
            include_comments,
        )
        .await
        .map_err(ApiError::from)?;
    let exposure = document_exposure(&state, &actor, &issue)
        .await
        .map_err(trust_forbidden)?;
    let quarantined = doc_quarantined(&document);
    ok(Value::Array(
        threads
            .iter()
            .map(|t| redact_thread_comments(t, exposure, quarantined))
            .collect::<Vec<Value>>(),
    ))
}

async fn get_annotation_thread_handler(
    state: &AppState,
    actor: &Actor,
    id: &str,
    key: &str,
    thread_raw: &str,
) -> Result<Value, ApiError> {
    let (issue, document) = load_issue_and_document(state, actor, id, key).await?;
    let thread = load_annotation_thread(state, &issue, &document, thread_raw).await?;
    let exposure = document_exposure(state, actor, &issue)
        .await
        .map_err(trust_forbidden)?;
    Ok(redact_thread_comments(
        &thread,
        exposure,
        doc_quarantined(&document),
    ))
}

async fn get_annotation_thread(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, thread_id)): Path<(String, String, String)>,
) -> JsonResult {
    let thread = get_annotation_thread_handler(&state, &actor, &id, &key, &thread_id).await?;
    ok(thread)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn annotation_comment_value(
    company_id: Uuid,
    thread_id: Uuid,
    body_text: &str,
    actor: &Actor,
    linked_issue_comment_id: Option<Uuid>,
    stamp: &str,
    created_by_run_id: Option<Uuid>,
    source_trust: Option<Value>,
) -> Value {
    let (agent_id, user_id, actor_type, _actor_id) = annotation_actor_fields(actor);
    json!({
        "id": new_id(),
        "companyId": company_id,
        "threadId": thread_id,
        "body": body_text,
        "authorType": actor_type,
        "authorAgentId": agent_id,
        "authorUserId": user_id,
        "createdByRunId": created_by_run_id,
        "issueCommentId": linked_issue_comment_id,
        "sourceTrust": source_trust.unwrap_or(Value::Null),
        "createdAt": stamp,
        "updatedAt": stamp,
    })
}

async fn create_annotation_thread(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    if body.as_object().is_none() {
        return Err(validation("request body must be a JSON object"));
    }
    reject_unknown_keys(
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
            .map_err(|_| validation("field baseRevisionId must be a UUID"))?,
        _ => {
            return Err(validation(
                "missing or invalid required field: baseRevisionId",
            ));
        }
    };
    let base_revision_number = body
        .get("baseRevisionNumber")
        .and_then(Value::as_i64)
        .filter(|number| *number > 0)
        .ok_or_else(|| validation("field baseRevisionNumber must be a positive integer"))?;
    let selector = parse_annotation_selector(&body)?;
    let comment_body = parse_annotation_body(&body)?;
    let linked = parse_linked_comment_id(&body)?;
    require_write_access(&actor, &issue)?;
    let document = fetch_document_required(&state, &issue, &key).await?;
    if document.latest_revision_id != Some(base_revision_id)
        || document.latest_revision_number != base_revision_number
    {
        return Err(ApiError::conflict(
            "Annotation anchor requires the current document revision",
        ));
    }
    let snapshot = document_anchors::verify_anchor(&document.latest_body, &selector)?;
    let linked = assert_linked_issue_comment(&state, issue.company_id, issue.id, linked).await?;
    // sourceTrust stamping (Phase 11 S1.3), resolved before any
    // mutation. The store binds `sourceTrust` from the comment
    // value (contract S1.6.7).
    let write_trust = crate::services::trust_preset::resolve_document_write_source_trust(
        &state.store,
        &trust_ctx(&issue),
        &actor,
    )
    .await
    .map_err(trust_forbidden)?;
    let (agent_id, user_id, _actor_type, _actor_id) = annotation_actor_fields(&actor);
    let stamp = fmt_time(now());
    let thread_id = new_id();
    let thread_value = json!({
        "id": thread_id,
        "companyId": issue.company_id,
        "issueId": issue.id,
        "documentId": document.id,
        "documentKey": key,
        "status": "open",
        "anchorState": "active",
        "anchorConfidence": "exact",
        "baseRevisionId": base_revision_id,
        "baseRevisionNumber": base_revision_number,
        "originalRevisionId": document.latest_revision_id,
        "originalRevisionNumber": document.latest_revision_number,
        "currentRevisionId": document.latest_revision_id,
        "currentRevisionNumber": document.latest_revision_number,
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
    let thread = state
        .store
        .create_annotation_thread(&thread_value)
        .await
        .map_err(ApiError::from)?;
    let comment_value = annotation_comment_value(
        issue.company_id,
        thread_id,
        &comment_body,
        &actor,
        linked,
        &stamp,
        write_trust.created_by_run_id,
        write_trust.source_trust,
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
    sync_reference_source(
        &state,
        issue.company_id,
        issue.id,
        "comment",
        &comment_id.to_string(),
        None,
        &comment_body,
    )
    .await?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        "issue.document_annotation_thread_created",
        "issue",
        issue.id,
        json!({
            "key": key,
            "documentId": document.id,
            "threadId": thread_id,
            "commentId": comment_id,
        }),
    )
    .await;
    let mut response = thread;
    if let Some(object) = response.as_object_mut() {
        object.insert("comments".to_owned(), json!([comment]));
    }
    created(response)
}

async fn add_annotation_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, thread_id)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    if body.as_object().is_none() {
        return Err(validation("request body must be a JSON object"));
    }
    reject_unknown_keys(&body, &["body", "issueCommentId"])?;
    let comment_body = parse_annotation_body(&body)?;
    let linked = parse_linked_comment_id(&body)?;
    require_write_access(&actor, &issue)?;
    let document = fetch_document_required(&state, &issue, &key).await?;
    load_annotation_thread(&state, &issue, &document, &thread_id).await?;
    let linked = assert_linked_issue_comment(&state, issue.company_id, issue.id, linked).await?;
    let stamp = fmt_time(now());
    let write_trust = crate::services::trust_preset::resolve_document_write_source_trust(
        &state.store,
        &trust_ctx(&issue),
        &actor,
    )
    .await
    .map_err(trust_forbidden)?;
    let comment_value = annotation_comment_value(
        issue.company_id,
        path_uuid(&thread_id)?,
        &comment_body,
        &actor,
        linked,
        &stamp,
        write_trust.created_by_run_id,
        write_trust.source_trust,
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
    sync_reference_source(
        &state,
        issue.company_id,
        issue.id,
        "comment",
        &comment_id.to_string(),
        None,
        &comment_body,
    )
    .await?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        "issue.document_annotation_comment_added",
        "issue",
        issue.id,
        json!({
            "key": key,
            "documentId": document.id,
            "threadId": path_uuid(&thread_id)?,
            "commentId": comment_id,
        }),
    )
    .await;
    created(comment)
}

async fn patch_annotation_thread(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, thread_id)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    if body.as_object().is_none() {
        return Err(validation("request body must be a JSON object"));
    }
    reject_unknown_keys(&body, &["status"])?;
    let status = match body.get("status") {
        Some(Value::String(text)) if text == "open" || text == "resolved" => text.clone(),
        Some(Value::Null) | None => {
            return Err(validation("At least one field must be provided"));
        }
        _ => return Err(validation("field status must be open or resolved")),
    };
    require_write_access(&actor, &issue)?;
    let document = fetch_document_required(&state, &issue, &key).await?;
    let thread_id = path_uuid(&thread_id)?;
    load_annotation_thread(&state, &issue, &document, &thread_id.to_string()).await?;
    let (_agent, _user, _kind, actor_id) = annotation_actor_fields(&actor);
    let updated = state
        .store
        .update_annotation_thread_status(issue.company_id, thread_id, &status, &actor_id)
        .await
        .map_err(ApiError::from)?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        if status == "resolved" {
            "issue.document_annotation_thread_resolved"
        } else {
            "issue.document_annotation_thread_reopened"
        },
        "issue",
        issue.id,
        json!({
            "key": key,
            "documentId": document.id,
            "threadId": thread_id,
            "status": status,
        }),
    )
    .await;
    ok(updated)
}

/// Fetch one annotation comment scoped to thread+company and
/// rebuild it with its reaction summary (upstream
/// `withReactions` shape), for reaction responses. Tables per
/// contract 5.1 DDL; a shape mismatch surfaces as a loud 500.
pub(crate) async fn fetch_annotation_comment_with_reactions(
    state: &AppState,
    company_id: Uuid,
    thread_id: Uuid,
    comment_id: Uuid,
    viewer_type: &str,
    viewer_id: &str,
) -> Result<Value, ApiError> {
    let row = sqlx::query(
        "SELECT id AS id, company_id AS company_id, thread_id AS thread_id, \
         body AS body, author_agent_id AS author_agent_id, \
         author_user_id AS author_user_id, created_by_run_id AS created_by_run_id, \
         issue_comment_id AS issue_comment_id, source_trust AS source_trust, \
         created_at AS created_at, updated_at AS updated_at \
         FROM document_annotation_comments \
         WHERE id = ? AND thread_id = ? AND company_id = ?",
    )
    .bind(comment_id.to_string())
    .bind(thread_id.to_string())
    .bind(company_id.to_string())
    .fetch_optional(state.store.pool())
    .await
    .map_err(db_err)?
    .ok_or_else(|| ApiError::not_found("Annotation comment not found"))?;
    let reaction_rows = sqlx::query(
        "SELECT reaction AS reaction, actor_type AS actor_type, actor_id AS actor_id \
         FROM document_annotation_comment_reactions \
         WHERE comment_id = ? AND company_id = ? AND removed_at IS NULL \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(comment_id.to_string())
    .bind(company_id.to_string())
    .fetch_all(state.store.pool())
    .await
    .map_err(db_err)?;
    let mut summaries: Vec<Value> = Vec::new();
    for reaction in ANNOTATION_REACTIONS {
        let mut count = 0i64;
        let mut reacted_by_me = false;
        let mut actors: Vec<Value> = Vec::new();
        for reaction_row in &reaction_rows {
            if row_text(reaction_row, "reaction")?.as_str() != reaction {
                continue;
            }
            count += 1;
            let actor_type = row_text(reaction_row, "actor_type")?;
            let actor_id = row_text(reaction_row, "actor_id")?;
            if actor_type == viewer_type && actor_id == viewer_id {
                reacted_by_me = true;
            }
            actors.push(json!({
                "actorType": actor_type,
                "agentId": if actor_type == "agent" { Value::String(actor_id.clone()) } else { Value::Null },
                "userId": if actor_type == "user" { Value::String(actor_id.clone()) } else { Value::Null },
            }));
        }
        if count > 0 {
            summaries.push(json!({
                "reaction": reaction,
                "count": count,
                "reactedByMe": reacted_by_me,
                "actors": actors,
            }));
        }
    }
    let source_trust = match row_opt_text(&row, "source_trust")? {
        Some(text) => serde_json::from_str(&text).unwrap_or(Value::Null),
        None => Value::Null,
    };
    Ok(json!({
        "id": row_uuid(&row, "id")?,
        "companyId": row_uuid(&row, "company_id")?,
        "threadId": row_uuid(&row, "thread_id")?,
        "body": row_text(&row, "body")?,
        "authorAgentId": row_opt_uuid(&row, "author_agent_id")?,
        "authorUserId": row_opt_text(&row, "author_user_id")?,
        "createdByRunId": row_opt_uuid(&row, "created_by_run_id")?,
        "issueCommentId": row_opt_uuid(&row, "issue_comment_id")?,
        "sourceTrust": source_trust,
        "reactions": summaries,
        "createdAt": row_text(&row, "created_at")?,
        "updatedAt": row_text(&row, "updated_at")?,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn set_annotation_reaction(
    state: AppState,
    actor: Actor,
    id: String,
    key: String,
    thread_raw: String,
    comment_raw: String,
    reaction_raw: String,
    present: bool,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let key = normalize_key(&key)?;
    if !ANNOTATION_REACTIONS.contains(&reaction_raw.as_str()) {
        return Err(validation("Invalid reaction"));
    }
    require_write_access(&actor, &issue)?;
    let document = fetch_document_required(&state, &issue, &key).await?;
    let thread_id = path_uuid(&thread_raw)?;
    load_annotation_thread(&state, &issue, &document, &thread_raw).await?;
    let comment_id = path_uuid(&comment_raw)?;
    // Scoped existence check (comment must sit on this thread);
    // the reaction op itself is keyed by comment id.
    let _ = fetch_annotation_comment_with_reactions(
        &state,
        issue.company_id,
        thread_id,
        comment_id,
        "",
        "",
    )
    .await?;
    let (_agent, _user, actor_type, actor_id) = annotation_actor_fields(&actor);
    state
        .store
        .set_annotation_reaction(
            issue.company_id,
            comment_id,
            &reaction_raw,
            actor_type,
            &actor_id,
            present,
        )
        .await
        .map_err(ApiError::from)?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        if present {
            "issue.document_annotation_comment_reaction_added"
        } else {
            "issue.document_annotation_comment_reaction_removed"
        },
        "issue",
        issue.id,
        json!({
            "key": key,
            "documentId": document.id,
            "threadId": thread_id,
            "commentId": comment_id,
            "reaction": reaction_raw,
        }),
    )
    .await;
    let comment = fetch_annotation_comment_with_reactions(
        &state,
        issue.company_id,
        thread_id,
        comment_id,
        actor_type,
        &actor_id,
    )
    .await?;
    ok(comment)
}

async fn set_annotation_reaction_present(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, thread_id, comment_id, reaction)): Path<(
        String,
        String,
        String,
        String,
        String,
    )>,
) -> JsonResult {
    set_annotation_reaction(state, actor, id, key, thread_id, comment_id, reaction, true).await
}

async fn set_annotation_reaction_absent(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key, thread_id, comment_id, reaction)): Path<(
        String,
        String,
        String,
        String,
        String,
    )>,
) -> JsonResult {
    set_annotation_reaction(
        state, actor, id, key, thread_id, comment_id, reaction, false,
    )
    .await
}

/// `GET /api/issues/{id}/related-work` (contract 5.2): the
/// pinned summary op verbatim. Recorded deviation: upstream
/// embeds `relatedWork` in the issue read; Rust adds a route
/// instead of changing the issue shape.
async fn get_related_work(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let mut summary = state
        .store
        .list_issue_reference_summary(issue.company_id, issue.id)
        .await
        .map_err(ApiError::from)?;
    // Hidden tasks are left out entirely: a label can be a title.
    for direction in ["outbound", "inbound"] {
        let rows = summary[direction].as_array().cloned().unwrap_or_default();
        let rows = crate::services::authorization::retain_readable_issues(
            &state.store,
            &actor,
            issue.company_id,
            "issueId",
            rows,
        )
        .await?;
        summary[direction] = Value::Array(rows);
    }
    ok(summary)
}

// -- interactions --------------------------------------------------------------

const CORE_KINDS: [&str; 5] = [
    "suggest_tasks",
    "ask_user_questions",
    "request_confirmation",
    "request_checkbox_confirmation",
    "request_item_verdicts",
];

pub(crate) struct InteractionRow {
    id: Uuid,
    company_id: Uuid,
    issue_id: Uuid,
    kind: String,
    status: String,
    continuation_policy: String,
    requested_resolver_policy: String,
    effective_resolver_policy: String,
    resolver_policy_provenance: String,
    effective_resolver_policy_source: String,
    idempotency_key: Option<String>,
    origin_comment_ids: String,
    source_comment_id: Option<Uuid>,
    source_run_id: Option<Uuid>,
    title: Option<String>,
    summary: Option<String>,
    created_by_agent_id: Option<Uuid>,
    addressee_agent_id: Option<Uuid>,
    addressee_user_id: Option<String>,
    created_by_user_id: Option<String>,
    resolved_by_agent_id: Option<Uuid>,
    resolved_by_run_id: Option<Uuid>,
    resolved_by_user_id: Option<String>,
    payload: Value,
    result: Option<Value>,
    resolved_at: Option<String>,
    dismissed_at: Option<String>,
    dismissed_by_user_id: Option<String>,
    created_at: String,
    updated_at: String,
}

fn interaction_from_row(row: &sqlx::any::AnyRow) -> Result<InteractionRow, ApiError> {
    let payload_text = row_text(row, "payload")?;
    let payload: Value = serde_json::from_str(&payload_text)
        .map_err(|_| ApiError::internal("stored interaction payload is not JSON"))?;
    let result = match row_opt_text(row, "result")? {
        Some(text) => Some(
            serde_json::from_str(&text)
                .map_err(|_| ApiError::internal("stored interaction result is not JSON"))?,
        ),
        None => None,
    };
    Ok(InteractionRow {
        id: row_uuid(row, "id")?,
        company_id: row_uuid(row, "company_id")?,
        issue_id: row_uuid(row, "issue_id")?,
        kind: row_text(row, "kind")?,
        status: row_text(row, "status")?,
        continuation_policy: row_text(row, "continuation_policy")?,
        requested_resolver_policy: row_text(row, "requested_resolver_policy")?,
        effective_resolver_policy: row_text(row, "effective_resolver_policy")?,
        resolver_policy_provenance: row_text(row, "resolver_policy_provenance")?,
        effective_resolver_policy_source: row_text(row, "effective_resolver_policy_source")?,
        idempotency_key: row_opt_text(row, "idempotency_key")?,
        origin_comment_ids: row_text(row, "origin_comment_ids")?,
        source_comment_id: row_opt_uuid(row, "source_comment_id")?,
        source_run_id: row_opt_uuid(row, "source_run_id")?,
        title: row_opt_text(row, "title")?,
        summary: row_opt_text(row, "summary")?,
        created_by_agent_id: row_opt_uuid(row, "created_by_agent_id")?,
        addressee_agent_id: row_opt_uuid(row, "addressee_agent_id")?,
        addressee_user_id: row_opt_text(row, "addressee_user_id")?,
        created_by_user_id: row_opt_text(row, "created_by_user_id")?,
        resolved_by_agent_id: row_opt_uuid(row, "resolved_by_agent_id")?,
        resolved_by_run_id: row_opt_uuid(row, "resolved_by_run_id")?,
        resolved_by_user_id: row_opt_text(row, "resolved_by_user_id")?,
        payload,
        result,
        resolved_at: row_opt_text(row, "resolved_at")?,
        dismissed_at: row_opt_text(row, "dismissed_at")?,
        dismissed_by_user_id: row_opt_text(row, "dismissed_by_user_id")?,
        created_at: row_text(row, "created_at")?,
        updated_at: row_text(row, "updated_at")?,
    })
}

/// Synthetic administrative outcome for a pending row presented on
/// a terminal issue (upstream `buildAdministrativeOutcomeResult`):
/// ask_user_questions carries the answers form, request_item_verdicts
/// the items form, the remaining CORE kinds the outcome form.
fn administrative_outcome(kind: &str) -> Value {
    if kind == "ask_user_questions" {
        json!({
            "version": 1,
            "outcome": "issue_closed",
            "reason": Value::Null,
            "answers": [],
            "summaryMarkdown": Value::Null,
        })
    } else if kind == "request_item_verdicts" {
        json!({
            "version": 1,
            "outcome": "issue_closed",
            "complete": false,
            "items": [],
        })
    } else {
        json!({ "version": 1, "outcome": "issue_closed", "reason": Value::Null })
    }
}

impl InteractionRow {
    /// Full row shape (camelCase) with read-time presentation: a
    /// pending row on a terminal issue reads as `expired` with a
    /// synthetic result and `resolvedAt` = stored `updatedAt`,
    /// WITHOUT writing (contract 5.2 expiry (i); every CORE kind
    /// expires — upstream's stays-open kinds are server-authored).
    /// `legacyResolverPolicyAliases` is omitted in CORE (recorded
    /// deviation).
    fn to_value(&self, issue_terminal: bool) -> Value {
        let expire = issue_terminal && self.status == "pending";
        let origin: Value =
            serde_json::from_str(&self.origin_comment_ids).unwrap_or_else(|_| json!([]));
        json!({
            "id": self.id,
            "companyId": self.company_id,
            "issueId": self.issue_id,
            "kind": self.kind,
            "status": if expire { "expired" } else { self.status.as_str() },
            "continuationPolicy": self.continuation_policy,
            "resolverPolicy": self.requested_resolver_policy,
            "requestedResolverPolicy": self.requested_resolver_policy,
            "effectiveResolverPolicy": self.effective_resolver_policy,
            "resolverPolicyProvenance": self.resolver_policy_provenance,
            "effectiveResolverPolicySource": self.effective_resolver_policy_source,
            "idempotencyKey": self.idempotency_key,
            "originCommentIds": origin,
            "sourceCommentId": self.source_comment_id,
            "sourceRunId": self.source_run_id,
            "title": self.title,
            "summary": self.summary,
            "createdByAgentId": self.created_by_agent_id,
            "addresseeAgentId": self.addressee_agent_id,
            "addresseeUserId": self.addressee_user_id,
            "createdByUserId": self.created_by_user_id,
            "resolvedByAgentId": self.resolved_by_agent_id,
            "resolvedByRunId": self.resolved_by_run_id,
            "resolvedByUserId": self.resolved_by_user_id,
            "payload": self.payload,
            "result": if expire {
                administrative_outcome(&self.kind)
            } else {
                self.result.clone().unwrap_or(Value::Null)
            },
            "resolvedAt": if expire {
                Value::String(self.updated_at.clone())
            } else {
                self.resolved_at
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null)
            },
            "dismissedAt": self.dismissed_at,
            "dismissedByUserId": self.dismissed_by_user_id,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
        })
    }
}

const INTERACTION_SELECT: &str = "SELECT id, company_id, issue_id, kind, status, \
     continuation_policy, requested_resolver_policy, effective_resolver_policy, \
     resolver_policy_provenance, effective_resolver_policy_source, idempotency_key, \
     origin_comment_ids, source_comment_id, source_run_id, title, summary, \
     created_by_agent_id, addressee_agent_id, addressee_user_id, created_by_user_id, \
     resolved_by_agent_id, resolved_by_run_id, resolved_by_user_id, payload, result, \
     resolved_at, dismissed_at, dismissed_by_user_id, created_at, updated_at \
     FROM issue_thread_interactions";

// Payload validation (contract 5.2): hand-written, 422 on any
// violation; `version == 1` enforced literally. Payloads are stored
// VERBATIM after validation with only the named defaults applied
// (supersedeOnUserComment=false, allowDeclineReason=true, checkbox
// defaultSelectedOptionIds=[] / minSelected=0), so stored =
// returned. Null inner fields count as absent (CORE-lite; upstream
// zod is stricter on some nullable fields — recorded deviation).
// Unknown fields pass through unvalidated.

fn p_version_one(payload: &Value) -> Result<(), ApiError> {
    match payload.get("version").and_then(Value::as_i64) {
        Some(1) => Ok(()),
        _ => Err(validation("payload.version must be 1")),
    }
}

fn p_check_trimmed(text: &str, field: &str, min: usize, max: usize) -> Result<String, ApiError> {
    let trimmed = text.trim();
    let len = char_count(trimmed);
    if len < min || len > max {
        return Err(validation(format!(
            "payload field {field} must be {min}..={max} characters after trimming"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Optional payload string, trimmed-length checked. Absent/null ->
/// None; present empty-after-trim violates when min >= 1.
fn p_opt_trimmed(
    obj: &Value,
    field: &str,
    min: usize,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(p_check_trimmed(text, field, min, max)?)),
        Some(_) => Err(validation(format!(
            "payload field {field} must be a string"
        ))),
    }
}

fn p_req_trimmed(obj: &Value, field: &str, min: usize, max: usize) -> Result<String, ApiError> {
    match obj.get(field) {
        Some(Value::String(text)) => p_check_trimmed(text, field, min, max),
        _ => Err(validation(format!(
            "missing or invalid required payload field: {field}"
        ))),
    }
}

fn p_opt_guid(obj: &Value, field: &str) -> Result<Option<Uuid>, ApiError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Uuid::parse_str(text.trim())
            .map(Some)
            .map_err(|_| validation(format!("payload field {field} must be a UUID"))),
        Some(_) => Err(validation(format!("payload field {field} must be a UUID"))),
    }
}

fn p_req_guid(obj: &Value, field: &str) -> Result<Uuid, ApiError> {
    match p_opt_guid(obj, field)? {
        Some(id) => Ok(id),
        None => Err(validation(format!(
            "missing or invalid required payload field: {field}"
        ))),
    }
}

fn p_opt_bool(obj: &Value, field: &str) -> Result<Option<bool>, ApiError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(validation(format!(
            "payload field {field} must be a boolean"
        ))),
    }
}

fn p_req_array<'a>(obj: &'a Value, field: &str) -> Result<&'a Vec<Value>, ApiError> {
    match obj.get(field) {
        Some(Value::Array(items)) => Ok(items),
        _ => Err(validation(format!(
            "missing or invalid required payload field: {field}"
        ))),
    }
}

fn p_check_len(len: usize, field: &str, min: usize, max: usize) -> Result<(), ApiError> {
    if len < min || len > max {
        return Err(validation(format!(
            "payload field {field} must contain {min}..={max} items"
        )));
    }
    Ok(())
}

/// Insert `default` when `field` is absent; a present value must be
/// a boolean (null counts as wrong type, matching zod defaults).
fn p_apply_bool_default(payload: &mut Value, field: &str, default: bool) -> Result<(), ApiError> {
    match payload.get(field) {
        None => {
            payload
                .as_object_mut()
                .expect("payload object")
                .insert(field.to_owned(), json!(default));
            Ok(())
        }
        Some(Value::Bool(_)) => Ok(()),
        Some(_) => Err(validation(format!(
            "payload field {field} must be a boolean"
        ))),
    }
}

fn p_opt_positive_int(obj: &Value, field: &str) -> Result<Option<i64>, ApiError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_i64() {
            Some(n) if n >= 1 => Ok(Some(n)),
            _ => Err(validation(format!(
                "payload field {field} must be a positive integer"
            ))),
        },
    }
}

fn validate_suggest_tasks(payload: &Value) -> Result<(), ApiError> {
    p_version_one(payload)?;
    p_opt_guid(payload, "defaultParentId")?;
    let tasks = p_req_array(payload, "tasks")?;
    p_check_len(tasks.len(), "tasks", 1, 50)?;
    let mut seen: Vec<String> = Vec::with_capacity(tasks.len());
    for task in tasks {
        if task.as_object().is_none() {
            return Err(validation("payload tasks entries must be objects"));
        }
        let client_key = p_req_trimmed(task, "clientKey", 1, 120)?;
        if seen.contains(&client_key) {
            return Err(validation("payload tasks clientKey must be unique"));
        }
        seen.push(client_key);
        p_req_trimmed(task, "title", 1, 240)?;
        // Description: multiline-normalized, then trimmed <=20000
        // (upstream pipe). Null/absent allowed.
        match task.get("description") {
            None | Some(Value::Null) => {}
            Some(Value::String(raw)) => {
                let normalized = normalize_multiline(raw);
                if char_count(normalized.trim()) > 20_000 {
                    return Err(validation(
                        "payload field description exceeds 20000 characters",
                    ));
                }
            }
            Some(_) => {
                return Err(validation("payload field description must be a string"));
            }
        }
        p_opt_trimmed(task, "initialPlan", 1, 200_000)?;
        p_opt_trimmed(task, "parentClientKey", 1, 120)?;
        p_opt_guid(task, "parentId")?;
        let assignee_agent = p_opt_guid(task, "assigneeAgentId")?;
        let assignee_user = p_opt_trimmed(task, "assigneeUserId", 1, usize::MAX)?;
        if assignee_agent.is_some() && assignee_user.is_some() {
            return Err(validation("payload tasks can only target one assignee"));
        }
        if let Some(priority) = p_opt_trimmed(task, "priority", 1, 16)?
            && !matches!(priority.as_str(), "critical" | "high" | "medium" | "low")
        {
            return Err(validation("payload field priority is not a known priority"));
        }
        if let Some(work_mode) = p_opt_trimmed(task, "workMode", 1, 16)?
            && !matches!(
                work_mode.as_str(),
                "standard" | "ask" | "planning" | "skill_test"
            )
        {
            return Err(validation(
                "payload field workMode is not a known work mode",
            ));
        }
        p_opt_guid(task, "projectId")?;
        p_opt_guid(task, "goalId")?;
        p_opt_trimmed(task, "billingCode", 0, 120)?;
        p_opt_bool(task, "hiddenInPreview")?;
        if let Some(labels) = task.get("labels").filter(|v| !v.is_null()) {
            let items = labels
                .as_array()
                .ok_or_else(|| validation("payload field labels must be an array"))?;
            p_check_len(items.len(), "labels", 0, 20)?;
            for label in items {
                match label.as_str() {
                    Some(text) => {
                        p_check_trimmed(text, "labels", 1, 48)?;
                    }
                    None => {
                        return Err(validation("payload labels entries must be strings"));
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_ask_user_questions(payload: &mut Value) -> Result<(), ApiError> {
    p_version_one(payload)?;
    p_opt_trimmed(payload, "title", 0, 240)?;
    p_opt_trimmed(payload, "submitLabel", 0, 120)?;
    p_opt_trimmed(payload, "runtimeRequestId", 1, 255)?;
    p_apply_bool_default(payload, "supersedeOnUserComment", false)?;
    // Legacy `questions` form only (contract 5.2): the dual-
    // representation `questionSet` cross-check is OUT; a payload
    // carrying only `questionSet` fails the required questions.
    let questions = p_req_array(payload, "questions")?;
    p_check_len(questions.len(), "questions", 1, 64)?;
    let mut seen_questions: Vec<String> = Vec::with_capacity(questions.len());
    for question in questions {
        if question.as_object().is_none() {
            return Err(validation("payload questions entries must be objects"));
        }
        let qid = p_req_trimmed(question, "id", 1, 160)?;
        if seen_questions.contains(&qid) {
            return Err(validation("payload question ids must be unique"));
        }
        seen_questions.push(qid);
        p_req_trimmed(question, "prompt", 1, 4000)?;
        p_opt_trimmed(question, "helpText", 0, 4000)?;
        match question.get("selectionMode").and_then(Value::as_str) {
            Some("single") | Some("multi") => {}
            _ => {
                return Err(validation(
                    "payload field selectionMode must be single or multi",
                ));
            }
        }
        p_opt_bool(question, "required")?;
        p_opt_bool(question, "allowOther")?;
        let options = p_req_array(question, "options")?;
        p_check_len(options.len(), "options", 1, 129)?;
        let mut seen_options: Vec<String> = Vec::with_capacity(options.len());
        let mut free_text_count = 0usize;
        for option in options {
            if option.as_object().is_none() {
                return Err(validation("payload options entries must be objects"));
            }
            let oid = p_req_trimmed(option, "id", 1, 160)?;
            if seen_options.contains(&oid) {
                return Err(validation("payload option ids must be unique per question"));
            }
            seen_options.push(oid);
            p_req_trimmed(option, "label", 1, 1000)?;
            p_opt_trimmed(option, "description", 0, 4000)?;
            if p_opt_bool(option, "freeText")? == Some(true) {
                free_text_count += 1;
                if free_text_count > 1 {
                    return Err(validation(
                        "payload question may declare at most one free-text option",
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Confirmation target shape only (contract 5.2): the in-tx
/// current-revision check is OUT; staleness is covered by the
/// stale-target flip after document writes.
fn validate_target(target: &Value) -> Result<(), ApiError> {
    if target.as_object().is_none() {
        return Err(validation("payload field target must be an object"));
    }
    p_opt_trimmed(target, "label", 1, 120)?;
    if let Some(href) = p_opt_trimmed(target, "href", 1, 2000)? {
        let lower = href.to_ascii_lowercase();
        let ok_href = href.starts_with('#')
            || (href.starts_with('/') && !href.starts_with("//"))
            || lower.starts_with("http://")
            || lower.starts_with("https://");
        if !ok_href {
            return Err(validation(
                "payload target href must be a root-relative path, same-page fragment, or http(s) URL",
            ));
        }
    }
    match target.get("type").and_then(Value::as_str) {
        Some("issue_document") => {
            let key_text = match target.get("key") {
                Some(Value::String(text)) => text.clone(),
                _ => return Err(validation("missing or invalid required payload field: key")),
            };
            normalize_key(&key_text)?;
            p_opt_guid(target, "issueId")?;
            p_opt_guid(target, "documentId")?;
            p_req_guid(target, "revisionId")?;
            p_opt_positive_int(target, "revisionNumber")?;
        }
        Some("custom") => {
            p_req_trimmed(target, "key", 1, 120)?;
            p_opt_trimmed(target, "revisionId", 1, 255)?;
            p_opt_positive_int(target, "revisionNumber")?;
        }
        Some("issue_attachment") => {
            p_opt_guid(target, "issueId")?;
            p_req_guid(target, "attachmentId")?;
            p_req_guid(target, "assetId")?;
            let sha = match target.get("sha256") {
                Some(Value::String(text)) => text.clone(),
                _ => {
                    return Err(validation(
                        "missing or invalid required payload field: sha256",
                    ));
                }
            };
            let valid_sha = sha.len() == 64
                && sha
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
            if !valid_sha {
                return Err(validation(
                    "payload target sha256 must be 64 lowercase hex characters",
                ));
            }
        }
        _ => return Err(validation("payload field target type is not supported")),
    }
    Ok(())
}

fn validate_confirmation_common(payload: &mut Value, checkbox: bool) -> Result<(), ApiError> {
    p_version_one(payload)?;
    p_req_trimmed(payload, "prompt", 1, 1000)?;
    // detailsMarkdown: raw length, no trim (upstream z.string().max).
    match payload.get("detailsMarkdown") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            if char_count(text) > 20_000 {
                return Err(validation(
                    "payload field detailsMarkdown exceeds 20000 characters",
                ));
            }
        }
        Some(_) => {
            return Err(validation("payload field detailsMarkdown must be a string"));
        }
    }
    p_opt_trimmed(payload, "acceptLabel", 1, 80)?;
    p_opt_trimmed(payload, "rejectLabel", 1, 80)?;
    p_opt_bool(payload, "rejectRequiresReason")?;
    p_opt_trimmed(payload, "rejectReasonLabel", 1, 160)?;
    p_opt_trimmed(payload, "declineReasonPlaceholder", 1, 240)?;
    p_apply_bool_default(payload, "allowDeclineReason", true)?;
    p_apply_bool_default(payload, "supersedeOnUserComment", false)?;
    match payload.get("target") {
        None | Some(Value::Null) => {}
        Some(target) => validate_target(&target.clone())?,
    }
    // Server-owned governed payloads are rejected on create, on every kind of
    // card: whoever answers one would approve what they do not see. (TS checks
    // it where the card is answered only.)
    for field in ["toolAction", "secretProposal"] {
        if payload.get(field).is_some_and(|value| !value.is_null()) {
            return Err(validation(format!(
                "payload field {field} is server-owned and cannot be supplied on create"
            )));
        }
    }
    Ok(())
}

fn validate_request_confirmation(payload: &mut Value) -> Result<(), ApiError> {
    validate_confirmation_common(payload, false)
}

fn validate_request_checkbox(payload: &mut Value) -> Result<(), ApiError> {
    validate_confirmation_common(payload, true)?;
    let options = p_req_array(payload, "options")?;
    p_check_len(options.len(), "options", 1, 200)?;
    let option_count = options.len();
    let mut option_ids: Vec<String> = Vec::with_capacity(option_count);
    for option in options {
        if option.as_object().is_none() {
            return Err(validation("payload options entries must be objects"));
        }
        let oid = p_req_trimmed(option, "id", 1, 120)?;
        if option_ids.contains(&oid) {
            return Err(validation("payload option ids must be unique"));
        }
        option_ids.push(oid);
        p_req_trimmed(option, "label", 1, 120)?;
        p_opt_trimmed(option, "description", 0, 500)?;
    }
    // defaultSelectedOptionIds: default [] when absent.
    if payload.get("defaultSelectedOptionIds").is_none() {
        payload
            .as_object_mut()
            .expect("payload object")
            .insert("defaultSelectedOptionIds".to_owned(), json!([]));
    }
    let defaults = match payload.get("defaultSelectedOptionIds") {
        Some(Value::Array(items)) => items.clone(),
        _ => {
            return Err(validation(
                "payload field defaultSelectedOptionIds must be an array",
            ));
        }
    };
    p_check_len(defaults.len(), "defaultSelectedOptionIds", 0, 200)?;
    let mut default_ids: Vec<String> = Vec::with_capacity(defaults.len());
    for item in &defaults {
        match item.as_str() {
            Some(text) => {
                let trimmed = p_check_trimmed(text, "defaultSelectedOptionIds", 1, 120)?;
                if default_ids.contains(&trimmed) {
                    return Err(validation(
                        "payload defaultSelectedOptionIds must be unique",
                    ));
                }
                if !option_ids.contains(&trimmed) {
                    return Err(validation(
                        "payload defaultSelectedOptionIds must reference existing option ids",
                    ));
                }
                default_ids.push(trimmed);
            }
            None => {
                return Err(validation(
                    "payload defaultSelectedOptionIds entries must be strings",
                ));
            }
        }
    }
    // minSelected: default 0 when absent.
    if payload.get("minSelected").is_none() {
        payload
            .as_object_mut()
            .expect("payload object")
            .insert("minSelected".to_owned(), json!(0));
    }
    let min_selected = match payload.get("minSelected").and_then(Value::as_i64) {
        Some(n) if n >= 0 => n as usize,
        _ => {
            return Err(validation(
                "payload field minSelected must be a non-negative integer",
            ));
        }
    };
    let max_selected: Option<usize> = match payload.get("maxSelected") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(n) if n >= 0 => Some(n as usize),
            _ => {
                return Err(validation(
                    "payload field maxSelected must be a non-negative integer",
                ));
            }
        },
    };
    if min_selected > option_count {
        return Err(validation(
            "payload minSelected cannot exceed the option count",
        ));
    }
    if default_ids.len() < min_selected {
        return Err(validation(
            "payload defaultSelectedOptionIds must satisfy minSelected",
        ));
    }
    if let Some(max) = max_selected {
        if max < min_selected {
            return Err(validation(
                "payload maxSelected must be greater than or equal to minSelected",
            ));
        }
        if max > option_count {
            return Err(validation(
                "payload maxSelected cannot exceed the option count",
            ));
        }
        if default_ids.len() > max {
            return Err(validation(
                "payload defaultSelectedOptionIds cannot exceed maxSelected",
            ));
        }
    }
    Ok(())
}

fn validate_request_item_verdicts(payload: &mut Value) -> Result<(), ApiError> {
    p_version_one(payload)?;
    p_req_trimmed(payload, "prompt", 1, 1000)?;
    // detailsMarkdown: raw length, no trim (upstream z.string().max).
    match payload.get("detailsMarkdown") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => {
            if char_count(text) > 20_000 {
                return Err(validation(
                    "payload field detailsMarkdown exceeds 20000 characters",
                ));
            }
        }
        Some(_) => {
            return Err(validation("payload field detailsMarkdown must be a string"));
        }
    }
    let items = p_req_array(payload, "items")?;
    p_check_len(items.len(), "items", 1, 200)?;
    let mut seen_items: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        if item.as_object().is_none() {
            return Err(validation("payload items entries must be objects"));
        }
        // Quality-review binding has no Rust substrate: accepting a
        // bound item would create an unbound quality-gate row, so a
        // non-null `qualityReview` on any item refuses loudly.
        if item.get("qualityReview").is_some_and(|v| !v.is_null()) {
            return Err(validation("quality review binding is not supported"));
        }
        let item_id = p_req_trimmed(item, "id", 1, 120)?;
        if seen_items.contains(&item_id) {
            return Err(validation("payload item ids must be unique"));
        }
        seen_items.push(item_id);
        p_req_trimmed(item, "label", 1, 120)?;
        p_opt_trimmed(item, "description", 0, 500)?;
        // previewMarkdown: raw length, no trim; null/absent allowed.
        match item.get("previewMarkdown") {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) => {
                if char_count(text) > 20_000 {
                    return Err(validation(
                        "payload field previewMarkdown exceeds 20000 characters",
                    ));
                }
            }
            Some(_) => {
                return Err(validation("payload field previewMarkdown must be a string"));
            }
        }
        if let Some(href) = p_opt_trimmed(item, "href", 1, 2000)? {
            let lower = href.to_ascii_lowercase();
            let ok_href = href.starts_with('#')
                || (href.starts_with('/') && !href.starts_with("//"))
                || lower.starts_with("http://")
                || lower.starts_with("https://");
            if !ok_href {
                return Err(validation(
                    "payload item href must be a root-relative path, same-page fragment, or http(s) URL",
                ));
            }
        }
        p_opt_guid(item, "attachmentId")?;
        match item.get("target") {
            None | Some(Value::Null) => {}
            Some(target) => validate_target(&target.clone())?,
        }
    }
    // verdicts: default [approve, reject] when absent; a supplied
    // array must be 2..=3 unique enum values containing both
    // approve and reject (defer optional).
    if payload.get("verdicts").is_none() {
        payload
            .as_object_mut()
            .expect("payload object")
            .insert("verdicts".to_owned(), json!(["approve", "reject"]));
    }
    let verdict_values = match payload.get("verdicts") {
        Some(Value::Array(values)) => values.clone(),
        _ => return Err(validation("payload field verdicts must be an array")),
    };
    p_check_len(verdict_values.len(), "verdicts", 2, 3)?;
    let mut enabled: Vec<String> = Vec::with_capacity(verdict_values.len());
    for value in &verdict_values {
        let text = value
            .as_str()
            .ok_or_else(|| validation("payload verdicts entries must be strings"))?;
        if !matches!(text, "approve" | "reject" | "defer") {
            return Err(validation(
                "payload verdicts entries must be approve, reject, or defer",
            ));
        }
        if enabled.iter().any(|seen| seen == text) {
            return Err(validation("payload verdicts must be unique"));
        }
        enabled.push(text.to_owned());
    }
    if !enabled.iter().any(|v| v == "approve") || !enabled.iter().any(|v| v == "reject") {
        return Err(validation(
            "payload verdicts must include approve and reject; defer is optional",
        ));
    }
    // requireReasonOn: default [reject] when absent; a supplied
    // array must be <=3 unique enum values, each enabled above.
    if payload.get("requireReasonOn").is_none() {
        payload
            .as_object_mut()
            .expect("payload object")
            .insert("requireReasonOn".to_owned(), json!(["reject"]));
    }
    let reason_values = match payload.get("requireReasonOn") {
        Some(Value::Array(values)) => values.clone(),
        _ => return Err(validation("payload field requireReasonOn must be an array")),
    };
    p_check_len(reason_values.len(), "requireReasonOn", 0, 3)?;
    let mut reason_on: Vec<String> = Vec::with_capacity(reason_values.len());
    for value in &reason_values {
        let text = value
            .as_str()
            .ok_or_else(|| validation("payload requireReasonOn entries must be strings"))?;
        if !matches!(text, "approve" | "reject" | "defer") {
            return Err(validation(
                "payload requireReasonOn entries must be approve, reject, or defer",
            ));
        }
        if reason_on.iter().any(|seen| seen == text) {
            return Err(validation("payload requireReasonOn must be unique"));
        }
        if !enabled.iter().any(|seen| seen == text) {
            return Err(validation(
                "payload requireReasonOn must reference enabled verdicts",
            ));
        }
        reason_on.push(text.to_owned());
    }
    p_opt_trimmed(payload, "reasonLabel", 1, 160)?;
    p_apply_bool_default(payload, "allowBulkApprove", true)?;
    p_apply_bool_default(payload, "supersedeOnUserComment", false)?;
    match payload.get("target") {
        None | Some(Value::Null) => {}
        Some(target) => validate_target(&target.clone())?,
    }
    Ok(())
}

struct PreparedCreate {
    kind: String,
    requested_resolver_policy: String,
    resolver_policy_provenance: String,
    addressee_agent_id: Option<Uuid>,
    addressee_user_id: Option<String>,
    idempotency_key: Option<String>,
    source_comment_id: Option<Uuid>,
    source_run_id: Option<Uuid>,
    title: Option<String>,
    summary: Option<String>,
    continuation_policy: String,
    payload: Value,
}

fn default_continuation(kind: &str) -> &'static str {
    match kind {
        "request_confirmation" => "none",
        _ => "wake_assignee",
    }
}

/// Common create fields (contract 5.2): resolver policy
/// canonicalization (legacy board_or_agents -> anyone,
/// board_only -> human_only; provenance explicit when supplied,
/// else inherited; effective = requested, source = requested —
/// no company governance column exists), addressees, idempotency
/// key trimming, title/summary caps, per-kind continuation
/// defaults. Payload is validated per kind with defaults applied.
fn parse_create(body: &Value) -> Result<PreparedCreate, ApiError> {
    let kind = match body.get("kind").and_then(Value::as_str) {
        Some(kind) if CORE_KINDS.contains(&kind) => kind.to_owned(),
        _ => return Err(validation("unsupported interaction kind")),
    };
    let (requested_resolver_policy, resolver_policy_provenance) = match body.get("resolverPolicy") {
        None | Some(Value::Null) => ("anyone".to_owned(), "inherited".to_owned()),
        Some(Value::String(text)) => {
            let canonical = match text.as_str() {
                "anyone" | "not_creator" | "human_only" => text.clone(),
                "board_or_agents" => "anyone".to_owned(),
                "board_only" => "human_only".to_owned(),
                _ => {
                    return Err(validation(
                        "field resolverPolicy is not a known resolver policy",
                    ));
                }
            };
            (canonical, "explicit".to_owned())
        }
        Some(_) => {
            return Err(validation("field resolverPolicy must be a string"));
        }
    };
    let continuation_policy = match body.get("continuationPolicy") {
        None | Some(Value::Null) => default_continuation(&kind).to_owned(),
        Some(Value::String(text))
            if matches!(
                text.as_str(),
                "none" | "wake_assignee" | "wake_assignee_on_accept"
            ) =>
        {
            text.clone()
        }
        _ => {
            return Err(validation(
                "field continuationPolicy is not a known continuation policy",
            ));
        }
    };
    let addressee_agent_id = opt_uuid_field(body, "addresseeAgentId")?;
    let addressee_user_id = match body.get("addresseeUserId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(validation("field addresseeUserId must not be empty"));
            }
            Some(trimmed.to_owned())
        }
        Some(_) => {
            return Err(validation("field addresseeUserId must be a string"));
        }
    };
    if addressee_agent_id.is_some() && addressee_user_id.is_some() {
        return Err(validation(
            "addresseeAgentId and addresseeUserId are mutually exclusive",
        ));
    }
    let idempotency_key = match body.get("idempotencyKey") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if char_count(trimmed) > 255 {
                return Err(validation("field idempotencyKey exceeds 255 characters"));
            }
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => {
            return Err(validation("field idempotencyKey must be a string"));
        }
    };
    let mut payload = match body.get("payload") {
        Some(value @ Value::Object(_)) => value.clone(),
        _ => return Err(validation("missing or invalid required field: payload")),
    };
    match kind.as_str() {
        "suggest_tasks" => validate_suggest_tasks(&payload)?,
        "ask_user_questions" => validate_ask_user_questions(&mut payload)?,
        "request_confirmation" => validate_request_confirmation(&mut payload)?,
        "request_checkbox_confirmation" => validate_request_checkbox(&mut payload)?,
        "request_item_verdicts" => validate_request_item_verdicts(&mut payload)?,
        _ => unreachable!("kind checked against CORE_KINDS"),
    }
    Ok(PreparedCreate {
        kind,
        requested_resolver_policy,
        resolver_policy_provenance,
        addressee_agent_id,
        addressee_user_id,
        idempotency_key,
        source_comment_id: opt_uuid_field(body, "sourceCommentId")?,
        source_run_id: opt_uuid_field(body, "sourceRunId")?,
        title: opt_trimmed_field(body, "title", 240)?,
        summary: opt_trimmed_field(body, "summary", 1000)?,
        continuation_policy,
        payload,
    })
}

/// Idempotency equivalence (contract 5.2): deep-equal on kind,
/// canonical requested policy, addressees, continuation policy,
/// source ids, title/summary, creator ids, and payload (`Value`
/// equality). Provenance/effective columns are derived from the
/// requested policy, so they need no separate comparison.
fn equivalent(
    row: &InteractionRow,
    prepared: &PreparedCreate,
    creator_agent: Option<Uuid>,
    creator_user: Option<String>,
) -> bool {
    row.kind == prepared.kind
        && row.requested_resolver_policy == prepared.requested_resolver_policy
        && row.addressee_agent_id == prepared.addressee_agent_id
        && row.addressee_user_id == prepared.addressee_user_id
        && row.continuation_policy == prepared.continuation_policy
        && row.source_comment_id == prepared.source_comment_id
        && row.source_run_id == prepared.source_run_id
        && row.title == prepared.title
        && row.summary == prepared.summary
        && row.created_by_agent_id == creator_agent
        && row.created_by_user_id == creator_user
        && row.payload == prepared.payload
}

async fn fetch_interaction_by_idempotency<'e, E>(
    executor: E,
    company_id: Uuid,
    issue_id: Uuid,
    key: &str,
) -> Result<Option<InteractionRow>, ApiError>
where
    E: sqlx::Executor<'e, Database = sqlx::Any>,
{
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(INTERACTION_SELECT);
    builder
        .push(" WHERE company_id = ")
        .push_bind(company_id.to_string())
        .push(" AND issue_id = ")
        .push_bind(issue_id.to_string())
        .push(" AND idempotency_key = ")
        .push_bind(key.to_owned());
    let row = builder
        .build()
        .fetch_optional(executor)
        .await
        .map_err(db_err)?;
    match row {
        Some(row) => Ok(Some(interaction_from_row(&row)?)),
        None => Ok(None),
    }
}

async fn fetch_interaction_by_id(state: &AppState, id: Uuid) -> Result<InteractionRow, ApiError> {
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(INTERACTION_SELECT);
    builder.push(" WHERE id = ").push_bind(id.to_string());
    let row = builder
        .build()
        .fetch_optional(state.store.pool())
        .await
        .map_err(db_err)?
        .ok_or_else(|| ApiError::internal("created interaction row missing"))?;
    interaction_from_row(&row)
}

async fn list_interactions(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let out = read_issue_interactions(&state, &issue).await?;
    ok(Value::Array(out))
}

/// Stored-presentation interaction reader for one issue
/// (W2-04): the `list_interactions` query/projection with the
/// caller's presentation mode. `terminal_presentation` applies
/// synthetic expiry for pending rows on terminal issues;
/// stored mode never synthesizes. Callers authorize first.
pub(crate) async fn read_issue_interactions(
    state: &AppState,
    issue: &Issue,
) -> Result<Vec<Value>, ApiError> {
    read_interactions_for(state, issue, issue.status.is_terminal()).await
}

pub(crate) async fn read_issue_interactions_as_stored(
    state: &AppState,
    issue: &Issue,
) -> Result<Vec<Value>, ApiError> {
    read_interactions_for(state, issue, false).await
}

/// One card as the API shows it. The caller decides who may see it.
pub(crate) async fn interaction_shown(
    state: &AppState,
    company: Uuid,
    issue: Uuid,
    card: Uuid,
) -> Result<Value, ApiError> {
    let found = state.store.get_interaction(company, issue, card).await?;
    let found = found.ok_or_else(|| ApiError::not_found("Interaction not found"))?;
    Ok(interaction_row_from_value(&found)?.to_value(false))
}

async fn read_interactions_for(
    state: &AppState,
    issue: &Issue,
    terminal_presentation: bool,
) -> Result<Vec<Value>, ApiError> {
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(INTERACTION_SELECT);
    builder
        .push(" WHERE company_id = ")
        .push_bind(issue.company_id.to_string())
        .push(" AND issue_id = ")
        .push_bind(issue.id.to_string())
        .push(" ORDER BY created_at ASC, id ASC");
    let rows = builder
        .build()
        .fetch_all(state.store.pool())
        .await
        .map_err(db_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let row = interaction_from_row(row)?;
        // To repeat a task is offered once it is done.
        if row.kind == paperclip_db::routine_offers::OFFER
            && row.status == "pending"
            && !issue.status.is_terminal()
        {
            continue;
        }
        // A proposal waits on when its conversation is done.
        let stays = issue.status == paperclip_domain::IssueStatus::Done
            && matches!(
                row.kind.as_str(),
                paperclip_db::dashboard_talks::PROPOSAL
                    | paperclip_db::bar_talks::PROPOSAL
                    | paperclip_db::automation::AUTOMATION_PROPOSAL
                    | paperclip_db::routine_offers::OFFER
            );
        out.push(row.to_value(terminal_presentation && !stays));
    }
    Ok(out)
}

/// Create (contract 5.2 CORE): load -> parse/validate (422) ->
/// agent write gate (403) -> addressee/source checks (422) ->
/// tx { idempotency pre-check -> terminal guard (409) -> insert }.
/// The write gate runs before the existence-oracle checks
/// (Phase 8 review LOW): a non-assignee agent must not learn
/// whether a named run/comment belongs to this company/agent.
/// Idempotency is checked BEFORE the terminal guard so a replay of
/// a pre-close create still returns its row. No wake, no sibling
/// supersede, no governed side-effects in CORE.
async fn create_interaction(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    if body.as_object().is_none() {
        return Err(validation("request body must be a JSON object"));
    }
    let mut prepared = parse_create(&body)?;
    let (creator_agent, creator_user) = authorship(&actor)?;
    require_write_access(&actor, &issue)?;
    // Addressee checks: self-addressee 422; addressee agent must
    // exist in the same company (invokability stays OUT).
    if let Some(addressee) = prepared.addressee_agent_id {
        if creator_agent == Some(addressee) {
            return Err(validation(
                "addresseeAgentId must not be the creating agent",
            ));
        }
        match state.store.get_agent(addressee).await {
            Ok(agent) if agent.company_id == issue.company_id => {}
            Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(validation("addresseeAgentId was not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    if let Some(comment_id) = prepared.source_comment_id {
        let found = sqlx::query(
            "SELECT id FROM issue_comments WHERE id = ? AND issue_id = ? AND company_id = ?",
        )
        .bind(comment_id.to_string())
        .bind(issue.id.to_string())
        .bind(issue.company_id.to_string())
        .fetch_optional(state.store.pool())
        .await
        .map_err(db_err)?;
        if found.is_none() {
            return Err(validation("sourceCommentId does not belong to this issue"));
        }
    }
    // sourceRunId tightening (Phase 8 contract 4.1, BEFORE any wake
    // path): a run-token actor's body `sourceRunId` must be
    // absent-or-equal to the authenticated run (422 on mismatch) and
    // the stored value is the actor run. An API-key agent's body run
    // must belong to the actor agent in this company, for ALL kinds.
    // Board-created rows keep the body value (company match still
    // required in every case).
    if let Actor::Agent {
        run_id: Some(run), ..
    } = &actor
    {
        if let Some(body_run) = prepared.source_run_id
            && body_run != *run
        {
            return Err(validation(
                "sourceRunId does not match the authenticated run",
            ));
        }
        prepared.source_run_id = Some(*run);
    } else if let Some(run_id) = prepared.source_run_id {
        let row = sqlx::query(
            "SELECT agent_id, responsible_user_id, status FROM heartbeat_runs \
 WHERE id = ? AND company_id = ?",
        )
        .bind(run_id.to_string())
        .bind(issue.company_id.to_string())
        .fetch_optional(state.store.pool())
        .await
        .map_err(db_err)?
        .ok_or_else(|| validation("sourceRunId was not found"))?;
        if let Actor::Agent { agent_id, .. } = &actor
            && row_uuid(&row, "agent_id")? != *agent_id
        {
            return Err(validation(
                "sourceRunId does not belong to the creating agent",
            ));
        }
        // Nor may a key speak for a run that worked for somebody else, or
        // that has yet to start, which is when it is settled for whom.
        if let Actor::Agent {
            responsible_user_id,
            ..
        } = &actor
        {
            let status = row_text(&row, "status")?;
            let started = !matches!(status.as_str(), "queued" | "scheduled_retry");
            let theirs = match row_opt_text(&row, "responsible_user_id")? {
                Some(person) => {
                    let id = Uuid::parse_str(&person);
                    person == *responsible_user_id
                        || (id.is_ok() && id == Uuid::parse_str(responsible_user_id))
                }
                None => true,
            };
            if !started || !theirs {
                return Err(validation(
                    "sourceRunId has not started, or worked for somebody else than this key does",
                ));
            }
        }
    }
    let stamp = fmt_time(now());
    let interaction_id = new_id();
    let origin_comment_ids = match prepared.source_comment_id {
        Some(comment_id) => json!([comment_id]).to_string(),
        None => "[]".to_owned(),
    };
    let payload_text = prepared.payload.to_string();
    let mut tx = state.store.begin_write().await?;
    if let Some(key) = &prepared.idempotency_key
        && let Some(existing) =
            fetch_interaction_by_idempotency(&mut *tx, issue.company_id, issue.id, key).await?
    {
        if equivalent(&existing, &prepared, creator_agent, creator_user.clone()) {
            // Replay: return the existing row (route still 201).
            return created(existing.to_value(false));
        }
        return Err(ApiError::conflict(
            "idempotencyKey was already used with a different request",
        ));
    }
    // Terminal recheck inside the tx (the pre-tx snapshot can go
    // stale): replay above already returned, per contract order.
    let terminal: Option<String> = sqlx::query_scalar(
        "SELECT status FROM issues \
         WHERE id = ? AND company_id = ? AND status IN ('done', 'cancelled')",
    )
    .bind(issue.id.to_string())
    .bind(issue.company_id.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    if terminal.is_some() {
        return Err(ApiError::conflict(
            "Cannot create an interaction on a closed issue",
        ));
    }
    let insert = sqlx::query(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
         continuation_policy, requested_resolver_policy, effective_resolver_policy, \
         resolver_policy_provenance, effective_resolver_policy_source, idempotency_key, \
         origin_comment_ids, source_comment_id, source_run_id, title, summary, \
         created_by_agent_id, addressee_agent_id, addressee_user_id, created_by_user_id, \
         resolved_by_agent_id, resolved_by_run_id, resolved_by_user_id, payload, result, \
         resolved_at, dismissed_at, dismissed_by_user_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'pending', ?, ?, ?, ?, 'requested', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
         NULL, NULL, NULL, ?, NULL, NULL, NULL, NULL, ?, ?)",
    )
    .bind(interaction_id.to_string())
    .bind(issue.company_id.to_string())
    .bind(issue.id.to_string())
    .bind(prepared.kind.clone())
    .bind(prepared.continuation_policy.clone())
    .bind(prepared.requested_resolver_policy.clone())
    .bind(prepared.requested_resolver_policy.clone())
    .bind(prepared.resolver_policy_provenance.clone())
    .bind(prepared.idempotency_key.clone())
    .bind(origin_comment_ids)
    .bind(prepared.source_comment_id.map(|v| v.to_string()))
    .bind(prepared.source_run_id.map(|v| v.to_string()))
    .bind(prepared.title.clone())
    .bind(prepared.summary.clone())
    .bind(creator_agent.map(|v| v.to_string()))
    .bind(prepared.addressee_agent_id.map(|v| v.to_string()))
    .bind(prepared.addressee_user_id.clone())
    .bind(creator_user.clone())
    .bind(payload_text)
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *tx)
    .await;
    match insert {
        Ok(_) => {}
        Err(sqlx::Error::Database(db_err_inner)) if db_err_inner.is_unique_violation() => {
            // Concurrent same-key insert won the race: roll back,
            // re-read, and answer equivalent-or-409.
            let _ = tx.rollback().await;
            if let Some(key) = &prepared.idempotency_key
                && let Some(existing) = fetch_interaction_by_idempotency(
                    state.store.pool(),
                    issue.company_id,
                    issue.id,
                    key,
                )
                .await?
                && equivalent(&existing, &prepared, creator_agent, creator_user.clone())
            {
                return created(existing.to_value(false));
            }
            return Err(ApiError::conflict(
                "idempotencyKey was already used with a different request",
            ));
        }
        Err(err) => return Err(db_err(err)),
    }
    // Run-identity step 3 (D39): stamp the source run's active
    // identity context in the same tx; a body-supplied identity
    // id is never read, and an unclaimed source run stamps NULL.
    if let Some(source_run) = prepared.source_run_id {
        let active: Option<String> = sqlx::query_scalar(
            "SELECT active_identity_context_id FROM heartbeat_runs \
             WHERE id = ? AND company_id = ?",
        )
        .bind(source_run.to_string())
        .bind(issue.company_id.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .flatten();
        if let Some(ctx) = active {
            sqlx::query(
                "UPDATE issue_thread_interactions \
                 SET source_identity_context_id = ? WHERE id = ? AND company_id = ?",
            )
            .bind(ctx)
            .bind(interaction_id.to_string())
            .bind(issue.company_id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
    }
    tx.commit().await.map_err(db_err)?;
    let created_row = fetch_interaction_by_id(&state, interaction_id).await?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        "issue.thread_interaction_created",
        "issue_thread_interaction",
        interaction_id,
        json!({
            "interactionId": interaction_id,
            "kind": prepared.kind,
            "status": "pending",
            "continuationPolicy": prepared.continuation_policy,
            "addresseeAgentId": prepared.addressee_agent_id,
            "addresseeUserId": prepared.addressee_user_id,
        }),
    )
    .await;
    created(created_row.to_value(false))
}

// -- interaction resolution (Phase 8 contract section 4) ---------------------
//
// Handler order (pinned): load_issue -> scoped interaction fetch ->
// resolver evaluator -> tx guarded claim -> post-commit wake ->
// activity log. Deferred verbs/kinds stay loud 422s (verdicts route
// absent entirely; suggest-tasks accept effects and governed
// toolAction/secretProposal branches have no Rust tables). Wake
// failure after commit is logged loudly and never rolls back the
// resolution; the idempotency key makes a replay safe.

fn value_text(value: &Value, field: &str) -> Result<String, ApiError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ApiError::internal(format!("interaction field {field} missing")))
}

fn value_opt_text(value: &Value, field: &str) -> Result<Option<String>, ApiError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ApiError::internal(format!(
            "interaction field {field} is not a string"
        ))),
    }
}

fn value_opt_uuid(value: &Value, field: &str) -> Result<Option<Uuid>, ApiError> {
    match value_opt_text(value, field)? {
        None => Ok(None),
        Some(text) => Uuid::parse_str(&text)
            .map(Some)
            .map_err(|_| ApiError::internal("stored interaction id is not a UUID")),
    }
}

/// Convert the store `get_interaction` projection (camelCase, as in
/// `interaction_value`) into the handler row shape.
pub(crate) fn interaction_row_from_value(value: &Value) -> Result<InteractionRow, ApiError> {
    let payload = value
        .get("payload")
        .cloned()
        .ok_or_else(|| ApiError::internal("interaction payload missing"))?;
    let result = match value.get("result") {
        None | Some(Value::Null) => None,
        Some(other) => Some(other.clone()),
    };
    let origin = value
        .get("originCommentIds")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(InteractionRow {
        id: Uuid::parse_str(&value_text(value, "id")?)
            .map_err(|_| ApiError::internal("stored interaction id is not a UUID"))?,
        company_id: value_opt_uuid(value, "companyId")?
            .ok_or_else(|| ApiError::internal("interaction companyId missing"))?,
        issue_id: value_opt_uuid(value, "issueId")?
            .ok_or_else(|| ApiError::internal("interaction issueId missing"))?,
        kind: value_text(value, "kind")?,
        status: value_text(value, "status")?,
        continuation_policy: value_text(value, "continuationPolicy")?,
        requested_resolver_policy: value_text(value, "requestedResolverPolicy")?,
        effective_resolver_policy: value_text(value, "effectiveResolverPolicy")?,
        resolver_policy_provenance: value_text(value, "resolverPolicyProvenance")?,
        effective_resolver_policy_source: value_text(value, "effectiveResolverPolicySource")?,
        idempotency_key: value_opt_text(value, "idempotencyKey")?,
        origin_comment_ids: origin.to_string(),
        source_comment_id: value_opt_uuid(value, "sourceCommentId")?,
        source_run_id: value_opt_uuid(value, "sourceRunId")?,
        title: value_opt_text(value, "title")?,
        summary: value_opt_text(value, "summary")?,
        created_by_agent_id: value_opt_uuid(value, "createdByAgentId")?,
        addressee_agent_id: value_opt_uuid(value, "addresseeAgentId")?,
        addressee_user_id: value_opt_text(value, "addresseeUserId")?,
        created_by_user_id: value_opt_text(value, "createdByUserId")?,
        resolved_by_agent_id: value_opt_uuid(value, "resolvedByAgentId")?,
        resolved_by_run_id: value_opt_uuid(value, "resolvedByRunId")?,
        resolved_by_user_id: value_opt_text(value, "resolvedByUserId")?,
        payload,
        result,
        resolved_at: value_opt_text(value, "resolvedAt")?,
        dismissed_at: value_opt_text(value, "dismissedAt")?,
        dismissed_by_user_id: value_opt_text(value, "dismissedByUserId")?,
        created_at: value_text(value, "createdAt")?,
        updated_at: value_text(value, "updatedAt")?,
    })
}

/// Canonicalize a stored resolver policy, mirroring upstream
/// `canonicalizeStoredResolverPolicy`: a pre-provenance
/// `board_or_agents` row under `legacy_inherited_restriction` stays
/// `not_creator`; other legacy aliases map as at create.
pub(crate) fn canonical_stored_policy(policy: &str, provenance: &str) -> String {
    if provenance == "legacy_inherited_restriction" && policy == "board_or_agents" {
        return "not_creator".to_owned();
    }
    match policy {
        "board_or_agents" => "anyone".to_owned(),
        "board_only" => "human_only".to_owned(),
        other => other.to_owned(),
    }
}

/// Server-derived review restriction (Phase 9 contract 4.1,
/// upstream `IssueThreadInteractionResolverRestriction`): may
/// only narrow the persisted audience. `unresolvable` means the
/// binding flow required an identity it could not resolve, so
/// the evaluator fails closed for every actor. HTTP call sites
/// pass `None` this phase (no producer — contract 4.3).
pub struct ResolverRestriction {
    pub policy: String,
    pub excluded_actor: Option<ExcludedActor>,
    pub unresolvable: bool,
}

pub struct ExcludedActor {
    pub is_agent: bool,
    pub id: String,
}

fn review_policy_denied(requester_known: bool) -> ApiError {
    if requester_known {
        ApiError::forbidden(
            "review_policy_denied: Whoever sent this task for review cannot also approve or reject it; someone else must submit the verdict",
        )
    } else {
        ApiError::forbidden(
            "review_policy_denied: Someone other than whoever sent this task for review must decide it, and Paperclip could not tell who sent it",
        )
    }
}

/// Whether the restriction excludes this actor: unresolvable
/// excludes everyone; otherwise the resolved excluded identity
/// must match kind and id (upstream
/// `reviewRestrictionExcludesActor`, minus its `issue_review`
/// source gate which the pinned Rust shape does not carry).
fn review_excludes_actor(restriction: &ResolverRestriction, is_agent: bool, id: &str) -> bool {
    restriction.unresolvable
        || matches!(&restriction.excluded_actor, Some(excluded)
            if excluded.is_agent == is_agent && excluded.id == id)
}

/// Relayed-human exception (Phase 9 contract 4.2, upstream
/// resolution.ts relayed branch): an agent may resolve a
/// `human_only` card only as the relay of a verified human
/// decision on its OWN explicitly-requested card. Only
/// `resolve_from_comment` names such a person.
fn relayed_human_decision_allowed(
    actor: &Actor,
    row: &InteractionRow,
    governed_action: bool,
    persisted_policy: &str,
    restriction: Option<&ResolverRestriction>,
) -> bool {
    let Actor::Agent {
        agent_id,
        relayed_human_user_id,
        ..
    } = actor
    else {
        return false;
    };
    let Some(user_id) = relayed_human_user_id else {
        return false;
    };
    !user_id.is_empty()
        && !governed_action
        && persisted_policy == "human_only"
        && row.created_by_agent_id == Some(*agent_id)
        && row.resolver_policy_provenance == "explicit"
        && row.effective_resolver_policy_source == "requested"
        && restriction.is_none()
        && row
            .addressee_user_id
            .as_deref()
            .is_none_or(|addressee| addressee == user_id)
}

/// Pure resolver-audience evaluator (Phase 8 contract 4.2 +
/// Phase 9 contract 4.1 pure widening, porting upstream
/// `evaluateIssueThreadInteractionResolverAudience` minus the
/// system actor, which has no Rust producer and no
/// HTTP-constructible shape). All HTTP call sites pass
/// `restriction: None` and `governed_action: false`, so HTTP
/// behavior is unchanged this phase; the new branches are
/// pure-function parity only. Denial messages carry the
/// upstream denial code token; the human-only addressee detail
/// is appended to the message text (no structured detail field
/// exists on `ApiError`).
fn evaluate_resolver_audience(
    actor: &Actor,
    row: &InteractionRow,
    governed_action: bool,
    restriction: Option<&ResolverRestriction>,
) -> Result<(), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    if let Some(restriction) = restriction
        && restriction.unresolvable
    {
        return Err(review_policy_denied(false));
    }
    let persisted = canonical_stored_policy(
        &row.effective_resolver_policy,
        &row.resolver_policy_provenance,
    );
    let creator_excluded =
        persisted == "not_creator" || restriction.is_some_and(|item| item.policy == "not_creator");
    let human_only = governed_action
        || persisted == "human_only"
        || restriction.is_some_and(|item| item.policy == "human_only");
    match actor {
        Actor::Board { .. } => {
            let user_id = board_user_id(actor);
            if let Some(addressee) = &row.addressee_user_id
                && addressee != &user_id
            {
                return Err(ApiError::forbidden(
                    "interaction_addressee_mismatch: Only the addressed user may resolve this issue-thread interaction",
                ));
            }
            if creator_excluded && row.created_by_user_id.as_deref() == Some(user_id.as_str()) {
                return Err(ApiError::forbidden(
                    "interaction_creator_excluded: This issue-thread interaction requires a resolver other than its creator",
                ));
            }
            if let Some(restriction) = restriction
                && review_excludes_actor(restriction, false, &user_id)
            {
                return Err(review_policy_denied(restriction.excluded_actor.is_some()));
            }
            Ok(())
        }
        Actor::Agent {
            agent_id,
            run_id,
            relayed_human_user_id,
            ..
        } => {
            let Some(run) = run_id else {
                return Err(ApiError::validation(
                    "interaction_run_attribution_required: A valid authenticated agent run is required to resolve this issue-thread interaction",
                ));
            };
            if governed_action {
                return Err(ApiError::forbidden(
                    "interaction_governed_action_denied: This interaction is bound to a governed action that requires independent authorization",
                ));
            }
            if human_only {
                if relayed_human_decision_allowed(
                    actor,
                    row,
                    governed_action,
                    &persisted,
                    restriction,
                ) {
                    return Ok(());
                }
                if let Some(addressee) = &row.addressee_user_id {
                    let asker_is_not_addressee = relayed_human_user_id
                        .as_deref()
                        .is_some_and(|user_id| user_id != addressee);
                    return Err(ApiError::forbidden(format!(
                        "interaction_human_only: This issue-thread interaction is human-only (addresseeUserId: {addressee}, askerIsNotAddressee: {asker_is_not_addressee})"
                    )));
                }
                return Err(ApiError::forbidden(
                    "interaction_human_only: This issue-thread interaction is human-only",
                ));
            }
            if row.addressee_user_id.is_some() {
                return Err(ApiError::forbidden(
                    "interaction_addressee_mismatch: This issue-thread interaction is addressed to a specific user",
                ));
            }
            if let Some(addressee) = row.addressee_agent_id
                && addressee != *agent_id
            {
                return Err(ApiError::forbidden(
                    "interaction_addressee_mismatch: Only the addressed agent or an authorized human may resolve this issue-thread interaction",
                ));
            }
            if creator_excluded
                && (row.created_by_agent_id == Some(*agent_id)
                    || (row.source_run_id.is_some() && row.source_run_id == Some(*run)))
            {
                return Err(ApiError::forbidden(
                    "interaction_creator_excluded: This issue-thread interaction requires a resolver other than its creator or creating run",
                ));
            }
            if let Some(restriction) = restriction
                && review_excludes_actor(restriction, true, &agent_id.to_string())
            {
                return Err(review_policy_denied(restriction.excluded_actor.is_some()));
            }
            Ok(())
        }
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// What an agent wants to do with a tool that a card asks for. A card that only
/// says so is none: whoever answers it has not seen what they approve.
async fn tool_request_of(state: &AppState, row: &InteractionRow) -> Result<Option<Uuid>, ApiError> {
    let id = row.payload["toolAction"]["actionRequestId"].as_str();
    let Some(id) = id.and_then(|id| Uuid::parse_str(id).ok()) else {
        return Ok(None);
    };
    let request = state
        .store
        .get_action_request_in_company(row.company_id, id)
        .await?;
    let is_its_card = row.kind == "request_confirmation"
        && request.is_some_and(|request| {
            request.interaction_id == Some(row.id) && request.issue_id == Some(row.issue_id)
        });
    if !is_its_card {
        return Err(ApiError::detailed(
            StatusCode::CONFLICT,
            "Tool action request does not belong to this interaction",
            "action_context_mismatch",
            json!({}),
        ));
    }
    Ok(Some(id))
}

/// What only the server puts on a card (`toolAction`, `secretProposal`). One
/// that is no request for a tool cannot be answered here yet.
fn governed_payload(row: &InteractionRow) -> bool {
    is_governed(&row.payload)
}

async fn load_interaction_for_resolve(
    state: &AppState,
    actor: &Actor,
    issue_raw: &str,
    interaction_raw: &str,
) -> Result<(Issue, InteractionRow), ApiError> {
    let issue = load_issue(state, actor, path_uuid(issue_raw)?).await?;
    let interaction_id = path_uuid(interaction_raw)?;
    let value = state
        .store
        .get_interaction(issue.company_id, issue.id, interaction_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("interaction not found"))?;
    Ok((issue, interaction_row_from_value(&value)?))
}

async fn fetch_interaction_scoped(
    state: &AppState,
    issue: &Issue,
    interaction_id: Uuid,
) -> Result<InteractionRow, ApiError> {
    let mut builder = sqlx::QueryBuilder::<sqlx::Any>::new(INTERACTION_SELECT);
    builder
        .push(" WHERE company_id = ")
        .push_bind(issue.company_id.to_string())
        .push(" AND issue_id = ")
        .push_bind(issue.id.to_string())
        .push(" AND id = ")
        .push_bind(interaction_id.to_string());
    let row = builder
        .build()
        .fetch_optional(state.store.pool())
        .await
        .map_err(db_err)?
        .ok_or_else(|| ApiError::internal("claimed interaction row missing"))?;
    interaction_from_row(&row)
}

fn require_issue_open_for_resolve(issue: &Issue) -> Result<(), ApiError> {
    if issue.status.is_terminal() {
        Err(ApiError::conflict(
            "interaction_issue_closed: Cannot resolve an interaction on a closed issue",
        ))
    } else {
        Ok(())
    }
}

pub(crate) fn resolver_stamp(actor: &Actor) -> (Option<Uuid>, Option<Uuid>, Option<String>) {
    let (agent, user) = authorship(actor).unwrap_or((None, None));
    let run = match actor {
        Actor::Agent { run_id, .. } => *run_id,
        _ => None,
    };
    (agent, run, user)
}

/// Who answers on the board, for the log. An agent says only that it did, as
/// how far it is trusted is not looked at there.
fn answered_on_board<'a>(
    actor: &Actor,
    by: &'a EventActor,
    is_yes: bool,
    note: Option<&'a str>,
) -> Answered<'a> {
    Answered {
        by,
        is_yes,
        note: note.filter(|_| matches!(actor, Actor::Board { .. })),
        comment: None,
        is_hidden: false,
        by_program: false,
    }
}

/// A question is answered. With `goes_on`, its task waited for nothing else, and
/// with `wakes`, its agent hears that from here.
pub(crate) async fn went_on(
    state: &AppState,
    actor: &Actor,
    before: &Issue,
    (goes_on, wakes): (bool, bool),
) {
    state.log_bell.ring(before.company_id);
    if !goes_on {
        return;
    }
    // It is saved by then, whatever becomes of telling it.
    match state.store.get_issue(before.id).await {
        Ok(after) => {
            let details = issue_change(before, &after);
            let (action, entity) = ("issue.updated", ("issue", before.id));
            note_change(state, actor, before.company_id, action, entity, &details).await;
            if wakes {
                task_wakes::changed(state, actor, before, &after).await;
            }
        }
        Err(err) => tracing::warn!(%err, issue = %before.id, "nobody hears that a task goes on"),
    }
}

/// Terminal-once claim via the pinned store op; `None` from the op
/// (already resolved) is a 409. Returns the re-read handler row.
async fn claim_resolution(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    row: &InteractionRow,
    new_status: &'static str,
    result: &Value,
) -> Result<InteractionRow, ApiError> {
    let (resolved_agent, resolved_run, resolved_user) = resolver_stamp(actor);
    if new_status != "cancelled" {
        let answer = NewAnswer {
            question: row.id,
            status: new_status,
            result: result.clone(),
            by: (resolved_agent, resolved_run, resolved_user),
        };
        let by = board_event_actor(actor);
        let note = result["reason"].as_str();
        let how = answered_on_board(actor, &by, new_status == "accepted", note);
        let on = (issue.company_id, issue.id);
        let settled = state.store.settle_question(on, &answer, None, how).await?;
        let settled = settled.ok_or_else(|| {
            ApiError::conflict(
                "interaction_already_resolved: Interaction has already been resolved",
            )
        })?;
        went_on(state, actor, issue, (settled.goes_on, true)).await;
        return fetch_interaction_scoped(state, issue, row.id).await;
    }
    let stamp = fmt_time(now());
    let claimed = state
        .store
        .claim_interaction_resolution(
            issue.company_id,
            issue.id,
            row.id,
            new_status,
            &result.to_string(),
            resolved_agent,
            resolved_run,
            resolved_user,
            &stamp,
        )
        .await
        .map_err(ApiError::from)?;
    if claimed.is_none() {
        return Err(ApiError::conflict(
            "interaction_already_resolved: Interaction has already been resolved",
        ));
    }
    fetch_interaction_scoped(state, issue, row.id).await
}

/// Post-commit wake enqueue (contract 4.3). Gates: issue open,
/// assignee present, server-evaluated continuation policy allows
/// (`wake_assignee`, or `wake_assignee_on_accept` + accepted /
/// answered). Silent no-wake is correct; a wake failure is logged
/// loudly and never rolls back the resolution.
pub(crate) async fn wake_after_resolution(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    row: &InteractionRow,
    source: &str,
) {
    if issue.status.is_terminal() {
        return;
    }
    let Some(assignee) = issue.assignee_agent_id else {
        return;
    };
    let policy_allows = row.continuation_policy == "wake_assignee"
        || (row.continuation_policy == "wake_assignee_on_accept"
            && (row.status == "accepted" || row.status == "answered"));
    if !policy_allows {
        return;
    }
    let (actor_type, actor_id) = match actor {
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::Board { .. } => ("user", board_user_id(actor)),
        Actor::None => return,
    };
    let payload = json!({
        "issueId": issue.id,
        "interactionId": row.id,
        "interactionKind": row.kind,
        "interactionStatus": row.status,
        "sourceCommentId": row.source_comment_id,
        "sourceRunId": row.source_run_id,
        "mutation": "interaction",
    });
    let idempotency_key = format!("interaction:{}:{}", row.id, row.status);
    if let Err(err) = state
        .store
        .enqueue_wakeup(
            issue.company_id,
            assignee,
            Some(issue.id),
            source,
            None,
            &payload,
            Some(&idempotency_key),
            Some(actor_type),
            Some(&actor_id),
        )
        .await
        && !matches!(err, paperclip_db::StoreError::NotStartedByOthers)
    {
        tracing::error!(%err, interaction_id=%row.id, "interaction wake enqueue failed after commit");
    }
}

fn require_json_object(body: &Value) -> Result<(), ApiError> {
    if body.as_object().is_some() {
        Ok(())
    } else {
        Err(validation("request body must be a JSON object"))
    }
}

/// Optional trimmed `reason` (<=4000 chars); blank counts as absent.
fn opt_reason(body: &Value) -> Result<Option<String>, ApiError> {
    match body.get("reason") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if char_count(trimmed) > 4000 {
                return Err(validation("field reason exceeds 4000 characters"));
            }
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(validation("field reason must be a string")),
    }
}

/// Optional `selectedOptionIds`: trimmed 1..120 strings, unique, at
/// most 200 (upstream `REQUEST_CHECKBOX_CONFIRMATION_OPTION_LIMIT`).
fn opt_selected_option_ids(body: &Value) -> Result<Option<Vec<String>>, ApiError> {
    match body.get("selectedOptionIds") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            if items.len() > 200 {
                return Err(validation(
                    "field selectedOptionIds must contain at most 200 items",
                ));
            }
            let mut out: Vec<String> = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(validation(
                        "field selectedOptionIds entries must be strings",
                    ));
                };
                let trimmed = p_check_trimmed(text, "selectedOptionIds", 1, 120)?;
                if out.contains(&trimmed) {
                    return Err(validation("field selectedOptionIds must be unique"));
                }
                out.push(trimmed);
            }
            Ok(Some(out))
        }
        Some(_) => Err(validation("field selectedOptionIds must be an array")),
    }
}

/// Checkbox selection resolution (upstream
/// `resolveSelectedCheckboxConfirmationOptions`): body selection or
/// the payload defaults, validated against the payload options and
/// min/max counts, returned in payload-option order.
fn resolve_checkbox_selection(
    row: &InteractionRow,
    supplied: Option<&[String]>,
) -> Result<Vec<String>, ApiError> {
    let option_ids: Vec<String> = row
        .payload
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| option.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let default_ids: Vec<String> = row
        .payload
        .get("defaultSelectedOptionIds")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let selected: Vec<String> = supplied.map(<[String]>::to_vec).unwrap_or(default_ids);
    for option_id in &selected {
        if !option_ids.contains(option_id) {
            return Err(validation(format!(
                "Unknown checkbox confirmation optionId: {option_id}"
            )));
        }
    }
    let count = selected.len() as i64;
    let min_selected = row
        .payload
        .get("minSelected")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if count < min_selected {
        return Err(validation(format!(
            "Select at least {min_selected} checkbox confirmation option(s)"
        )));
    }
    if let Some(max_selected) = row.payload.get("maxSelected").and_then(Value::as_i64)
        && count > max_selected
    {
        return Err(validation(format!(
            "Select no more than {max_selected} checkbox confirmation option(s)"
        )));
    }
    Ok(option_ids
        .into_iter()
        .filter(|id| selected.contains(id))
        .collect())
}

pub(crate) async fn log_resolution(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    row: &InteractionRow,
    action: &str,
    reason: Option<&str>,
) {
    let mut details = json!({
        "interactionId": row.id,
        "interactionKind": row.kind,
        "interactionStatus": row.status,
    });
    if let Some(reason) = reason {
        details["reason"] = json!(reason);
    }
    let outcome = match (action, row.status.as_str()) {
        ("issue.thread_interaction_accepted", "accepted") => Some("approved"),
        ("issue.thread_interaction_rejected", _) => Some("changes_requested"),
        ("issue.thread_interaction_answered", "answered") => Some("answered"),
        ("issue.thread_interaction_skipped", _) => Some("skipped"),
        ("issue.thread_interaction_withdrawn" | "issue.thread_interaction_cancelled", _) => {
            Some("withdrawn")
        }
        _ => None,
    };
    if let Some(outcome) = outcome {
        Handled::question(
            row.id,
            issue.id.to_string(),
            (row.addressee_user_id.clone(), row.addressee_agent_id),
            outcome,
            reason,
        )
        .note_in(&state.store, issue.company_id, actor, &mut details)
        .await;
    }
    log_activity_best_effort(
        state,
        actor,
        issue.company_id,
        action,
        "issue_thread_interaction",
        row.id,
        details,
    )
    .await;
}

fn accepted(row: &InteractionRow, selected: Option<&[String]>) -> Result<Value, ApiError> {
    let mut result = json!({ "version": 1, "outcome": "accepted" });
    if row.kind == "request_checkbox_confirmation" {
        result["selectedOptionIds"] = json!(resolve_checkbox_selection(row, selected)?);
    }
    Ok(result)
}

fn rejected(row: &InteractionRow, reason: Option<&str>) -> Result<Value, ApiError> {
    if row.payload.get("rejectRequiresReason") == Some(&Value::Bool(true)) && reason.is_none() {
        return Err(validation(
            "A decline reason is required for this confirmation",
        ));
    }
    Ok(json!({ "version": 1, "outcome": "rejected", "reason": reason }))
}

pub(crate) async fn accept_interaction(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let (issue, row) = load_interaction_for_resolve(&state, &actor, &id, &interaction_id).await?;
    evaluate_resolver_audience(&actor, &row, false, None)?;
    if row.kind == "connection_intent" {
        return Err(ApiError::validation(
            "Connection intents must be resolved through the connection intent endpoints"
                .to_owned(),
        ));
    }
    if row.kind == "suggest_tasks" {
        return Err(validation(
            "suggest_tasks accept effects are deferred: task creation on accept is not implemented",
        ));
    }
    if row.kind != "request_confirmation" && row.kind != "request_checkbox_confirmation" {
        return Err(validation(format!(
            "accept is not supported for interaction kind {}",
            row.kind
        )));
    }
    if let Some(request) = tool_request_of(&state, &row).await? {
        require_json_object(&body)?;
        let remembers = body.get("rememberAction") == Some(&Value::Bool(true));
        let company = issue.company_id;
        approve_action_request_inner(&state, &actor, request, company, remembers).await?;
        let saved = fetch_interaction_scoped(&state, &issue, row.id).await?;
        return ok(saved.to_value(false));
    }
    if governed_payload(&row) {
        return Err(validation(
            "governed interaction resolution is not supported",
        ));
    }
    require_issue_open_for_resolve(&issue)?;
    require_json_object(&body)?;
    if body.get("rememberAction") == Some(&Value::Bool(true)) {
        return Err(validation(
            "Remembered permission is only supported for tool reviews",
        ));
    }
    let selected = opt_selected_option_ids(&body)?;
    let result = accepted(&row, selected.as_deref())?;
    let updated = claim_resolution(&state, &actor, &issue, &row, "accepted", &result).await?;
    wake_after_resolution(&state, &actor, &issue, &updated, "issue.interaction.accept").await;
    log_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.thread_interaction_accepted",
        None,
    )
    .await;
    ok(updated.to_value(false))
}

async fn reject_interaction(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let (issue, row) = load_interaction_for_resolve(&state, &actor, &id, &interaction_id).await?;
    evaluate_resolver_audience(&actor, &row, false, None)?;
    if row.kind == "connection_intent" {
        return Err(ApiError::validation(
            "Connection intents must be resolved through the connection intent endpoints"
                .to_owned(),
        ));
    }
    if row.kind != "request_confirmation" && row.kind != "request_checkbox_confirmation" {
        return Err(validation(format!(
            "reject is not supported for interaction kind {}",
            row.kind
        )));
    }
    if let Some(request) = tool_request_of(&state, &row).await? {
        require_json_object(&body)?;
        let (company, reason) = (issue.company_id, opt_reason(&body)?);
        let why = reason.as_deref();
        decline_action_request_inner(&state, &actor, request, company, why).await?;
        let saved = fetch_interaction_scoped(&state, &issue, row.id).await?;
        return ok(saved.to_value(false));
    }
    if governed_payload(&row) {
        return Err(validation(
            "governed interaction resolution is not supported",
        ));
    }
    require_issue_open_for_resolve(&issue)?;
    require_json_object(&body)?;
    let reason = opt_reason(&body)?;
    let result = rejected(&row, reason.as_deref())?;
    let updated = claim_resolution(&state, &actor, &issue, &row, "rejected", &result).await?;
    wake_after_resolution(&state, &actor, &issue, &updated, "issue.interaction.reject").await;
    log_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.thread_interaction_rejected",
        reason.as_deref(),
    )
    .await;
    ok(updated.to_value(false))
}

/// What an agent says a person has answered.
struct ToldAnswer {
    comment: Uuid,
    is_yes: bool,
    selected: Option<Vec<String>>,
    reason: Option<String>,
}

impl ToldAnswer {
    fn read(body: &Value) -> Result<Self, ApiError> {
        require_json_object(body)?;
        let known = ["commentId", "decision", "selectedOptionIds", "reason"];
        if let Some(other) = body
            .as_object()
            .and_then(|body| body.keys().find(|key| !known.contains(&key.as_str())))
        {
            return Err(validation(format!("unknown field: {other}")));
        }
        let comment = opt_uuid_field(body, "commentId")?
            .ok_or_else(|| validation("missing or invalid required field: commentId"))?;
        let is_yes = match body.get("decision").and_then(Value::as_str) {
            Some("accept") => true,
            Some("reject") => false,
            _ => return Err(validation("field decision must be accept or reject")),
        };
        let selected = opt_selected_option_ids(body)?;
        if !is_yes && selected.is_some() {
            return Err(validation("Selections apply only to acceptance"));
        }
        Ok(Self {
            comment,
            is_yes,
            selected,
            reason: opt_reason(body)?,
        })
    }

    /// Whether `row` was already answered with the same.
    fn is_saved_in(&self, row: &InteractionRow) -> bool {
        let Some(saved) = &row.result else {
            return false;
        };
        let mut before: Vec<&str> = saved["selectedOptionIds"]
            .as_array()
            .map(|ids| ids.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut told: Vec<&str> = self.selected.iter().flatten().map(String::as_str).collect();
        before.sort_unstable();
        told.sort_unstable();
        row.status == self.status()
            && saved["commentId"] == json!(self.comment)
            && before == told
            && (self.is_yes || saved["reason"].as_str() == self.reason.as_deref())
    }

    fn status(&self) -> &'static str {
        if self.is_yes { "accepted" } else { "rejected" }
    }
}

/// Who wrote the comment, if it can be an answer to `row`.
fn who_answered(facts: &AnswerFacts, row: &InteractionRow) -> Result<String, ApiError> {
    if !facts.is_run_of_task {
        return Err(ApiError::forbidden(
            "Only the active responding run can record a conversational decision",
        ));
    }
    let answer = facts.answer.as_ref().filter(|answer| {
        !is_low_trust_quarantined(answer.source_trust.as_ref())
            && answer.created_at >= row.created_at
            && answer.body.trim() != "/new"
    });
    let Some((answer, author)) = answer.and_then(|it| Some((it, it.author.clone()?))) else {
        return Err(validation(
            "The answer must be a user message posted after this confirmation on the same task",
        ));
    };
    let is_other = |person: &Option<String>| person.as_ref().is_some_and(|id| *id != author);
    if is_other(&facts.talk_person) || is_other(&facts.run_person) {
        return Err(ApiError::forbidden(
            "The answer is not from this conversation's user",
        ));
    }
    if let Some(began_at) = &facts.talk_began_at
        && [&row.created_at, &answer.created_at, &facts.run_created_at]
            .iter()
            .any(|at| *at <= began_at)
    {
        return Err(ApiError::conflict(
            "A new conversation cannot answer a previous session's confirmation",
        ));
    }
    if !answer.is_latest {
        return Err(ApiError::conflict(
            "A newer user message must be considered before resolving this confirmation",
        ));
    }
    Ok(author)
}

/// Whether the agent may pass on what a person answered to a question that
/// only people may answer.
fn may_pass_on(facts: &AnswerFacts, row: &InteractionRow) -> bool {
    let most = facts.governance[row.kind.as_str()]["cap"].as_str();
    let is_for_somebody = row.addressee_user_id.is_some()
        || facts.talk_person.is_some()
        || facts.run_person.is_some();
    is_for_somebody
        && !is_set(&row.payload, "qualityReview")
        && !matches!(most, Some("human_only" | "board_only"))
}

/// `POST /issues/{id}/interactions/{interactionId}/resolve-from-comment`: a
/// person has answered in a comment, and the agent that works on the task
/// records it (P42). The comment is where the answer comes from; whether the
/// question may be answered is decided by who the agent is.
async fn resolve_from_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let task = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let Actor::Agent {
        agent_id,
        run_id: Some(run),
        ..
    } = &actor
    else {
        return Err(ApiError::forbidden(
            "Conversational resolution requires the responding agent run",
        ));
    };
    let told = ToldAnswer::read(&body)?;
    let at = AnswerAt {
        company: task.company_id,
        task: task.id,
        agent: *agent_id,
        run: *run,
        comment: told.comment,
    };
    let facts = state.store.answer_facts(at).await?.ok_or_else(|| {
        ApiError::forbidden("Only the active responding run can record a conversational decision")
    })?;
    let question = state
        .store
        .get_interaction(task.company_id, task.id, path_uuid(&interaction_id)?)
        .await?
        .ok_or_else(|| ApiError::not_found("interaction not found"))?;
    let row = interaction_row_from_value(&question)?;
    if !["request_confirmation", "request_checkbox_confirmation"].contains(&row.kind.as_str()) {
        return Err(validation(
            "Only confirmation cards can be answered from a conversation",
        ));
    }
    if is_governed(&row.payload) {
        return Err(ApiError::forbidden(
            "Governed actions must use their dedicated approval controls",
        ));
    }
    let author = who_answered(&facts, &row)?;
    let mut answers = actor.clone();
    if let Actor::Agent {
        relayed_human_user_id,
        ..
    } = &mut answers
    {
        *relayed_human_user_id = may_pass_on(&facts, &row).then(|| author.clone());
    }
    evaluate_resolver_audience(&answers, &row, false, None)?;
    let is_checkbox = row.kind == "request_checkbox_confirmation";
    if is_checkbox && told.is_yes && told.selected.is_none() {
        return Err(validation(
            "Record the user's explicit selection; checkbox defaults are not an answer",
        ));
    }
    if !is_checkbox && told.selected.is_some() {
        return Err(validation(
            "Selections apply only to checkbox confirmations",
        ));
    }
    if row.status != "pending" {
        if !told.is_saved_in(&row) {
            return Err(ApiError::conflict(
                "This confirmation already has a different decision",
            ));
        }
        return ok(json!({ "interaction": row.to_value(false), "deduplicated": true }));
    }
    require_issue_open_for_resolve(&task)?;
    let mut result = if told.is_yes {
        accepted(&row, told.selected.as_deref())?
    } else {
        rejected(&row, told.reason.as_deref())?
    };
    result["commentId"] = json!(told.comment);
    let by = board_event_actor(&actor);
    let saved = state
        .store
        .settle_in_words(at, &facts, &question, (told.status(), &result), &by);
    let Some(goes_on) = saved.await? else {
        return Err(ApiError::conflict(
            "The task, its conversation or this confirmation has just changed; read them again",
        ));
    };
    went_on(&state, &actor, &task, (goes_on, true)).await;
    // No wake-up: the agent that records the answer is the one that waited.
    let mut details = json!({
        "interactionId": row.id,
        "interactionKind": row.kind,
        "interactionStatus": told.status(),
        "responseCommentId": told.comment,
        "responseUserId": author,
        "source": "conversation_reply",
    });
    if row.effective_resolver_policy == "human_only" {
        details["resolverPolicy"] = json!("human_only");
        details["resolution"] = json!("relayed_human_decision");
    }
    log_activity_best_effort(
        &state,
        &actor,
        task.company_id,
        &format!("issue.thread_interaction_{}", told.status()),
        "issue_thread_interaction",
        row.id,
        details,
    )
    .await;
    let saved = fetch_interaction_scoped(&state, &task, row.id).await?;
    ok(json!({ "interaction": saved.to_value(false), "deduplicated": false }))
}

/// Respond body validation (upstream `askUserQuestionsAnswerSchema`):
/// answers array <=64 of `{questionId 1..160, optionIds <=129 of
/// 1..160, otherText <=100000}`; stored normalized (trimmed ids,
/// unknown fields dropped). `summaryMarkdown` is multiline
/// normalized, then <=20000 chars, nullable.
fn parse_respond(body: &Value) -> Result<Value, ApiError> {
    let items = match body.get("answers") {
        Some(Value::Array(items)) => items,
        _ => return Err(validation("missing or invalid required field: answers")),
    };
    if items.len() > 64 {
        return Err(validation("field answers must contain at most 64 items"));
    }
    let mut answers: Vec<Value> = Vec::with_capacity(items.len());
    for item in items {
        if item.as_object().is_none() {
            return Err(validation("answers entries must be objects"));
        }
        let question_id = p_req_trimmed(item, "questionId", 1, 160)?;
        let option_items = match item.get("optionIds") {
            Some(Value::Array(values)) => values,
            _ => return Err(validation("missing or invalid required field: optionIds")),
        };
        if option_items.len() > 129 {
            return Err(validation("field optionIds must contain at most 129 items"));
        }
        let mut option_ids: Vec<String> = Vec::with_capacity(option_items.len());
        for value in option_items {
            let Some(text) = value.as_str() else {
                return Err(validation("field optionIds entries must be strings"));
            };
            option_ids.push(p_check_trimmed(text, "optionIds", 1, 160)?);
        }
        let mut answer = json!({ "questionId": question_id, "optionIds": option_ids });
        match item.get("otherText") {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) => {
                if char_count(text) > 100_000 {
                    return Err(validation("field otherText exceeds 100000 characters"));
                }
                answer["otherText"] = json!(text);
            }
            Some(_) => return Err(validation("field otherText must be a string")),
        }
        answers.push(answer);
    }
    let summary = match body.get("summaryMarkdown") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(text)) => {
            let normalized = normalize_multiline(text);
            if char_count(&normalized) > 20_000 {
                return Err(validation("field summaryMarkdown exceeds 20000 characters"));
            }
            Value::String(normalized)
        }
        Some(_) => return Err(validation("field summaryMarkdown must be a string")),
    };
    Ok(json!({ "version": 1, "answers": answers, "summaryMarkdown": summary }))
}

pub(crate) async fn respond_interaction(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let (issue, row) = load_interaction_for_resolve(&state, &actor, &id, &interaction_id).await?;
    evaluate_resolver_audience(&actor, &row, false, None)?;
    if row.kind != "ask_user_questions" {
        return Err(validation(format!(
            "respond is not supported for interaction kind {}",
            row.kind
        )));
    }
    require_issue_open_for_resolve(&issue)?;
    require_json_object(&body)?;
    let result = parse_respond(&body)?;
    let result_json = result.to_string();
    let (answered_agent, answered_run, answered_user) = resolver_stamp(&actor);
    let stamp = fmt_time(now());
    // Claim + delivery row in ONE tx (contract 4.4); the delivery
    // consumer is deferred, so the row persists unconsumed. The
    // assignee is woken as for the other cards.
    let mut tx = state.store.begin_tree_write(issue.company_id).await?;
    let claimed = paperclip_db::Store::claim_interaction_resolution_tx(
        &mut tx,
        issue.company_id,
        issue.id,
        row.id,
        "answered",
        &result_json,
        answered_agent,
        answered_run,
        answered_user.clone(),
        &stamp,
    )
    .await
    .map_err(ApiError::from)?;
    let Some(question) = claimed else {
        return Err(ApiError::conflict(
            "interaction_already_resolved: Interaction has already been resolved",
        ));
    };
    paperclip_db::Store::insert_question_delivery_tx(
        &mut tx,
        issue.company_id,
        issue.id,
        row.id,
        answered_agent,
        answered_user,
        &result_json,
    )
    .await
    .map_err(ApiError::from)?;
    let by = board_event_actor(&actor);
    let note = result["summaryMarkdown"].as_str();
    let how = answered_on_board(&actor, &by, true, note);
    let (_, goes_on) = paperclip_db::Store::after_answer_on(&mut tx, &question, how).await?;
    tx.commit().await.map_err(db_err)?;
    went_on(&state, &actor, &issue, (goes_on, true)).await;
    let updated = fetch_interaction_scoped(&state, &issue, row.id).await?;
    log_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.thread_interaction_answered",
        None,
    )
    .await;
    wake_after_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.interaction.respond",
    )
    .await;
    ok(updated.to_value(false))
}

pub(crate) async fn withdraw_interaction(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let (issue, row) = load_interaction_for_resolve(&state, &actor, &id, &interaction_id).await?;
    // Withdraw gate (contract 4.2): board, or the creator agent, or
    // the current assignee agent — agent actors need run attribution.
    match &actor {
        Actor::Board { .. } => {}
        Actor::Agent {
            agent_id, run_id, ..
        } => {
            if run_id.is_none() {
                return Err(ApiError::validation(
                    "interaction_run_attribution_required: A valid authenticated agent run is required to resolve this issue-thread interaction",
                ));
            }
            if row.created_by_agent_id != Some(*agent_id)
                && issue.assignee_agent_id != Some(*agent_id)
            {
                return Err(ApiError::forbidden(
                    "Only the interaction creator, current issue assignee, or a board user may withdraw it",
                ));
            }
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    }
    require_json_object(&body)?;
    let reason = opt_reason(&body)?;
    let reason_value = reason.clone().map(Value::String).unwrap_or(Value::Null);
    let result = if row.kind == "ask_user_questions" {
        json!({
            "version": 1,
            "outcome": "withdrawn",
            "reason": reason_value,
            "answers": [],
            "summaryMarkdown": Value::Null,
        })
    } else {
        json!({ "version": 1, "outcome": "withdrawn", "reason": reason_value })
    };
    let updated = claim_resolution(&state, &actor, &issue, &row, "cancelled", &result).await?;
    wake_after_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.interaction.withdraw",
    )
    .await;
    log_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.thread_interaction_withdrawn",
        reason.as_deref(),
    )
    .await;
    ok(updated.to_value(false))
}

pub(crate) async fn dismiss_interaction(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
) -> JsonResult {
    // Board-only gate before the load (contract 4.2); no evaluator,
    // no status claim, no wake — dismissed stamps only.
    actor.require_board()?;
    let (issue, row) = load_interaction_for_resolve(&state, &actor, &id, &interaction_id).await?;
    let stamp = fmt_time(now());
    let dismissed = state
        .store
        .dismiss_interaction(
            issue.company_id,
            issue.id,
            row.id,
            board_user_id(&actor),
            &stamp,
        )
        .await
        .map_err(ApiError::from)?;
    if dismissed.is_none() {
        return Err(ApiError::conflict("interaction already dismissed"));
    }
    let updated = fetch_interaction_scoped(&state, &issue, row.id).await?;
    log_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.thread_interaction_dismissed",
        None,
    )
    .await;
    ok(updated.to_value(false))
}

/// Upstream `isAppQuestionCardKey` (mcp-elicitation): an app's
/// question card, by idempotency-key prefix. Skip wakes only these.
fn is_app_question_card_key(key: Option<&str>) -> bool {
    key.is_some_and(|key| {
        key.starts_with("mcp-elicit:")
            || key.starts_with("mcp-task-input:")
            || key.starts_with("mcp-elicitation:")
    })
}

async fn skip_interaction(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    // Board-only route (upstream parity); the board evaluator still
    // applies (addressee / creator-exclusion for the board user).
    actor.require_board()?;
    let (issue, row) = load_interaction_for_resolve(&state, &actor, &id, &interaction_id).await?;
    evaluate_resolver_audience(&actor, &row, false, None)?;
    if row.kind != "ask_user_questions" {
        return Err(validation(
            "skip is supported only for ask_user_questions interactions",
        ));
    }
    require_issue_open_for_resolve(&issue)?;
    require_json_object(&body)?;
    let reason = opt_reason(&body)?;
    let reason_value = reason.clone().map(Value::String).unwrap_or(Value::Null);
    let result = json!({
        "version": 1,
        "outcome": "skipped",
        "reason": reason_value.clone(),
        "answers": [],
        "cancelled": true,
        "cancellationReason": reason_value,
        "summaryMarkdown": Value::Null,
    });
    let updated = claim_resolution(&state, &actor, &issue, &row, "cancelled", &result).await?;
    if is_app_question_card_key(row.idempotency_key.as_deref()) {
        wake_after_resolution(&state, &actor, &issue, &updated, "issue.interaction.skip").await;
    }
    log_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.thread_interaction_skipped",
        reason.as_deref(),
    )
    .await;
    ok(updated.to_value(false))
}

async fn cancel_interaction(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    // Board-only route (upstream parity), ask_user_questions only.
    actor.require_board()?;
    let (issue, row) = load_interaction_for_resolve(&state, &actor, &id, &interaction_id).await?;
    evaluate_resolver_audience(&actor, &row, false, None)?;
    if row.kind != "ask_user_questions" {
        return Err(validation(
            "Only ask_user_questions interactions can be cancelled",
        ));
    }
    require_issue_open_for_resolve(&issue)?;
    require_json_object(&body)?;
    let reason = opt_reason(&body)?;
    let result = json!({
        "version": 1,
        "answers": [],
        "cancelled": true,
        "cancellationReason": reason.clone().map(Value::String).unwrap_or(Value::Null),
        "summaryMarkdown": Value::Null,
    });
    let updated = claim_resolution(&state, &actor, &issue, &row, "cancelled", &result).await?;
    wake_after_resolution(&state, &actor, &issue, &updated, "issue.interaction.cancel").await;
    log_resolution(
        &state,
        &actor,
        &issue,
        &updated,
        "issue.thread_interaction_cancelled",
        reason.as_deref(),
    )
    .await;
    ok(updated.to_value(false))
}

/// Verdict store errors → wire: validation-grade `InvalidData`
/// (wrong kind, unknown item, bad shape, reason rules) is a 422
/// here, not a 500; NotFound/Conflict pass through.
fn p13_verdict_store_error(err: paperclip_db::StoreError) -> ApiError {
    match err {
        paperclip_db::StoreError::InvalidData(field, message) => {
            ApiError::validation(format!("{field}: {message}"))
        }
        other => ApiError::from(other),
    }
}

/// Post-commit verdict wake (upstream
/// `queueResolvedInteractionContinuationWakeup` verdicts arm):
/// same continuation-policy gate as `wake_after_resolution`,
/// source `issue.interaction.verdicts`, idempotency key
/// `request_item_verdicts:{issueId}:{interactionId}:{bucket}`
/// with a 2000 ms bucket (`buildRequestItemVerdictsWakeIdempotencyKey`).
/// Called only when at least one item was newly resolved.
async fn wake_after_verdicts(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    row: &InteractionRow,
    newly_resolved_item_ids: &[String],
) {
    if issue.status.is_terminal() {
        return;
    }
    let Some(assignee) = issue.assignee_agent_id else {
        return;
    };
    let policy_allows = row.continuation_policy == "wake_assignee"
        || (row.continuation_policy == "wake_assignee_on_accept"
            && (row.status == "accepted" || row.status == "answered"));
    if !policy_allows {
        return;
    }
    let (actor_type, actor_id) = match actor {
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::Board { .. } => ("user", board_user_id(actor)),
        Actor::None => return,
    };
    let bucket = (now().unix_timestamp_nanos() / 1_000_000) / 2_000;
    let idempotency_key = format!("request_item_verdicts:{}:{}:{}", issue.id, row.id, bucket);
    let payload = json!({
        "issueId": issue.id,
        "interactionId": row.id,
        "interactionKind": row.kind,
        "interactionStatus": row.status,
        "sourceCommentId": row.source_comment_id,
        "sourceRunId": row.source_run_id,
        "itemVerdicts": {
            "newlyResolvedItemIds": newly_resolved_item_ids,
            "coalesceWindowMs": 2_000,
        },
        "newlyResolvedItemIds": newly_resolved_item_ids,
        "mutation": "interaction",
    });
    if let Err(err) = state
        .store
        .enqueue_wakeup(
            issue.company_id,
            assignee,
            Some(issue.id),
            "issue.interaction.verdicts",
            None,
            &payload,
            Some(&idempotency_key),
            Some(actor_type),
            Some(&actor_id),
        )
        .await
        && !matches!(err, paperclip_db::StoreError::NotStartedByOthers)
    {
        tracing::error!(%err, interaction_id=%row.id, "verdict wake enqueue failed after commit");
    }
}

/// `POST /interactions/{id}/verdicts` (Phase 13 T3 wave C):
/// partial item verdicts merge in ONE store tx; the response is
/// the interaction projection. Wrong kind / unknown item / bad
/// shape → 422; closed issue → 409; answered replay returns the
/// current row with no wake.
async fn submit_interaction_verdicts(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, interaction_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> JsonResult {
    let (issue, row) = load_interaction_for_resolve(&state, &actor, &id, &interaction_id).await?;
    evaluate_resolver_audience(&actor, &row, false, None)?;
    require_issue_open_for_resolve(&issue)?;
    require_json_object(&body)?;
    let (resolved_agent, resolved_run, resolved_user) = resolver_stamp(&actor);
    let stamp = fmt_time(now());
    let applied = state
        .store
        .apply_interaction_verdicts(
            issue.company_id,
            issue.id,
            row.id,
            &body,
            resolved_agent,
            resolved_run,
            resolved_user,
            &stamp,
        )
        .await
        .map_err(p13_verdict_store_error)?;
    let newly_resolved_item_ids: Vec<String> = applied
        .get("newlyResolvedItemIds")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let complete = applied
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let updated = fetch_interaction_scoped(&state, &issue, row.id).await?;
    let submitted_count = body
        .get("verdicts")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let action = if updated.status == "expired" {
        "issue.thread_interaction_expired"
    } else {
        "issue.thread_interaction_item_verdicts_submitted"
    };
    let mut details = json!({
        "interactionId": updated.id,
        "interactionKind": updated.kind,
        "interactionStatus": updated.status,
        "submittedVerdictCount": submitted_count,
        "newlyResolvedItemCount": newly_resolved_item_ids.len(),
        "newlyResolvedItemIds": newly_resolved_item_ids,
        "complete": complete,
    });
    if updated.status == "answered" && !newly_resolved_item_ids.is_empty() {
        let asked = (
            updated.addressee_user_id.clone(),
            updated.addressee_agent_id,
        );
        Handled::question(updated.id, issue.id.to_string(), asked, "answered", None)
            .note_in(&state.store, issue.company_id, &actor, &mut details)
            .await;
    }
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        action,
        "issue",
        issue.id,
        details,
    )
    .await;
    if !newly_resolved_item_ids.is_empty() {
        wake_after_verdicts(&state, &actor, &issue, &updated, &newly_resolved_item_ids).await;
    }
    ok(updated.to_value(false))
}

// -- tests -----------------------------------------------------------------
//
// Direct router assembly (no lib.rs wiring yet — INT owns that):
// in-memory SQLite, the contract 0010/0011 DDL applied by the
// fixture below (drop it when Lane D registers the migrations),
// board via the local_trusted loopback-peer seam, agents via
// Bearer keys. Ports: none bound (oneshot).

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority, IssueStatus};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::hash_agent_key;
    use crate::config::Config;

    struct Seed {
        agent_a: Uuid,
        agent_a2: Uuid,
        agent_b: Uuid,
        issue_a: Uuid,
        issue_unassigned: Uuid,
        issue_terminal: Uuid,
        issue_b: Uuid,
        comment_a: Uuid,
        run_a2: Uuid,
        run_b: Uuid,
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

    async fn make_issue(
        store: &paperclip_db::Store,
        company_id: Uuid,
        title: &str,
        assignee: Option<Uuid>,
    ) -> Uuid {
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
                    assignee_agent_id: assignee,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue")
            .id
    }

    async fn make_run(
        store: &paperclip_db::Store,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Uuid,
    ) -> Uuid {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(issue_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(store.pool())
        .await
        .expect("run row");
        id
    }

    async fn setup() -> (axum::Router, paperclip_db::Store, Seed) {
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
        let agent_a2 = make_agent(&store, company_a.id, "Reviewer", "key-a2").await;
        let agent_b = make_agent(&store, company_b.id, "Outsider", "key-b").await;
        let issue_a = make_issue(&store, company_a.id, "Issue A", Some(agent_a)).await;
        let issue_unassigned = make_issue(&store, company_a.id, "Open Issue", None).await;
        let issue_terminal = make_issue(&store, company_a.id, "Closing Issue", Some(agent_a)).await;
        let issue_b = make_issue(&store, company_b.id, "Issue B", None).await;
        let comment_a = store
            .create_comment(
                company_a.id,
                issue_a,
                Some(agent_a),
                None,
                None,
                "first note",
                None,
                None,
            )
            .await
            .expect("comment a");
        let run_a2 = make_run(&store, company_a.id, agent_a2, issue_a).await;
        let run_b = make_run(&store, company_b.id, agent_b, issue_b).await;
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        let seed = Seed {
            agent_a,
            agent_a2,
            agent_b,
            issue_a,
            issue_unassigned,
            issue_terminal,
            issue_b,
            comment_a,
            run_a2,
            run_b,
        };
        (routes().with_state(state), store, seed)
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

    async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn doc_uri(issue: Uuid, key: &str) -> String {
        format!("/api/issues/{issue}/documents/{key}")
    }

    fn docs_uri(issue: Uuid) -> String {
        format!("/api/issues/{issue}/documents")
    }

    fn interactions_uri(issue: Uuid) -> String {
        format!("/api/issues/{issue}/interactions")
    }

    /// Raw revision row insert simulating a concurrent writer whose
    /// revision committed inside our write window (the race the
    /// guarded UPDATE + unique-violation mapping must answer 409,
    /// never 500-with-orphan-revision).
    async fn insert_raw_revision(
        store: &paperclip_db::Store,
        company_id: Uuid,
        document_id: Uuid,
        revision_number: i64,
    ) {
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO document_revisions (id, company_id, document_id, revision_number, \
             title, format, body, change_summary, created_by_agent_id, created_by_user_id, \
             created_by_run_id, created_at) \
             VALUES (?, ?, ?, ?, 'r', 'markdown', 'race', NULL, NULL, NULL, NULL, ?)",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(document_id.to_string())
        .bind(revision_number)
        .bind(&stamp)
        .execute(store.pool())
        .await
        .expect("raw revision row");
    }

    #[tokio::test]
    async fn document_update_race_collision_answers_409() {
        let (router, store, seed) = setup().await;
        let uri = doc_uri(seed.issue_a, "race-doc");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &uri,
                "key-a",
                Some(json!({"format": "markdown", "body": "v1"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let document_id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
        let company_id: Uuid = body["companyId"].as_str().unwrap().parse().unwrap();
        let rev1 = body["latestRevisionId"].as_str().unwrap().to_owned();
        insert_raw_revision(&store, company_id, document_id, 2).await;
        // Base still matches the denormalized latest, but revision 2
        // already exists: the write must lose with 409, not 500.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &uri,
                "key-a",
                Some(json!({
                    "format": "markdown", "body": "v2",
                    "baseRevisionId": rev1,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["latestRevisionNumber"], json!(1));
    }

    #[tokio::test]
    async fn document_restore_race_collision_answers_409() {
        let (router, store, seed) = setup().await;
        let uri = doc_uri(seed.issue_a, "restore-race");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &uri,
                "key-a",
                Some(json!({"format": "markdown", "body": "v1"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let document_id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
        let company_id: Uuid = body["companyId"].as_str().unwrap().parse().unwrap();
        let rev1 = body["latestRevisionId"].as_str().unwrap().to_owned();
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &uri,
                "key-a",
                Some(json!({
                    "format": "markdown", "body": "v2",
                    "baseRevisionId": rev1,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Concurrent winner's revision 3 lands first; restoring
        // revision 1 must lose with 409, not 500.
        insert_raw_revision(&store, company_id, document_id, 3).await;
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &format!("{uri}/revisions/{rev1}/restore"),
                "key-a",
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[tokio::test]
    async fn document_create_update_restore_round_trip() {
        let (router, _store, seed) = setup().await;
        let uri = doc_uri(seed.issue_a, "plan");

        // Create: 201, revision 1, exact shape keys, server authorship
        // (spoofed author fields in the body are ignored).
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &uri,
                "key-a",
                Some(json!({
                    "title": " Plan ",
                    "format": "markdown",
                    "body": "hello\\nworld",
                    "changeSummary": "first",
                    "createdByAgentId": seed.agent_b.to_string(),
                    "createdByUserId": "spoofed",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let expected_keys: std::collections::BTreeSet<&str> = [
            "id",
            "companyId",
            "issueId",
            "key",
            "title",
            "format",
            "body",
            "latestRevisionId",
            "latestRevisionNumber",
            "createdByAgentId",
            "createdByUserId",
            "updatedByAgentId",
            "updatedByUserId",
            "lockedAt",
            "lockedByAgentId",
            "lockedByUserId",
            "sourceTrust",
            "createdAt",
            "updatedAt",
        ]
        .into_iter()
        .collect();
        let keys: std::collections::BTreeSet<&str> = body
            .as_object()
            .expect("document object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, expected_keys);
        assert_eq!(body["key"], json!("plan"));
        assert_eq!(body["title"], json!("Plan"), "title stored trimmed");
        assert_eq!(
            body["body"],
            json!("hello\nworld"),
            "multiline normalization"
        );
        assert_eq!(body["latestRevisionNumber"], json!(1));
        assert_eq!(body["createdByAgentId"], json!(seed.agent_a.to_string()));
        assert_eq!(body["createdByUserId"], Value::Null);
        assert_eq!(body["sourceTrust"], Value::Null);
        assert_eq!(body["lockedAt"], Value::Null);
        let rev1 = body["latestRevisionId"]
            .as_str()
            .expect("rev1 id")
            .to_owned();

        // GET one (uppercase key normalizes) + GET missing 404.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &doc_uri(seed.issue_a, "PLAN"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["latestRevisionId"], json!(rev1));
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, &doc_uri(seed.issue_a, "nope"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Revisions of a missing document: upstream parity 200 [].
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &doc_uri(seed.issue_a, "nope"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}/revisions", doc_uri(seed.issue_a, "nope")),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));

        // Update without baseRevisionId -> 409; stale base -> 409 and
        // no new revision; create-with-base on a new key -> 409.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({"format": "markdown", "body": "v2"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({
                    "format": "markdown", "body": "v2",
                    "baseRevisionId": Uuid::new_v4(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &doc_uri(seed.issue_a, "other-doc"),
                Some(json!({
                    "format": "markdown", "body": "x",
                    "baseRevisionId": rev1,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Correct base -> 200 revision 2; revisions list DESC; single
        // revision carries isLatest.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({
                    "format": "markdown", "body": "v2 body",
                    "baseRevisionId": rev1,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["latestRevisionNumber"], json!(2));
        assert_eq!(body["body"], json!("v2 body"));
        assert_eq!(
            body["title"],
            Value::Null,
            "title fully replaced (absent = null)"
        );
        let rev2 = body["latestRevisionId"]
            .as_str()
            .expect("rev2 id")
            .to_owned();

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/revisions"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let revisions = body.as_array().expect("revisions array");
        assert_eq!(revisions.len(), 2, "stale-base attempts wrote no revision");
        assert_eq!(revisions[0]["revisionNumber"], json!(2));
        assert_eq!(revisions[1]["revisionNumber"], json!(1));
        assert_eq!(revisions[1]["changeSummary"], json!("first"));

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/revisions/{rev1}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["isLatest"], json!(false));
        assert_eq!(body["createdByRunId"], Value::Null);
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/revisions/{rev2}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["isLatest"], json!(true));

        // Restore rev1 -> new revision 3 with summary; restoring the
        // latest revision 409s; foreign revision 404s.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/revisions/{rev1}/restore"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["latestRevisionNumber"], json!(3));
        assert_eq!(body["body"], json!("hello\nworld"));
        assert_eq!(body["title"], json!("Plan"));
        let rev3 = body["latestRevisionId"]
            .as_str()
            .expect("rev3 id")
            .to_owned();

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/revisions/{rev3}/restore"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &doc_uri(seed.issue_a, "second-doc"),
                Some(json!({"format": "markdown", "body": "second"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let foreign_rev = body["latestRevisionId"]
            .as_str()
            .expect("foreign rev")
            .to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/revisions/{foreign_rev}/restore"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // List ordering (key ASC) + system-key filter.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &doc_uri(seed.issue_a, "continuation-summary"),
                Some(json!({"format": "markdown", "body": "sys"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &docs_uri(seed.issue_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let keys: Vec<&str> = body
            .as_array()
            .expect("documents array")
            .iter()
            .map(|d| d["key"].as_str().expect("key"))
            .collect();
        assert_eq!(
            keys,
            vec!["plan", "second-doc"],
            "system keys filtered by default"
        );
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}?includeSystem=true", docs_uri(seed.issue_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let keys: Vec<&str> = body
            .as_array()
            .expect("documents array")
            .iter()
            .map(|d| d["key"].as_str().expect("key"))
            .collect();
        assert_eq!(keys, vec!["continuation-summary", "plan", "second-doc"]);
    }

    #[tokio::test]
    async fn document_validation_matrix() {
        let (router, _store, seed) = setup().await;
        let good = json!({"format": "markdown", "body": "x"});

        // Invalid keys: bad chars (URL-encoded space), 65 chars.
        for uri in [
            doc_uri(seed.issue_a, "bad%20key!"),
            doc_uri(seed.issue_a, &"a".repeat(65)),
            doc_uri(seed.issue_a, "-leading-dash"),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::PUT, &uri, Some(good.clone())),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {body}");
        }

        // PUT validation: format, body cap (post-normalization),
        // title/changeSummary caps, malformed baseRevisionId.
        let uri = doc_uri(seed.issue_a, "caps");
        let cases: Vec<Value> = vec![
            json!({"body": "x"}),
            json!({"format": "html", "body": "x"}),
            json!({"format": "markdown", "body": "x".repeat(524_289)}),
            json!({"format": "markdown", "body": "x", "title": "t".repeat(201)}),
            json!({"format": "markdown", "body": "x", "changeSummary": "c".repeat(501)}),
            json!({"format": "markdown", "body": "x", "baseRevisionId": "not-a-uuid"}),
            json!({"format": "markdown"}),
        ];
        for payload in cases {
            let (status, body) = send(
                router.clone(),
                board_request(Method::PUT, &uri, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // Exactly at the body cap is accepted.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({"format": "markdown", "body": "x".repeat(524_288)})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["latestRevisionNumber"], json!(1));
    }

    #[tokio::test]
    async fn document_locks_and_write_auth() {
        let (router, _store, seed) = setup().await;
        let uri = doc_uri(seed.issue_a, "locked-doc");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({"format": "markdown", "body": "v1"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let rev1 = body["latestRevisionId"].as_str().expect("rev1").to_owned();

        // Non-assignee agent PUT -> 403; assignee agent PUT on the
        // unassigned issue -> ok (covered again below via board).
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &uri,
                "key-a2",
                Some(json!({"format": "markdown", "body": "v2", "baseRevisionId": rev1})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Agent lock -> 403 (board-only, after load).
        let (status, body) = send(
            router.clone(),
            agent_request(Method::POST, &format!("{uri}/lock"), "key-a", None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Board lock 200 + lockedAt; idempotent re-lock 200.
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &format!("{uri}/lock"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["lockedAt"].is_string(), "{body}");
        assert_eq!(body["lockedByUserId"], json!("local-board"));
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &format!("{uri}/lock"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // PUT + restore on a locked document -> 409 (board and agent).
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({"format": "markdown", "body": "v2", "baseRevisionId": rev1})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &uri,
                "key-a",
                Some(json!({"format": "markdown", "body": "v2", "baseRevisionId": rev1})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/revisions/{rev1}/restore"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Unlock clears; idempotent re-unlock 200; PUT works again.
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &format!("{uri}/unlock"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["lockedAt"], Value::Null);
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &format!("{uri}/unlock"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({"format": "markdown", "body": "v2", "baseRevisionId": rev1})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["latestRevisionNumber"], json!(2));

        // Unassigned issue: any same-company agent may write.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &doc_uri(seed.issue_unassigned, "open-doc"),
                "key-a2",
                Some(json!({"format": "markdown", "body": "open"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // Cross-company: 404 on reads and writes, never 403.
        for req in [
            agent_request(
                Method::GET,
                &doc_uri(seed.issue_b, "locked-doc"),
                "key-a",
                None,
            ),
            agent_request(
                Method::PUT,
                &doc_uri(seed.issue_b, "x-doc"),
                "key-a",
                Some(json!({"format": "markdown", "body": "x"})),
            ),
            agent_request(Method::GET, &docs_uri(seed.issue_b), "key-a", None),
            agent_request(
                Method::POST,
                &format!("{}/lock", doc_uri(seed.issue_b, "x-doc")),
                "key-a",
                None,
            ),
        ] {
            let (status, body) = send(router.clone(), req).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        }
        // Malformed issue UUID -> 404.
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, "/api/issues/not-a-uuid/documents", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    fn suggest_payload() -> Value {
        json!({
            "version": 1,
            "tasks": [
                {"clientKey": "t1", "title": "Do the thing"},
                {"clientKey": "t2", "title": "Second", "priority": "high"},
            ],
        })
    }

    fn ask_payload() -> Value {
        json!({
            "version": 1,
            "questions": [{
                "id": "q1",
                "prompt": "Which color?",
                "selectionMode": "single",
                "options": [
                    {"id": "red", "label": "Red"},
                    {"id": "other", "label": "Other", "freeText": true},
                ],
            }],
        })
    }

    fn confirmation_payload() -> Value {
        json!({"version": 1, "prompt": "Ship it?"})
    }

    fn checkbox_payload() -> Value {
        json!({
            "version": 1,
            "prompt": "Pick extras",
            "options": [
                {"id": "a", "label": "A"},
                {"id": "b", "label": "B"},
            ],
        })
    }

    #[tokio::test]
    async fn interactions_create_each_kind_with_defaults() {
        let (router, _store, seed) = setup().await;
        let uri = interactions_uri(seed.issue_a);

        // suggest_tasks: wake_assignee default, payload verbatim.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &uri,
                "key-a",
                Some(json!({"kind": "suggest_tasks", "payload": suggest_payload()})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["kind"], json!("suggest_tasks"));
        assert_eq!(body["status"], json!("pending"));
        assert_eq!(body["continuationPolicy"], json!("wake_assignee"));
        assert_eq!(body["resolverPolicy"], json!("anyone"));
        assert_eq!(body["requestedResolverPolicy"], json!("anyone"));
        assert_eq!(body["effectiveResolverPolicy"], json!("anyone"));
        assert_eq!(body["resolverPolicyProvenance"], json!("inherited"));
        assert_eq!(body["effectiveResolverPolicySource"], json!("requested"));
        assert_eq!(body["createdByAgentId"], json!(seed.agent_a.to_string()));
        assert_eq!(body["createdByUserId"], Value::Null);
        assert_eq!(body["payload"], suggest_payload());
        assert_eq!(body["result"], Value::Null);
        assert_eq!(body["originCommentIds"], json!([]));
        assert!(body.get("legacyResolverPolicyAliases").is_none(), "{body}");

        // ask_user_questions: supersedeOnUserComment default applied.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                Some(json!({"kind": "ask_user_questions", "payload": ask_payload()})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["continuationPolicy"], json!("wake_assignee"));
        assert_eq!(body["createdByUserId"], json!("local-board"));
        assert_eq!(body["payload"]["supersedeOnUserComment"], json!(false));

        // request_confirmation: continuation none; allowDeclineReason
        // default true; legacy resolver alias canonicalized.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                Some(json!({
                    "kind": "request_confirmation",
                    "resolverPolicy": "board_only",
                    "payload": confirmation_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["continuationPolicy"], json!("none"));
        assert_eq!(body["resolverPolicy"], json!("human_only"));
        assert_eq!(body["requestedResolverPolicy"], json!("human_only"));
        assert_eq!(body["resolverPolicyProvenance"], json!("explicit"));
        assert_eq!(body["payload"]["allowDeclineReason"], json!(true));
        assert_eq!(body["payload"]["supersedeOnUserComment"], json!(false));

        // request_checkbox_confirmation: checkbox defaults applied.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                Some(json!({
                    "kind": "request_checkbox_confirmation",
                    "payload": checkbox_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["continuationPolicy"], json!("wake_assignee"));
        assert_eq!(body["payload"]["defaultSelectedOptionIds"], json!([]));
        assert_eq!(body["payload"]["minSelected"], json!(0));
        assert_eq!(body["payload"]["allowDeclineReason"], json!(true));

        // List order = creation order (created_at ASC, id ASC).
        let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let kinds: Vec<&str> = body
            .as_array()
            .expect("interactions array")
            .iter()
            .map(|i| i["kind"].as_str().expect("kind"))
            .collect();
        assert_eq!(
            kinds,
            vec![
                "suggest_tasks",
                "ask_user_questions",
                "request_confirmation",
                "request_checkbox_confirmation",
            ]
        );
    }

    #[tokio::test]
    async fn interactions_idempotency_and_terminal_rules() {
        let (router, store, seed) = setup().await;
        let uri = interactions_uri(seed.issue_a);
        let request_body = json!({
            "kind": "suggest_tasks",
            "idempotencyKey": "key-1",
            "payload": suggest_payload(),
        });

        let (status, body) = send(
            router.clone(),
            agent_request(Method::POST, &uri, "key-a", Some(request_body.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let first_id = body["id"].clone();
        assert_eq!(body["idempotencyKey"], json!("key-1"));

        // Replay (same creator + equivalent request): same id, no dup.
        let (status, body) = send(
            router.clone(),
            agent_request(Method::POST, &uri, "key-a", Some(request_body.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["id"], first_id);
        let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 1);

        // Same key, different payload -> 409. Same key, different
        // creator (board) -> 409.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &uri,
                "key-a",
                Some(json!({
                    "kind": "suggest_tasks",
                    "idempotencyKey": "key-1",
                    "payload": {"version": 1, "tasks": [{"clientKey": "z", "title": "Other"}]},
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &uri, Some(request_body.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Terminal issue: fresh create 409; replay-after-close of a
        // pre-close create returns the existing row (201).
        let term_uri = interactions_uri(seed.issue_terminal);
        let term_body = json!({
            "kind": "request_confirmation",
            "idempotencyKey": "term-1",
            "payload": confirmation_payload(),
        });
        let (status, body) = send(
            router.clone(),
            agent_request(Method::POST, &term_uri, "key-a", Some(term_body.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let term_id = body["id"].clone();

        store
            .set_issue_status(seed.issue_terminal, IssueStatus::Done, None)
            .await
            .expect("close issue");

        let (status, body) = send(
            router.clone(),
            agent_request(Method::POST, &term_uri, "key-a", Some(term_body.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "replay after close: {body}");
        assert_eq!(body["id"], term_id);
        assert_eq!(
            body["status"],
            json!("pending"),
            "stored row returned as-is on POST"
        );

        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &term_uri,
                "key-a",
                Some(json!({
                    "kind": "request_confirmation",
                    "payload": confirmation_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // GET list presents the pending row on a terminal issue as
        // synthetic-expired without writing.
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &term_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body.as_array().expect("array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["status"], json!("expired"));
        assert_eq!(items[0]["result"]["outcome"], json!("issue_closed"));
        assert_eq!(items[0]["result"]["version"], json!(1));
        assert!(items[0]["resolvedAt"].is_string(), "{body}");
        let stored_status: String =
            sqlx::query_scalar("SELECT status FROM issue_thread_interactions WHERE id = ?")
                .bind(term_id.as_str().expect("term id"))
                .fetch_one(store.pool())
                .await
                .expect("stored status");
        assert_eq!(stored_status, "pending", "presentation must not write");
    }

    #[tokio::test]
    async fn interactions_create_guards() {
        let (router, _store, seed) = setup().await;
        let uri = interactions_uri(seed.issue_a);

        // Both addressees -> 422 (parse-level).
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                Some(json!({
                    "kind": "suggest_tasks",
                    "addresseeAgentId": seed.agent_a2,
                    "addresseeUserId": "user-9",
                    "payload": suggest_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Self-addressee by the creating agent -> 422.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &uri,
                "key-a",
                Some(json!({
                    "kind": "suggest_tasks",
                    "addresseeAgentId": seed.agent_a,
                    "payload": suggest_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Foreign-company / unknown addressee agent -> 422. Valid
        // same-company addressee -> 201.
        for addressee in [seed.agent_b, Uuid::new_v4()] {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &uri,
                    Some(json!({
                        "kind": "suggest_tasks",
                        "addresseeAgentId": addressee,
                        "payload": suggest_payload(),
                    })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &uri,
                "key-a",
                Some(json!({
                    "kind": "suggest_tasks",
                    "addresseeAgentId": seed.agent_a2,
                    "sourceCommentId": seed.comment_a,
                    "payload": suggest_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["addresseeAgentId"], json!(seed.agent_a2.to_string()));
        assert_eq!(
            body["originCommentIds"],
            json!([seed.comment_a.to_string()])
        );

        // Bad sourceCommentId / sourceRunId -> 422; foreign run -> 422;
        // ask_user_questions run owned by another agent -> 422; the
        // owning agent's own run is accepted.
        for (key, extra) in [
            ("key-a", json!({"sourceCommentId": Uuid::new_v4()})),
            ("key-a", json!({"sourceRunId": Uuid::new_v4()})),
            ("key-a", json!({"sourceRunId": seed.run_b})),
        ] {
            let mut payload = json!({"kind": "suggest_tasks", "payload": suggest_payload()});
            payload
                .as_object_mut()
                .expect("object")
                .extend(extra.as_object().expect("extra object").clone());
            let (status, body) = send(
                router.clone(),
                agent_request(Method::POST, &uri, key, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &uri,
                "key-a",
                Some(json!({
                    "kind": "ask_user_questions",
                    "sourceRunId": seed.run_a2,
                    "payload": ask_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &uri,
                "key-a2",
                Some(json!({
                    "kind": "ask_user_questions",
                    "sourceRunId": seed.run_a2,
                    "payload": ask_payload(),
                })),
            ),
        )
        .await;
        // key-a2 is not the assignee of issue_a: the run check passes
        // (422 would fire first otherwise), the write gate answers 403.
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // toolAction server-owned -> 422.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                Some(json!({
                    "kind": "request_confirmation",
                    "payload": {"version": 1, "prompt": "Go?", "toolAction": {"x": 1}},
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Non-assignee agent create -> 403; cross-company -> 404.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &uri,
                "key-a2",
                Some(json!({"kind": "suggest_tasks", "payload": suggest_payload()})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &interactions_uri(seed.issue_b),
                "key-a",
                Some(json!({"kind": "suggest_tasks", "payload": suggest_payload()})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn interactions_payload_validation_matrix() {
        let (router, _store, seed) = setup().await;
        let uri = interactions_uri(seed.issue_a);
        let many_tasks: Vec<Value> = (0..51)
            .map(|i| json!({"clientKey": format!("t{i}"), "title": "x"}))
            .collect();
        let cases: Vec<Value> = vec![
            // Verdicts kind is supported but this payload lacks the
            // required prompt/items; missing kind, bad continuation,
            // and missing payload also refuse here.
            json!({"kind": "request_item_verdicts", "payload": {"version": 1}}),
            json!({"payload": suggest_payload()}),
            json!({"kind": "suggest_tasks", "continuationPolicy": "sometimes", "payload": suggest_payload()}),
            json!({"kind": "suggest_tasks"}),
            json!({"kind": "suggest_tasks", "payload": {"version": 2, "tasks": []}}),
            // suggest_tasks violations.
            json!({"kind": "suggest_tasks", "payload": {"version": 1, "tasks": [
                {"clientKey": "dup", "title": "a"}, {"clientKey": "dup", "title": "b"}]}}),
            json!({"kind": "suggest_tasks", "payload": {"version": 1, "tasks": many_tasks}}),
            json!({"kind": "suggest_tasks", "payload": {"version": 1, "tasks": [
                {"clientKey": "a", "title": "t", "assigneeAgentId": seed.agent_a2, "assigneeUserId": "u1"}]}}),
            // ask_user_questions violations.
            json!({"kind": "ask_user_questions", "payload": {"version": 1, "questions": [
                {"id": "q", "prompt": "p", "selectionMode": "single", "options": [{"id": "o", "label": "l"}]},
                {"id": "q", "prompt": "p", "selectionMode": "single", "options": [{"id": "o", "label": "l"}]}]}}),
            json!({"kind": "ask_user_questions", "payload": {"version": 1, "questions": [
                {"id": "q", "prompt": "p", "selectionMode": "single", "options": [
                    {"id": "o", "label": "l"}, {"id": "o", "label": "l2"}]}]}}),
            json!({"kind": "ask_user_questions", "payload": {"version": 1, "questions": [
                {"id": "q", "prompt": "p", "selectionMode": "single", "options": [
                    {"id": "o1", "label": "l", "freeText": true},
                    {"id": "o2", "label": "l2", "freeText": true}]}]}}),
            json!({"kind": "ask_user_questions", "payload": {"version": 1, "questionSet": {"schema": "paperclip.question_set.v1", "questions": []}}}),
            // request_confirmation violations.
            json!({"kind": "request_confirmation", "payload": {"version": 1, "prompt": "p", "secretProposal": {"x": 1}}}),
            json!({"kind": "request_confirmation", "payload": {"version": 1, "prompt": "   "}}),
            json!({"kind": "request_confirmation", "payload": {"version": 1, "prompt": "p", "target": {"type": "issue_document", "key": "bad key!", "revisionId": Uuid::new_v4()}}}),
            // checkbox violations.
            json!({"kind": "request_checkbox_confirmation", "payload": {"version": 1, "prompt": "p",
                "options": [{"id": "a", "label": "A"}], "minSelected": 1, "maxSelected": 0}}),
            json!({"kind": "request_checkbox_confirmation", "payload": {"version": 1, "prompt": "p",
                "options": [{"id": "a", "label": "A"}], "defaultSelectedOptionIds": ["nope"]}}),
            json!({"kind": "request_checkbox_confirmation", "payload": {"version": 1, "prompt": "p",
                "options": [{"id": "a", "label": "A"}], "minSelected": 2}}),
        ];
        for payload in cases {
            let (status, body) = send(
                router.clone(),
                board_request(Method::POST, &uri, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // A well-formed targeted confirmation is accepted (shape
        // validation only; the revision need not exist yet).
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                Some(json!({
                    "kind": "request_confirmation",
                    "payload": {"version": 1, "prompt": "Review plan",
                        "target": {"type": "issue_document", "key": "plan",
                                   "revisionId": Uuid::new_v4()}},
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    #[tokio::test]
    async fn document_put_flips_stale_confirmation_targets() {
        let (router, _store, seed) = setup().await;
        let doc = doc_uri(seed.issue_a, "plan");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &doc,
                Some(json!({"format": "markdown", "body": "v1"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let rev1 = body["latestRevisionId"].as_str().expect("rev1").to_owned();

        let uri = interactions_uri(seed.issue_a);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                Some(json!({
                    "kind": "request_confirmation",
                    "payload": {"version": 1, "prompt": "Approve plan",
                        "target": {"type": "issue_document", "key": "plan",
                                   "revisionId": rev1}},
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["status"], json!("pending"));

        // PUT rev2 supersedes rev1: the pending confirmation flips.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &doc,
                Some(json!({
                    "format": "markdown", "body": "v2",
                    "baseRevisionId": rev1,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body.as_array().expect("array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["status"], json!("expired"));
        assert_eq!(items[0]["result"]["outcome"], json!("stale_target"));
        assert_eq!(items[0]["result"]["staleTarget"]["revisionId"], json!(rev1));
        assert_eq!(items[0]["result"]["staleTarget"]["key"], json!("plan"));
        assert!(items[0]["resolvedAt"].is_string(), "{body}");
        assert_eq!(items[0]["resolvedByUserId"], json!("local-board"));
    }

    // -- Phase 8 (contract sections 4/5): resolve/wake + DELETE +
    // locked-redirect. Run-token actors are constructed in-process
    // (mint + set_run_token over the seed run row); API-key agents
    // must NOT resolve (422 attribution).

    const RUN_SECRET: &str = "phase8-test-secret-0123456789";

    async fn setup_with_secret() -> (axum::Router, paperclip_db::Store, Seed) {
        let (_router, store, seed) = setup().await;
        let config = Config::from_getter(|key| match key {
            "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.to_owned()),
            _ => None,
        })
        .expect("secret config");
        let state = AppState::new(store.clone(), config);
        (routes().with_state(state), store, seed)
    }

    async fn run_actor(
        store: &paperclip_db::Store,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Uuid,
    ) -> (String, Uuid) {
        let run_id = make_run(store, company_id, agent_id, issue_id).await;
        let token = crate::services::run_token::mint_run_token(
            RUN_SECRET.as_bytes(),
            "default",
            agent_id,
            company_id,
            run_id,
            "user-1",
        );
        store
            .set_run_token(
                run_id,
                &crate::auth::sha256_hex(&token),
                now() + time::Duration::hours(1),
            )
            .await
            .expect("set run token");
        (token, run_id)
    }

    fn run_request(
        method: Method,
        uri: &str,
        token: &str,
        run_id: Uuid,
        body: Option<Value>,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
            .header("x-paperclip-run-id", run_id.to_string())
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    fn anon_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    fn verb_uri(issue: Uuid, interaction_id: Uuid, verb: &str) -> String {
        format!("/api/issues/{issue}/interactions/{interaction_id}/{verb}")
    }

    async fn create_board_interaction(router: &axum::Router, issue: Uuid, body: Value) -> Value {
        let (status, created) = send(
            router.clone(),
            board_request(Method::POST, &interactions_uri(issue), Some(body)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        created
    }

    async fn queued_run_count(store: &paperclip_db::Store, agent_id: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE agent_id = ? AND status = 'queued'",
        )
        .bind(agent_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("queued count")
    }

    async fn delivery_count(store: &paperclip_db::Store, interaction_id: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM issue_question_deliveries WHERE interaction_id = ?",
        )
        .bind(interaction_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("delivery count")
    }

    async fn wakeup_payload(store: &paperclip_db::Store, idempotency_key: &str) -> Option<Value> {
        let row =
            sqlx::query("SELECT payload FROM agent_wakeup_requests WHERE idempotency_key = ?")
                .bind(idempotency_key)
                .fetch_optional(store.pool())
                .await
                .expect("wakeup row");
        row.map(|row| {
            let text: String = sqlx::Row::try_get(&row, "payload").expect("payload text");
            serde_json::from_str(&text).expect("payload json")
        })
    }

    #[tokio::test]
    async fn create_source_run_tightening() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;
        let uri = interactions_uri(seed.issue_a);

        // Run-token actor, body absent -> stored actor run.
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &uri,
                &token,
                run_id,
                Some(json!({"kind": "suggest_tasks", "payload": suggest_payload()})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["sourceRunId"], json!(run_id.to_string()));

        // Run-token actor, body equal -> accepted.
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &uri,
                &token,
                run_id,
                Some(json!({
                    "kind": "suggest_tasks",
                    "sourceRunId": run_id,
                    "payload": suggest_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // Run-token actor, body is another run -> 422.
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &uri,
                &token,
                run_id,
                Some(json!({
                    "kind": "suggest_tasks",
                    "sourceRunId": seed.run_a2,
                    "payload": suggest_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // API-key agent, foreign run on a NON-ask kind -> 422 (the
        // Phase 8 flip: this was 201 before tightening).
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &uri,
                "key-a",
                Some(json!({
                    "kind": "suggest_tasks",
                    "sourceRunId": seed.run_a2,
                    "payload": suggest_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Board-created row keeps the body value.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                Some(json!({
                    "kind": "suggest_tasks",
                    "sourceRunId": seed.run_a2,
                    "payload": suggest_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["sourceRunId"], json!(seed.run_a2.to_string()));

        // A key speaks only for runs that worked for its own person.
        let own = json!({
            "kind": "suggest_tasks", "sourceRunId": run_id, "payload": suggest_payload(),
        });
        for (person, status, answer) in [
            (
                Some("somebody-else"),
                "running",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (None, "queued", StatusCode::UNPROCESSABLE_ENTITY),
            (Some("user-1"), "queued", StatusCode::UNPROCESSABLE_ENTITY),
            (None, "running", StatusCode::CREATED),
        ] {
            let sql = "UPDATE heartbeat_runs SET responsible_user_id = ?, status = ? WHERE id = ?";
            sqlx::query(sql)
                .bind(person)
                .bind(status)
                .bind(run_id.to_string())
                .execute(store.pool())
                .await
                .unwrap();
            let request = agent_request(Method::POST, &uri, "key-a", Some(own.clone()));
            let (status, body) = send(router.clone(), request).await;
            assert_eq!(status, answer, "{person:?} {body}");
        }
    }

    #[tokio::test]
    async fn create_write_gate_precedes_run_existence_oracle() {
        // Phase 8 review LOW: the write gate now runs before the
        // sourceRunId existence/company/agent checks, so a
        // same-company non-assignee learns nothing about a named
        // run (403, never the old distinguishing 422s). The
        // assignee still gets the precise 422.
        let (router, _store, seed) = setup().await;
        let uri = interactions_uri(seed.issue_a);

        for probe in [seed.run_b, Uuid::new_v4()] {
            let (status, body) = send(
                router.clone(),
                agent_request(
                    Method::POST,
                    &uri,
                    "key-a2",
                    Some(json!({
                        "kind": "suggest_tasks",
                        "sourceRunId": probe,
                        "payload": suggest_payload(),
                    })),
                ),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "non-assignee probe of {probe}: {body}"
            );
        }

        let (status, body) = send(
            router,
            agent_request(
                Method::POST,
                &uri,
                "key-a",
                Some(json!({
                    "kind": "suggest_tasks",
                    "sourceRunId": seed.run_b,
                    "payload": suggest_payload(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    fn evaluator_row() -> InteractionRow {
        InteractionRow {
            id: Uuid::new_v4(),
            company_id: Uuid::new_v4(),
            issue_id: Uuid::new_v4(),
            kind: "request_confirmation".to_owned(),
            status: "pending".to_owned(),
            continuation_policy: "wake_assignee".to_owned(),
            requested_resolver_policy: "anyone".to_owned(),
            effective_resolver_policy: "anyone".to_owned(),
            resolver_policy_provenance: "explicit".to_owned(),
            effective_resolver_policy_source: "requested".to_owned(),
            idempotency_key: None,
            origin_comment_ids: "[]".to_owned(),
            source_comment_id: None,
            source_run_id: None,
            title: None,
            summary: None,
            created_by_agent_id: None,
            addressee_agent_id: None,
            addressee_user_id: None,
            created_by_user_id: None,
            resolved_by_agent_id: None,
            resolved_by_run_id: None,
            resolved_by_user_id: None,
            payload: json!({"version": 1, "prompt": "Go?"}),
            result: None,
            resolved_at: None,
            dismissed_at: None,
            dismissed_by_user_id: None,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            updated_at: "2026-01-01T00:00:00.000Z".to_owned(),
        }
    }

    fn board_actor() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: crate::auth::BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(run_id: Option<Uuid>) -> Actor {
        Actor::Agent {
            agent_id: Uuid::new_v4(),
            company_id: Uuid::new_v4(),
            responsible_user_id: "user-1".to_owned(),
            run_id,
            relayed_human_user_id: None,
        }
    }

    fn relayed_agent_actor(run_id: Uuid, relayed_user: &str) -> Actor {
        Actor::Agent {
            agent_id: Uuid::new_v4(),
            company_id: Uuid::new_v4(),
            responsible_user_id: "user-1".to_owned(),
            run_id: Some(run_id),
            relayed_human_user_id: Some(relayed_user.to_owned()),
        }
    }

    fn agent_id_of(actor: &Actor) -> Uuid {
        match actor {
            Actor::Agent { agent_id, .. } => *agent_id,
            _ => unreachable!(),
        }
    }

    /// An agent at work on a task, and what is said there.
    struct Talk {
        router: axum::Router,
        store: paperclip_db::Store,
        task: Uuid,
        token: String,
        run: Uuid,
    }

    impl Talk {
        /// The run works for `user-1`.
        async fn begin() -> Self {
            let (router, store, seed) = setup_with_secret().await;
            let task = seed.issue_a;
            let company = store.get_issue(task).await.expect("task").company_id;
            let (token, run) = run_actor(&store, company, seed.agent_a, task).await;
            let talk = Self {
                router,
                store,
                task,
                token,
                run,
            };
            let run = run.to_string();
            talk.change("UPDATE issues SET execution_run_id = ? WHERE id = ?", &run)
                .await;
            sqlx::query("UPDATE heartbeat_runs SET responsible_user_id = 'user-1' WHERE id = ?")
                .bind(&run)
                .execute(talk.store.pool())
                .await
                .expect("run");
            talk
        }

        /// `sql` with `value`, for the task.
        async fn change(&self, sql: &'static str, value: &str) {
            sqlx::query(sql)
                .bind(value)
                .bind(self.task.to_string())
                .execute(self.store.pool())
                .await
                .expect("change");
        }

        async fn posts(&self, uri: &str, body: Value) -> (StatusCode, Value) {
            let request = run_request(Method::POST, uri, &self.token, self.run, Some(body));
            send(self.router.clone(), request).await
        }

        /// The agent asks. Asked a minute ago, so that what is said is later.
        async fn asks(&self, policy: &str, kind: &str, payload: Value) -> Uuid {
            let body = json!({ "kind": kind, "resolverPolicy": policy, "payload": payload });
            let (status, card) = self.posts(&interactions_uri(self.task), body).await;
            assert_eq!(status, StatusCode::CREATED, "{card}");
            let id = card["id"].as_str().expect("id");
            sqlx::query("UPDATE issue_thread_interactions SET created_at = ? WHERE id = ?")
                .bind(fmt_time(now() - time::Duration::minutes(1)))
                .bind(id)
                .execute(self.store.pool())
                .await
                .expect("asked");
            id.parse().expect("id")
        }

        async fn asks_to_ship(&self, policy: &str) -> Uuid {
            self.asks(policy, "request_confirmation", confirmation_payload())
                .await
        }

        /// A person says something, `seconds` from now.
        async fn hears(&self, person: &str, said: &str, seconds: i64) -> Uuid {
            let id = new_id();
            let at = fmt_time(now() + time::Duration::seconds(seconds));
            sqlx::query(
                "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, \
                     author_type, body, created_at, updated_at) \
                 SELECT ?, company_id, id, ?, 'user', ?, ?, ? FROM issues WHERE id = ?",
            )
            .bind(id.to_string())
            .bind(person)
            .bind(said)
            .bind(&at)
            .bind(&at)
            .bind(self.task.to_string())
            .execute(self.store.pool())
            .await
            .expect("comment");
            id
        }

        async fn records(&self, card: Uuid, body: Value) -> (StatusCode, Value) {
            let uri = verb_uri(self.task, card, "resolve-from-comment");
            self.posts(&uri, body).await
        }

        async fn records_yes(&self, card: Uuid, comment: Uuid) -> (StatusCode, Value) {
            self.records(card, json!({ "commentId": comment, "decision": "accept" }))
                .await
        }
    }

    #[tokio::test]
    async fn an_agent_records_what_a_person_answered_in_words() {
        let talk = Talk::begin().await;
        let card = talk.asks_to_ship("human_only").await;
        let yes = talk.hears("user-1", "yes, do it", 0).await;

        // The agent cannot say yes itself.
        let (status, body) = talk
            .posts(&verb_uri(talk.task, card, "accept"), json!({}))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body) = talk.records_yes(card, yes).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["deduplicated"], json!(false));
        let saved = &body["interaction"];
        assert_eq!(saved["status"], json!("accepted"));
        assert_eq!(saved["result"]["commentId"], json!(yes));
        assert_eq!(saved["resolvedByRunId"], json!(talk.run));
        assert_eq!(saved["resolvedByUserId"], Value::Null);

        let details: String = sqlx::query_scalar(
            "SELECT details FROM activity_log WHERE action = 'issue.thread_interaction_accepted'",
        )
        .fetch_one(talk.store.pool())
        .await
        .expect("feed");
        let details: Value = serde_json::from_str(&details).expect("details");
        assert_eq!(details["responseUserId"], json!("user-1"));
        assert_eq!(details["resolution"], json!("relayed_human_decision"));

        // The same again changes nothing, another answer is refused.
        let (status, body) = talk.records_yes(card, yes).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["deduplicated"], json!(true));
        let no = json!({ "commentId": yes, "decision": "reject", "reason": "changed my mind" });
        let (status, body) = talk.records(card, no).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    #[tokio::test]
    async fn only_the_last_word_of_the_right_person_is_an_answer() {
        let talk = Talk::begin().await;
        let before = talk.hears("user-1", "yes to whatever comes", -120).await;
        let card = talk.asks_to_ship("human_only").await;
        let (status, body) = talk.records_yes(card, before).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        let other = talk.hears("user-2", "yes", 1).await;
        let (status, body) = talk.records_yes(card, other).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let yes = talk.hears("user-1", "yes", 2).await;
        let wait = talk.hears("user-1", "no, wait", 3).await;
        let (status, body) = talk.records_yes(card, yes).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        for sql in [
            "UPDATE issue_comments SET author_type = 'agent' WHERE id = ?",
            "UPDATE issue_comments SET author_type = 'user', source_trust = \
                 '{\"preset\":\"low_trust_review\",\"disposition\":\"quarantined\"}' WHERE id = ?",
            "UPDATE issue_comments SET source_trust = NULL, body = ' /new ' WHERE id = ?",
            "UPDATE issue_comments SET body = 'yes', created_by_run_id = 'x' WHERE id = ?",
        ] {
            sqlx::query(sql)
                .bind(wait.to_string())
                .execute(talk.store.pool())
                .await
                .expect("comment");
            let (status, body) = talk.records_yes(card, wait).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{sql}: {body}");
        }
    }

    #[tokio::test]
    async fn words_do_not_answer_what_people_must_answer_on_the_card() {
        let talk = Talk::begin().await;
        let yes = talk.hears("user-1", "yes", 60).await;

        // What needs its own approval.
        let card = talk.asks_to_ship("anyone").await;
        for key in ["toolAction", "secretProposal", "connectionAuthorization"] {
            let payload = json!({ "version": 1, "prompt": "Ship it?", key: { "id": "x" } });
            sqlx::query("UPDATE issue_thread_interactions SET payload = ? WHERE id = ?")
                .bind(payload.to_string())
                .bind(card.to_string())
                .execute(talk.store.pool())
                .await
                .expect("payload");
            let (status, body) = talk.records_yes(card, yes).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{key}: {body}");
        }

        // What was asked of somebody else.
        let card = talk.asks_to_ship("human_only").await;
        sqlx::query(
            "UPDATE issue_thread_interactions SET addressee_user_id = 'user-2' WHERE id = ?",
        )
        .bind(card.to_string())
        .execute(talk.store.pool())
        .await
        .expect("addressee");
        let (status, body) = talk.records_yes(card, yes).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // What the company wants people to answer themselves.
        let card = talk.asks_to_ship("human_only").await;
        let cap = r#"{"request_confirmation":{"cap":"human_only"}}"#;
        let sql = "UPDATE companies SET interaction_resolver_governance = ? \
             WHERE id = (SELECT company_id FROM issues WHERE id = ?)";
        talk.change(sql, cap).await;
        let (status, body) = talk.records_yes(card, yes).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        talk.change(sql, "{}").await;

        // Only the run that works on the task now.
        let other = Uuid::new_v4().to_string();
        let sql = "UPDATE issues SET execution_run_id = ? WHERE id = ?";
        talk.change(sql, &other).await;
        let (status, body) = talk.records_yes(card, yes).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let run = talk.run.to_string();
        talk.change("UPDATE issues SET execution_run_id = ? WHERE id = ?", &run)
            .await;
        let uri = verb_uri(talk.task, card, "resolve-from-comment");
        let request = board_request(
            Method::POST,
            &uri,
            Some(json!({ "commentId": yes, "decision": "accept" })),
        );
        let (status, body) = send(talk.router.clone(), request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body) = talk.records_yes(card, yes).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn an_answer_in_words_names_what_was_chosen() {
        let talk = Talk::begin().await;
        let kind = "request_checkbox_confirmation";
        let card = talk.asks("human_only", kind, checkbox_payload()).await;
        let said = talk.hears("user-1", "just b", 0).await;
        let (status, body) = talk.records_yes(card, said).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let choice = |ids: Value| json!({ "commentId": said, "decision": "accept", "selectedOptionIds": ids });
        let (status, body) = talk.records(card, choice(json!(["c"]))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = talk.records(card, choice(json!(["b"]))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let result = &body["interaction"]["result"];
        assert_eq!(result["selectedOptionIds"], json!(["b"]));

        let card = talk.asks_to_ship("human_only").await;
        let (status, body) = talk.records(card, choice(json!(["b"]))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let no = json!({ "commentId": said, "decision": "reject", "reason": "not today" });
        let (status, body) = talk.records(card, no).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["interaction"]["status"], json!("rejected"));
        assert_eq!(body["interaction"]["result"]["reason"], json!("not today"));
    }

    #[tokio::test]
    async fn an_answer_is_not_saved_once_a_newer_one_is_there() {
        let talk = Talk::begin().await;
        let card = talk.asks_to_ship("human_only").await;
        let yes = talk.hears("user-1", "yes", 0).await;
        let issue = talk.store.get_issue(talk.task).await.expect("task");
        let at = AnswerAt {
            company: issue.company_id,
            task: talk.task,
            agent: issue.assignee_agent_id.expect("agent"),
            run: talk.run,
            comment: yes,
        };
        let facts = talk.store.answer_facts(at).await.expect("facts");
        let facts = facts.expect("a run");
        let question = talk
            .store
            .get_interaction(at.company, at.task, card)
            .await
            .expect("question")
            .expect("question");
        talk.hears("user-1", "no, wait", 1).await;
        let result = json!({ "outcome": "accepted" });
        let is_saved = talk
            .store
            .settle_in_words(
                at,
                &facts,
                &question,
                ("accepted", &result),
                &EventActor::default(),
            )
            .await
            .expect("settle");
        assert_eq!(is_saved, None);
        let after = talk.store.get_interaction(at.company, at.task, card).await;
        assert_eq!(after.expect("question"), Some(question));
    }

    #[test]
    fn resolver_evaluator_matrix() {
        let board = board_actor();
        let run = Uuid::new_v4();

        // User addressee mismatch -> 403 code.
        let mut row = evaluator_row();
        row.addressee_user_id = Some("someone-else".to_owned());
        let err = evaluate_resolver_audience(&board, &row, false, None).expect_err("addressee");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        assert!(
            err.to_string().contains("interaction_addressee_mismatch"),
            "{err}"
        );

        // Creator-excluded board (created the card) -> 403.
        let mut row = evaluator_row();
        row.effective_resolver_policy = "not_creator".to_owned();
        row.created_by_user_id = Some("local-board".to_owned());
        let err = evaluate_resolver_audience(&board, &row, false, None).expect_err("creator");
        assert!(
            err.to_string().contains("interaction_creator_excluded"),
            "{err}"
        );

        // Agent without run attribution -> 422 code.
        let row = evaluator_row();
        let err = evaluate_resolver_audience(&agent_actor(None), &row, false, None)
            .expect_err("missing run");
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            err.to_string()
                .contains("interaction_run_attribution_required"),
            "{err}"
        );

        // Human-only card denies agents even with a run.
        let mut row = evaluator_row();
        row.effective_resolver_policy = "human_only".to_owned();
        let err = evaluate_resolver_audience(&agent_actor(Some(run)), &row, false, None)
            .expect_err("human only");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        assert!(err.to_string().contains("interaction_human_only"), "{err}");

        // Governed action denies agents (pure evaluator pin; the
        // HTTP handlers answer the deferred 422 before this).
        let row = evaluator_row();
        let err = evaluate_resolver_audience(&agent_actor(Some(run)), &row, true, None)
            .expect_err("governed");
        assert!(
            err.to_string()
                .contains("interaction_governed_action_denied"),
            "{err}"
        );

        // Creator excluded via the creating run -> 403.
        let actor_for_run = agent_actor(Some(run));
        let agent_id = match &actor_for_run {
            Actor::Agent { agent_id, .. } => *agent_id,
            _ => unreachable!(),
        };
        let mut row = evaluator_row();
        row.effective_resolver_policy = "not_creator".to_owned();
        row.created_by_agent_id = Some(Uuid::new_v4());
        row.source_run_id = Some(run);
        let err =
            evaluate_resolver_audience(&actor_for_run, &row, false, None).expect_err("source run");
        assert!(
            err.to_string().contains("interaction_creator_excluded"),
            "{err}"
        );
        assert_ne!(row.created_by_agent_id, Some(agent_id));

        // Addressed agent with a run resolves; anyone resolves.
        let mut row = evaluator_row();
        row.addressee_agent_id = Some(agent_id);
        evaluate_resolver_audience(&actor_for_run, &row, false, None).expect("addressee agent");
        let row = evaluator_row();
        evaluate_resolver_audience(&agent_actor(Some(run)), &row, false, None).expect("anyone");
        evaluate_resolver_audience(&board, &row, false, None).expect("board anyone");
    }

    #[test]
    fn resolver_evaluator_relayed_matrix() {
        let run = Uuid::new_v4();
        let actor = relayed_agent_actor(run, "human-1");
        let agent_id = agent_id_of(&actor);

        // Explicit + requested + creator-match allows.
        let mut row = evaluator_row();
        row.effective_resolver_policy = "human_only".to_owned();
        row.created_by_agent_id = Some(agent_id);
        evaluate_resolver_audience(&actor, &row, false, None).expect("relayed allowed");

        // Wrong creator denies.
        let mut row = evaluator_row();
        row.effective_resolver_policy = "human_only".to_owned();
        row.created_by_agent_id = Some(Uuid::new_v4());
        let err = evaluate_resolver_audience(&actor, &row, false, None).expect_err("creator");
        assert!(err.to_string().contains("interaction_human_only"), "{err}");

        // Cap-source (not requested) denies.
        let mut row = evaluator_row();
        row.effective_resolver_policy = "human_only".to_owned();
        row.created_by_agent_id = Some(agent_id);
        row.effective_resolver_policy_source = "company_default".to_owned();
        let err = evaluate_resolver_audience(&actor, &row, false, None).expect_err("cap source");
        assert!(err.to_string().contains("interaction_human_only"), "{err}");

        // Governed denies before the relayed branch.
        let mut row = evaluator_row();
        row.effective_resolver_policy = "human_only".to_owned();
        row.created_by_agent_id = Some(agent_id);
        let err = evaluate_resolver_audience(&actor, &row, true, None).expect_err("governed");
        assert!(
            err.to_string()
                .contains("interaction_governed_action_denied"),
            "{err}"
        );

        // Any restriction (even non-excluding) denies the relay.
        let mut row = evaluator_row();
        row.effective_resolver_policy = "human_only".to_owned();
        row.created_by_agent_id = Some(agent_id);
        let restriction = ResolverRestriction {
            policy: "not_creator".to_owned(),
            excluded_actor: Some(ExcludedActor {
                is_agent: true,
                id: Uuid::new_v4().to_string(),
            }),
            unresolvable: false,
        };
        let err = evaluate_resolver_audience(&actor, &row, false, Some(&restriction))
            .expect_err("restriction blocks relay");
        assert!(err.to_string().contains("interaction_human_only"), "{err}");

        // Addressee mismatch denies with the detail suffix.
        let mut row = evaluator_row();
        row.effective_resolver_policy = "human_only".to_owned();
        row.created_by_agent_id = Some(agent_id);
        row.addressee_user_id = Some("someone-else".to_owned());
        let err = evaluate_resolver_audience(&actor, &row, false, None).expect_err("addressee");
        let message = err.to_string();
        assert!(message.contains("interaction_human_only"), "{message}");
        assert!(
            message.contains("addresseeUserId: someone-else"),
            "{message}"
        );
        assert!(message.contains("askerIsNotAddressee: true"), "{message}");
    }

    #[test]
    fn resolver_evaluator_review_matrix() {
        let board = board_actor();
        let run = Uuid::new_v4();
        let agent = agent_actor(Some(run));
        let agent_id = agent_id_of(&agent);

        // Unresolvable denies board and agent alike.
        let restriction = ResolverRestriction {
            policy: "not_creator".to_owned(),
            excluded_actor: None,
            unresolvable: true,
        };
        let row = evaluator_row();
        let err = evaluate_resolver_audience(&board, &row, false, Some(&restriction))
            .expect_err("unresolvable board");
        assert!(err.to_string().contains("review_policy_denied"), "{err}");
        let err = evaluate_resolver_audience(&agent, &row, false, Some(&restriction))
            .expect_err("unresolvable agent");
        assert!(err.to_string().contains("review_policy_denied"), "{err}");

        // Excluded agent denies; non-match allows.
        let restriction = ResolverRestriction {
            policy: "not_creator".to_owned(),
            excluded_actor: Some(ExcludedActor {
                is_agent: true,
                id: agent_id.to_string(),
            }),
            unresolvable: false,
        };
        let err = evaluate_resolver_audience(&agent, &row, false, Some(&restriction))
            .expect_err("excluded agent");
        assert!(err.to_string().contains("review_policy_denied"), "{err}");
        evaluate_resolver_audience(&board, &row, false, Some(&restriction))
            .expect("board not excluded by agent entry");

        // Excluded board user denies; agent entry does not match.
        let restriction = ResolverRestriction {
            policy: "not_creator".to_owned(),
            excluded_actor: Some(ExcludedActor {
                is_agent: false,
                id: "local-board".to_owned(),
            }),
            unresolvable: false,
        };
        let err = evaluate_resolver_audience(&board, &row, false, Some(&restriction))
            .expect_err("excluded board");
        assert!(err.to_string().contains("review_policy_denied"), "{err}");
        evaluate_resolver_audience(&agent, &row, false, Some(&restriction))
            .expect("agent not excluded by user entry");
    }

    #[tokio::test]
    async fn resolve_accept_reject_claim_once_and_wake() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;

        // Default continuation (none for confirmations): board
        // accept resolves, no wake queued.
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({"kind": "request_confirmation", "payload": confirmation_payload()}),
        )
        .await;
        let interaction_id: Uuid =
            Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, interaction_id, "accept"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("accepted"));
        assert_eq!(body["result"]["outcome"], json!("accepted"));
        assert_eq!(body["resolvedByUserId"], json!("local-board"));
        assert_eq!(queued_run_count(&store, seed.agent_a).await, 0);

        // Claim-once: second accept -> 409.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, interaction_id, "accept"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("already_resolved"),
            "{body}"
        );

        // wake_assignee: run-token agent accept stamps the run and
        // queues exactly one wakeup with the pinned payload/key.
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({
                "kind": "request_confirmation",
                "continuationPolicy": "wake_assignee",
                "payload": confirmation_payload(),
            }),
        )
        .await;
        let wake_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &verb_uri(seed.issue_a, wake_id, "accept"),
                &token,
                run_id,
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["resolvedByRunId"], json!(run_id.to_string()));
        assert_eq!(body["resolvedByAgentId"], json!(seed.agent_a.to_string()));
        assert_eq!(queued_run_count(&store, seed.agent_a).await, 1);
        let payload = wakeup_payload(&store, &format!("interaction:{wake_id}:accepted"))
            .await
            .expect("wakeup payload");
        assert_eq!(payload["mutation"], json!("interaction"));
        assert_eq!(payload["interactionId"], json!(wake_id.to_string()));
        assert_eq!(payload["interactionKind"], json!("request_confirmation"));
        assert_eq!(payload["interactionStatus"], json!("accepted"));

        // Replay accept -> 409, still exactly one queued run.
        let (status, _) = send(
            router.clone(),
            run_request(
                Method::POST,
                &verb_uri(seed.issue_a, wake_id, "accept"),
                &token,
                run_id,
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(queued_run_count(&store, seed.agent_a).await, 1);

        // API-key-only agent resolve -> 422 attribution.
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({"kind": "request_confirmation", "payload": confirmation_payload()}),
        )
        .await;
        let api_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &verb_uri(seed.issue_a, api_id, "accept"),
                "key-a",
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("interaction_run_attribution_required"),
            "{body}"
        );

        // suggest_tasks accept -> deferred 422.
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({"kind": "suggest_tasks", "payload": suggest_payload()}),
        )
        .await;
        let suggest_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, suggest_id, "accept"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Nobody but the server says that a card is about a tool.
        for governed in ["toolAction", "secretProposal"] {
            let mut payload = checkbox_payload();
            payload[governed] = json!({ "actionRequestId": Uuid::new_v4() });
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::POST,
                    &format!("/api/issues/{}/interactions", seed.issue_a),
                    Some(json!({ "kind": "request_checkbox_confirmation", "payload": payload })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // Phase 13 T3: verdicts route exists; an empty body is a
        // loud 422 (store shape validation), never a stubbed 200.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, governed_id, "verdicts"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Cross-company agent resolve -> 404 at the issue load.
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &verb_uri(seed.issue_a, api_id, "accept"),
                "key-b",
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Reject: reason required when the payload pins it.
        let mut reject_payload = confirmation_payload();
        reject_payload["rejectRequiresReason"] = json!(true);
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({"kind": "request_confirmation", "payload": reject_payload}),
        )
        .await;
        let reject_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, reject_id, "reject"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, reject_id, "reject"),
                Some(json!({"reason": " not now "})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("rejected"));
        assert_eq!(body["result"]["reason"], json!("not now"));
    }

    #[tokio::test]
    async fn resolve_respond_delivery_row_and_wake() {
        let (router, store, seed) = setup_with_secret().await;

        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({"kind": "ask_user_questions", "payload": ask_payload()}),
        )
        .await;
        let ask_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");

        // Malformed respond body -> 422, still pending afterwards.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, ask_id, "respond"),
                Some(json!({"summaryMarkdown": "x"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, ask_id, "respond"),
                Some(json!({
                    "answers": [{"questionId": "q1", "optionIds": ["red"]}],
                    "summaryMarkdown": "picked red",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("answered"));
        assert_eq!(body["result"]["answers"][0]["questionId"], json!("q1"));
        assert_eq!(body["result"]["summaryMarkdown"], json!("picked red"));
        // Exactly one delivery row, and the assignee is woken once
        // (default continuation is wake_assignee).
        assert_eq!(delivery_count(&store, ask_id).await, 1);
        assert_eq!(queued_run_count(&store, seed.agent_a).await, 1);

        // Second respond -> 409, delivery count unchanged.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, ask_id, "respond"),
                Some(json!({"answers": []})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(delivery_count(&store, ask_id).await, 1);
        assert_eq!(queued_run_count(&store, seed.agent_a).await, 1);

        // Checkbox accept resolves defaults; unknown option -> 422.
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({
                "kind": "request_checkbox_confirmation",
                "payload": {
                    "version": 1,
                    "prompt": "Pick",
                    "options": [{"id": "a", "label": "A"}, {"id": "b", "label": "B"}],
                    "defaultSelectedOptionIds": ["a"],
                    "minSelected": 1,
                },
            }),
        )
        .await;
        let checkbox_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, checkbox_id, "accept"),
                Some(json!({"selectedOptionIds": ["nope"]})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, checkbox_id, "accept"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["selectedOptionIds"], json!(["a"]));
    }

    #[tokio::test]
    async fn resolve_withdraw_dismiss_skip_cancel() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        let (token_a, run_a) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;
        let (token_a2, run_a2) = run_actor(&store, company_a, seed.agent_a2, seed.issue_a).await;

        // Creator (run-token agent) withdraws its own card.
        let (status, created) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &interactions_uri(seed.issue_a),
                "key-a",
                Some(json!({"kind": "ask_user_questions", "payload": ask_payload()})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let withdraw_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        // API-key withdraw by the creator -> 422 attribution.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &verb_uri(seed.issue_a, withdraw_id, "withdraw"),
                "key-a",
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        // Non-creator non-assignee run-token agent -> 403.
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &verb_uri(seed.issue_a, withdraw_id, "withdraw"),
                &token_a2,
                run_a2,
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        // Creator run-token withdraw -> 200 cancelled.
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &verb_uri(seed.issue_a, withdraw_id, "withdraw"),
                &token_a,
                run_a,
                Some(json!({"reason": "changed my mind"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("cancelled"));
        assert_eq!(body["result"]["outcome"], json!("withdrawn"));

        // Dismiss: agent 403 (board-only), board stamps only, the
        // status stays pending, and a second dismiss -> 409.
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({"kind": "ask_user_questions", "payload": ask_payload()}),
        )
        .await;
        let dismiss_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &verb_uri(seed.issue_a, dismiss_id, "dismiss"),
                "key-a",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, dismiss_id, "dismiss"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("pending"));
        assert!(body["dismissedAt"].is_string(), "{body}");
        assert_eq!(body["dismissedByUserId"], json!("local-board"));
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, dismiss_id, "dismiss"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Skip (board): plain card wakes nobody; an app-question
        // card (mcp-elicit: key) wakes the assignee.
        let queued_before = queued_run_count(&store, seed.agent_a).await;
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({
                "kind": "ask_user_questions",
                "idempotencyKey": "plain-skip",
                "payload": ask_payload(),
            }),
        )
        .await;
        let skip_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &verb_uri(seed.issue_a, skip_id, "skip"),
                "key-a",
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, skip_id, "skip"),
                Some(json!({"reason": "later"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("cancelled"));
        assert_eq!(body["result"]["outcome"], json!("skipped"));
        assert_eq!(queued_run_count(&store, seed.agent_a).await, queued_before);

        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({
                "kind": "ask_user_questions",
                "idempotencyKey": "mcp-elicit:abc",
                "payload": ask_payload(),
            }),
        )
        .await;
        let app_skip_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, app_skip_id, "skip"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            queued_run_count(&store, seed.agent_a).await,
            queued_before + 1
        );

        // Cancel (board, ask only) -> cancelled with reason.
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({"kind": "ask_user_questions", "payload": ask_payload()}),
        )
        .await;
        let cancel_id: Uuid = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &verb_uri(seed.issue_a, cancel_id, "cancel"),
                Some(json!({"reason": "no longer needed"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("cancelled"));
        assert_eq!(body["result"]["cancelled"], Value::Bool(true));
        assert_eq!(
            body["result"]["cancellationReason"],
            json!("no longer needed")
        );
    }

    /// A question that an agent's own change makes void tells which run.
    #[tokio::test]
    async fn a_question_voided_in_a_run_names_the_run() {
        let (router, store, seed) = setup_with_secret().await;
        let company = store.get_issue(seed.issue_a).await.unwrap().company_id;
        let (token, run_id) = run_actor(&store, company, seed.agent_a, seed.issue_a).await;
        let doc = doc_uri(seed.issue_a, "plan");
        let put = |body: Value| run_request(Method::PUT, &doc, &token, run_id, Some(body));
        let first = put(json!({ "format": "markdown", "body": "v1" }));
        let (status, body) = send(router.clone(), first).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let revision = body["latestRevisionId"].clone();
        let target = json!({ "type": "issue_document", "key": "plan", "revisionId": revision });
        let question = json!({
            "kind": "request_confirmation",
            "payload": { "version": 1, "prompt": "Ship?", "target": target },
        });
        create_board_interaction(&router, seed.issue_a, question).await;
        let next = json!({ "format": "markdown", "body": "v2", "baseRevisionId": revision });
        let (status, body) = send(router.clone(), put(next)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = board_request(Method::GET, &interactions_uri(seed.issue_a), None);
        let (_, body) = send(router, list).await;
        assert_eq!(body[0]["status"], "expired", "{body}");
        assert_eq!(body[0]["resolvedByRunId"], json!(run_id));
        assert_eq!(body[0]["resolvedByAgentId"], json!(seed.agent_a));
    }

    #[tokio::test]
    async fn document_delete_and_locked_redirect() {
        let (router, _store, seed) = setup_with_secret().await;
        let uri = doc_uri(seed.issue_a, "plan");

        // Create, then DELETE (board) -> {ok:true}; GET -> 404;
        // DELETE again -> 404.
        let (status, created_doc) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({"format": "markdown", "body": "v1", "title": "Plan"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created_doc}");
        let rev1 = created_doc["latestRevisionId"]
            .as_str()
            .expect("rev1")
            .to_owned();

        // A confirmation targeting rev1 expires on DELETE (null
        // current revision in the stale flip).
        let created = create_board_interaction(
            &router,
            seed.issue_a,
            json!({
                "kind": "request_confirmation",
                "payload": {
                    "version": 1,
                    "prompt": "Ship?",
                    "target": {"type": "issue_document", "key": "plan", "revisionId": rev1},
                },
            }),
        )
        .await;
        assert_eq!(created["status"], json!("pending"));

        // Agent DELETE -> 403 before load; anonymous -> 401.
        let (status, _) = send(
            router.clone(),
            agent_request(Method::DELETE, &uri, "key-a", None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(router.clone(), anon_request(Method::DELETE, &uri, None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = send(router.clone(), board_request(Method::DELETE, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"ok": true}));
        let (status, _) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(router.clone(), board_request(Method::DELETE, &uri, None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &interactions_uri(seed.issue_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body.as_array().expect("array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["status"], json!("expired"));
        assert_eq!(items[0]["result"]["outcome"], json!("stale_target"));

        // Locked document: board DELETE -> 409.
        let lock_uri = doc_uri(seed.issue_a, "lockme");
        let (status, locked_doc) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &lock_uri,
                Some(json!({"format": "markdown", "body": "locked v1"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{locked_doc}");
        let locked_rev = locked_doc["latestRevisionId"]
            .as_str()
            .expect("locked rev")
            .to_owned();
        let (status, _) = send(
            router.clone(),
            board_request(Method::POST, &format!("{lock_uri}/lock"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = send(
            router.clone(),
            board_request(Method::DELETE, &lock_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Agent PUT on the locked doc WITH baseRevisionId -> 409.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &lock_uri,
                "key-a",
                Some(json!({
                    "format": "markdown",
                    "body": "agent v2",
                    "baseRevisionId": locked_rev,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Board PUT on the locked doc (no base) -> 409 unchanged.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &lock_uri,
                Some(json!({"format": "markdown", "body": "board v2"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // Agent PUT on the locked doc WITHOUT baseRevisionId ->
        // 201 redirect to the next free key (guide-2 shape here:
        // lockme-2), rev 1, original untouched.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PUT,
                &lock_uri,
                "key-a",
                Some(json!({"format": "markdown", "body": "agent redirect"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["key"], json!("lockme-2"));
        assert_eq!(body["redirectedFromLockedDocument"], json!("lockme"));
        assert_eq!(body["latestRevisionNumber"], json!(1));
        assert_eq!(body["body"], json!("agent redirect"));

        let (status, original) =
            send(router.clone(), board_request(Method::GET, &lock_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{original}");
        assert_eq!(original["body"], json!("locked v1"));
        assert!(original["lockedAt"].is_string(), "{original}");
    }

    fn gamma_selector() -> Value {
        json!({
            "quote": {"exact": "gamma", "prefix": "alpha beta ", "suffix": " delta"},
            "position": {
                "normalizedStart": 11,
                "normalizedEnd": 16,
                "markdownStart": 11,
                "markdownEnd": 16,
            },
        })
    }

    async fn issue_identifier(store: &paperclip_db::Store, issue_id: Uuid) -> String {
        let row = sqlx::query("SELECT identifier AS identifier FROM issues WHERE id = ?")
            .bind(issue_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("issue row");
        row_text(&row, "identifier").expect("identifier text")
    }

    #[tokio::test]
    async fn annotation_vertical_and_reference_sync() {
        let (router, store, seed) = setup().await;
        let doc_uri = format!("/api/issues/{}/documents/plan", seed.issue_a);
        let annotations_uri = format!("{doc_uri}/annotations");

        // Create the document at revision 1.
        let (status, doc) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &doc_uri,
                Some(json!({"format": "markdown", "body": "alpha beta gamma delta"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        let revision_id = doc["latestRevisionId"]
            .as_str()
            .expect("revision id")
            .to_owned();

        // Create thread + first comment (201, sourceTrust null).
        let (status, thread) = send(
            router.clone(),
            board_request(
                Method::POST,
                &annotations_uri,
                Some(json!({
                    "baseRevisionId": revision_id,
                    "baseRevisionNumber": 1,
                    "selector": gamma_selector(),
                    "body": "please check this",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        let thread_id = thread["id"].as_str().expect("thread id").to_owned();
        let first_comment = thread["comments"][0].clone();
        assert_eq!(first_comment["body"], json!("please check this"));
        assert_eq!(first_comment["sourceTrust"], Value::Null);
        assert_eq!(thread["quote"], json!("gamma"));

        // List with comments; status filter defaults to open.
        let (status, listed) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{annotations_uri}?includeComments=true"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed.as_array().expect("array").len(), 1);
        assert_eq!(listed[0]["comments"].as_array().expect("comments").len(), 1);

        // Add a comment (201).
        let thread_uri = format!("{annotations_uri}/{thread_id}");
        let (status, comment) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{thread_uri}/comments"),
                Some(json!({"body": "second note"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{comment}");
        let comment_id = comment["id"].as_str().expect("comment id").to_owned();

        // Reaction PUT records summary; DELETE soft-removes it.
        let reaction_uri = format!("{thread_uri}/comments/{comment_id}/reactions/done");
        let (status, reacted) = send(
            router.clone(),
            board_request(Method::PUT, &reaction_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reacted}");
        assert_eq!(reacted["reactions"][0]["reaction"], json!("done"));
        assert_eq!(reacted["reactions"][0]["count"], json!(1));
        assert_eq!(reacted["reactions"][0]["reactedByMe"], json!(true));
        let (status, cleared) = send(
            router.clone(),
            board_request(Method::DELETE, &reaction_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cleared}");
        assert_eq!(cleared["reactions"], json!([]));

        // Unknown reaction is 422.
        let bad_reaction_uri = format!("{thread_uri}/comments/{comment_id}/reactions/bogus");
        let (status, _) = send(
            router.clone(),
            board_request(Method::PUT, &bad_reaction_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // PATCH status only; extra keys 422.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &thread_uri,
                Some(json!({"status": "resolved", "extra": 1})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, patched) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &thread_uri,
                Some(json!({"status": "resolved"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["status"], json!("resolved"));

        // Stale base revision is 409; bad quote is 422; a
        // body-supplied sourceTrust key is rejected 422 (strict).
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &annotations_uri,
                Some(json!({
                    "baseRevisionId": Uuid::new_v4(),
                    "baseRevisionNumber": 9,
                    "selector": gamma_selector(),
                    "body": "stale",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let mut bad_quote = gamma_selector();
        bad_quote["quote"]["exact"] = json!("omega");
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &annotations_uri,
                Some(json!({
                    "baseRevisionId": revision_id,
                    "baseRevisionNumber": 1,
                    "selector": bad_quote,
                    "body": "bad quote",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &annotations_uri,
                Some(json!({
                    "baseRevisionId": revision_id,
                    "baseRevisionNumber": 1,
                    "selector": gamma_selector(),
                    "body": "trust me",
                    "sourceTrust": {"level": "trusted"},
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Linked issue comment must belong to this issue.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &annotations_uri,
                Some(json!({
                    "baseRevisionId": revision_id,
                    "baseRevisionNumber": 1,
                    "selector": gamma_selector(),
                    "body": "linked elsewhere",
                    "issueCommentId": Uuid::new_v4(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Document update remaps the (reopened below) open thread
        // and syncs references to the other issue.
        let reopen_uri = thread_uri.clone();
        let (status, _) = send(
            router.clone(),
            board_request(Method::PATCH, &reopen_uri, Some(json!({"status": "open"}))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let other_identifier = issue_identifier(&store, seed.issue_unassigned).await;
        let (status, updated) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &doc_uri,
                Some(json!({
                    "format": "markdown",
                    "body": format!("alpha beta gamma delta see {other_identifier}"),
                    "baseRevisionId": revision_id,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(updated["latestRevisionNumber"], json!(2));

        let (status, after) = send(
            router.clone(),
            board_request(Method::GET, &thread_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{after}");
        assert_eq!(after["quote"], json!("gamma"));
        assert_eq!(after["anchorState"], json!("active"));

        let (status, related) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/issues/{}/related-work", seed.issue_a),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{related}");
        let outbound = related["outbound"].as_array().expect("outbound");
        assert_eq!(outbound.len(), 1, "{related}");
        assert_eq!(
            outbound[0]["issueId"],
            json!(seed.issue_unassigned.to_string())
        );

        // Document DELETE clears the reference source rows (and
        // cascades the threads).
        let (status, _) = send(
            router.clone(),
            board_request(Method::DELETE, &doc_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, related) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/issues/{}/related-work", seed.issue_a),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{related}");
        assert_eq!(related["outbound"], json!([]));
    }

    // -- Phase 11 S1: document stamping + reader-relative redaction --

    fn low_issue_policy(company_a: Uuid, issue_a: Uuid) -> Value {
        json!({
            "authorizationPolicy": {
                "trustPreset": "low_trust_review",
                "trustBoundary": {
                    "mode": "low_trust_review",
                    "companyId": company_a.to_string(),
                    "rootIssueId": issue_a.to_string(),
                }
            }
        })
    }

    #[tokio::test]
    async fn s1_low_run_put_stamps_and_reads_follow_reader_trust() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        store
            .set_issue_execution_policy(
                company_a,
                seed.issue_a,
                &low_issue_policy(company_a, seed.issue_a),
            )
            .await
            .expect("low policy");
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;
        let uri = doc_uri(seed.issue_a, "plan");

        let (status, created) = send(
            router.clone(),
            run_request(
                Method::PUT,
                &uri,
                &token,
                run_id,
                Some(json!({
                    "title": "Plan",
                    "format": "markdown",
                    "body": "low secret body",
                    "sourceTrust": {"preset": "standard"},
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["sourceTrust"]["preset"], json!("low_trust_review"));
        assert_eq!(created["sourceTrust"]["disposition"], json!("quarantined"));
        assert_eq!(
            created["sourceTrust"]["sourceRunId"],
            json!(run_id.to_string())
        );
        assert_eq!(
            created["sourceTrust"]["sourceAgentId"],
            json!(seed.agent_a.to_string())
        );

        // Board reads raw.
        let (status, board_doc) =
            send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{board_doc}");
        assert_eq!(board_doc["body"], json!("low secret body"));
        assert_eq!(board_doc["title"], json!("Plan"));

        // Positively low-trust run-token reader reads raw.
        let (status, low_doc) = send(
            router.clone(),
            run_request(Method::GET, &uri, &token, run_id, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{low_doc}");
        assert_eq!(low_doc["body"], json!("low secret body"));

        // Exposure resolves from the issue context: while the
        // policy is low every agent reader is positively low.
        // After the board clears the policy, a standard API-key
        // reader redacts (placeholder + null title) while the
        // retained stamp persists.
        store
            .set_issue_execution_policy(company_a, seed.issue_a, &Value::Null)
            .await
            .expect("clear policy");
        let (status, std_doc) = send(
            router.clone(),
            agent_request(Method::GET, &uri, "key-a2", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{std_doc}");
        assert_eq!(std_doc["body"], json!(LOW_TRUST_QUARANTINED_BODY));
        assert_eq!(std_doc["title"], Value::Null);
    }

    #[tokio::test]
    async fn s1_forged_body_trust_ignored_for_standard_run() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;
        let uri = doc_uri(seed.issue_a, "notes");
        let (status, created) = send(
            router.clone(),
            run_request(
                Method::PUT,
                &uri,
                &token,
                run_id,
                Some(json!({
                    "format": "markdown",
                    "body": "plain body",
                    "sourceTrust": {
                        "preset": "low_trust_review",
                        "disposition": "quarantined",
                        "sourceIssueId": seed.issue_a.to_string(),
                    },
                    "createdByRunId": Uuid::new_v4().to_string(),
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["sourceTrust"], Value::Null);
        // Revision authorship is the validated actor run, not the body.
        let revision_id = created["latestRevisionId"].as_str().expect("revision id");
        let (status, revision) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/revisions/{revision_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{revision}");
        assert_eq!(revision["createdByRunId"], json!(run_id.to_string()));
    }

    #[tokio::test]
    async fn s1_board_restore_preserves_quarantine_and_authorship() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        store
            .set_issue_execution_policy(
                company_a,
                seed.issue_a,
                &low_issue_policy(company_a, seed.issue_a),
            )
            .await
            .expect("low policy");
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;
        let uri = doc_uri(seed.issue_a, "plan");
        let (status, v1) = send(
            router.clone(),
            run_request(
                Method::PUT,
                &uri,
                &token,
                run_id,
                Some(json!({"format": "markdown", "body": "v1 quarantined"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{v1}");
        let v1_id = v1["latestRevisionId"].as_str().expect("v1 id").to_owned();
        // Board overwrite (v2) clears the stamp.
        let (status, v2) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({
                    "format": "markdown",
                    "body": "v2 board body",
                    "baseRevisionId": v1_id,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v2}");
        assert_eq!(v2["sourceTrust"], Value::Null);
        // Board restore of v1 re-quarantines with original authorship.
        let (status, restored) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{uri}/revisions/{v1_id}/restore"),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{restored}");
        assert_eq!(restored["body"], json!("v1 quarantined"));
        assert_eq!(restored["sourceTrust"]["preset"], json!("low_trust_review"));
        assert_eq!(
            restored["sourceTrust"]["sourceRunId"],
            json!(run_id.to_string())
        );
        assert_eq!(
            restored["sourceTrust"]["sourceAgentId"],
            json!(seed.agent_a.to_string())
        );
        let restored_rev = restored["latestRevisionId"].as_str().expect("restored rev");
        let (status, revision) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{uri}/revisions/{restored_rev}"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{revision}");
        assert_eq!(
            revision["createdByAgentId"],
            json!(seed.agent_a.to_string())
        );
        assert_eq!(revision["createdByRunId"], json!(run_id.to_string()));
        assert_eq!(revision["createdByUserId"], Value::Null);

        // Non-latest derive withholds fail-closed: with the issue
        // policy cleared (standard reader) and the writer run
        // deleted, the v1 revision cannot prove standard trust.
        store
            .set_issue_execution_policy(company_a, seed.issue_a, &Value::Null)
            .await
            .expect("clear policy");
        // The feed names the run, too.
        for sql in [
            "UPDATE activity_log SET run_id = NULL WHERE run_id = ?",
            "DELETE FROM heartbeat_runs WHERE id = ?",
        ] {
            sqlx::query(sql)
                .bind(run_id.to_string())
                .execute(store.pool())
                .await
                .expect("delete writer run");
        }
        let (status, withheld) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("{uri}/revisions/{v1_id}"),
                "key-a2",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{withheld}");
        assert_eq!(withheld["body"], json!(LOW_TRUST_QUARANTINED_BODY));
        assert_eq!(withheld["title"], Value::Null);
    }

    #[tokio::test]
    async fn s1_low_annotation_comment_stamps_and_redacts() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        store
            .set_issue_execution_policy(
                company_a,
                seed.issue_a,
                &low_issue_policy(company_a, seed.issue_a),
            )
            .await
            .expect("low policy");
        let uri = doc_uri(seed.issue_a, "plan");
        let annotations_uri = format!("{uri}/annotations");
        let (status, doc) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({"format": "markdown", "body": "alpha beta gamma delta"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        let revision_id = doc["latestRevisionId"]
            .as_str()
            .expect("revision id")
            .to_owned();
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;

        let (status, thread) = send(
            router.clone(),
            run_request(
                Method::POST,
                &annotations_uri,
                &token,
                run_id,
                Some(json!({
                    "baseRevisionId": revision_id,
                    "baseRevisionNumber": 1,
                    "selector": gamma_selector(),
                    "body": "low annotation",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
        let comment = &thread["comments"][0];
        assert_eq!(comment["sourceTrust"]["preset"], json!("low_trust_review"));
        assert_eq!(
            comment["sourceTrust"]["sourceRunId"],
            json!(run_id.to_string())
        );

        // Board reads raw; after policy clear a standard reader
        // sees the placeholder body.
        let (status, listed) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{annotations_uri}?includeComments=true"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed[0]["comments"][0]["body"], json!("low annotation"));

        store
            .set_issue_execution_policy(company_a, seed.issue_a, &Value::Null)
            .await
            .expect("clear policy");
        let (status, listed) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("{annotations_uri}?includeComments=true"),
                "key-a2",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(
            listed[0]["comments"][0]["body"],
            json!(LOW_TRUST_QUARANTINED_BODY)
        );
    }

    #[tokio::test]
    async fn s1_denied_reader_revisions_403_never_raw() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        store
            .set_issue_execution_policy(
                company_a,
                seed.issue_a,
                &low_issue_policy(company_a, seed.issue_a),
            )
            .await
            .expect("low policy");
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;
        let uri = doc_uri(seed.issue_a, "plan");
        let (status, v1) = send(
            router.clone(),
            run_request(
                Method::PUT,
                &uri,
                &token,
                run_id,
                Some(json!({"format": "markdown", "body": "low secret body"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{v1}");
        let v1_id = v1["latestRevisionId"].as_str().expect("v1 id").to_owned();
        let (status, v2) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({
                    "format": "markdown",
                    "body": "v2 board body",
                    "baseRevisionId": v1_id,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v2}");
        let v2_id = v2["latestRevisionId"].as_str().expect("v2 id").to_owned();

        // Denied resolution (low preset, no boundary): revision
        // list and both revision reads answer 403, never raw —
        // latest (document-stamp leg) and user-authored alike.
        store
            .set_issue_execution_policy(
                company_a,
                seed.issue_a,
                &json!({"trustPreset": "low_trust_review"}),
            )
            .await
            .expect("denied policy");
        for uri in [
            format!("{uri}/revisions"),
            format!("{uri}/revisions/{v2_id}"),
            format!("{uri}/revisions/{v1_id}"),
        ] {
            let (status, body) = send(
                router.clone(),
                agent_request(Method::GET, &uri, "key-a2", None),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri} {body}");
            let rendered = body.to_string();
            assert!(!rendered.contains("low secret body"), "{rendered}");
            assert!(!rendered.contains("v2 board body"), "{rendered}");
        }

        // Board still reads the raw revision list.
        let (status, revisions) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/revisions"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{revisions}");
        assert_eq!(revisions.as_array().expect("array").len(), 2);
    }

    #[tokio::test]
    async fn s1_standard_restore_response_redacted() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        store
            .set_issue_execution_policy(
                company_a,
                seed.issue_a,
                &low_issue_policy(company_a, seed.issue_a),
            )
            .await
            .expect("low policy");
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;
        let uri = doc_uri(seed.issue_a, "plan");
        let (status, v1) = send(
            router.clone(),
            run_request(
                Method::PUT,
                &uri,
                &token,
                run_id,
                Some(json!({"format": "markdown", "body": "v1 quarantined"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{v1}");
        let v1_id = v1["latestRevisionId"].as_str().expect("v1 id").to_owned();
        let (status, v2) = send(
            router.clone(),
            board_request(
                Method::PUT,
                &uri,
                Some(json!({
                    "format": "markdown",
                    "body": "v2 board body",
                    "baseRevisionId": v1_id,
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v2}");
        // Real low-trust runs retain their resolved policy into
        // the run snapshot before executing (S1.2); mirror that
        // retained snapshot the test's direct run-row mint skips.
        // Original-author re-resolution at restore reads it, so
        // the restored stamp re-quarantines after the issue
        // policy clears (the reviewer's scenario).
        sqlx::query("UPDATE heartbeat_runs SET context_snapshot = ? WHERE id = ?")
            .bind(json!({"executionPolicy": low_issue_policy(company_a, seed.issue_a)}).to_string())
            .bind(run_id.to_string())
            .execute(store.pool())
            .await
            .expect("retain snapshot fixture");
        store
            .set_issue_execution_policy(company_a, seed.issue_a, &Value::Null)
            .await
            .expect("clear policy");

        // Pre-restore: a standard reader cannot read the
        // quarantined revision body either (derived from the
        // writer's retained snapshot).
        let (status, withheld) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("{uri}/revisions/{v1_id}"),
                "key-a2",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{withheld}");
        assert_eq!(withheld["body"], json!(LOW_TRUST_QUARANTINED_BODY));

        // Standard assignee restores: the restore succeeds, but
        // the response echo is redacted (placeholder + null title).
        let (status, restored) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &format!("{uri}/revisions/{v1_id}/restore"),
                "key-a",
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{restored}");
        assert_eq!(restored["body"], json!(LOW_TRUST_QUARANTINED_BODY));
        assert_eq!(restored["title"], Value::Null);

        // The stored document really was restored (board raw).
        let (status, doc) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{doc}");
        assert_eq!(doc["body"], json!("v1 quarantined"));
    }

    #[tokio::test]
    async fn s1_annotation_excerpts_redacted_for_standard_reader() {
        let (router, store, seed) = setup_with_secret().await;
        let company_a = store
            .get_issue(seed.issue_a)
            .await
            .expect("issue a")
            .company_id;
        store
            .set_issue_execution_policy(
                company_a,
                seed.issue_a,
                &low_issue_policy(company_a, seed.issue_a),
            )
            .await
            .expect("low policy");
        let (token, run_id) = run_actor(&store, company_a, seed.agent_a, seed.issue_a).await;
        let uri = doc_uri(seed.issue_a, "plan");
        let annotations_uri = format!("{uri}/annotations");
        let (status, doc) = send(
            router.clone(),
            run_request(
                Method::PUT,
                &uri,
                &token,
                run_id,
                Some(json!({"format": "markdown", "body": "alpha beta gamma delta"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        let revision_id = doc["latestRevisionId"]
            .as_str()
            .expect("revision id")
            .to_owned();
        let (status, thread) = send(
            router.clone(),
            run_request(
                Method::POST,
                &annotations_uri,
                &token,
                run_id,
                Some(json!({
                    "baseRevisionId": revision_id,
                    "baseRevisionNumber": 1,
                    "selector": gamma_selector(),
                    "body": "low annotation",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");

        // Board reads the verbatim excerpts raw.
        let (status, listed) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{annotations_uri}?includeComments=true"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed[0]["quote"], json!("gamma"));
        assert_eq!(listed[0]["prefix"], json!("alpha beta "));
        assert_eq!(listed[0]["suffix"], json!(" delta"));
        assert!(!listed[0]["anchorSelector"].is_null(), "{listed}");

        // Policy cleared: standard reader gets placeholder comment
        // body AND nulled excerpts (no quarantined text recovery).
        store
            .set_issue_execution_policy(company_a, seed.issue_a, &Value::Null)
            .await
            .expect("clear policy");
        let (status, listed) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("{annotations_uri}?includeComments=true"),
                "key-a2",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed[0]["quote"], Value::Null, "{listed}");
        assert_eq!(listed[0]["prefix"], Value::Null, "{listed}");
        assert_eq!(listed[0]["suffix"], Value::Null, "{listed}");
        assert_eq!(listed[0]["anchorSelector"], Value::Null, "{listed}");
        assert_eq!(
            listed[0]["comments"][0]["body"],
            json!(LOW_TRUST_QUARANTINED_BODY)
        );
        let rendered = listed.to_string();
        assert!(!rendered.contains("gamma"), "{rendered}");
        assert!(!rendered.contains("alpha beta"), "{rendered}");
    }
}
