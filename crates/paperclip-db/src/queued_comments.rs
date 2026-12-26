//! Queued comments (W2-12): messages waiting on a verified board
//! comment wake, indexed by (company, wake, comment) with an authored
//! position. Reads project the oldest human-containing pending queue;
//! writes serialize on the company tree lock with the dispatch claim.

use std::collections::BTreeMap;

use paperclip_domain::redaction::redact_value;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::Duration;
use uuid::Uuid;

use super::tree_control::{self, TaskStop};
use super::{
    Store, StoreError, StoreResult, fmt_time, kept_with_comment, opt_int, opt_json_or_null,
    opt_text, parse_time, parse_uuid, text,
};

pub enum QueuedCommentChange {
    Edit { comment_id: Uuid, body: String },
    Reorder { ordered_comment_ids: Vec<String> },
    Discard { comment_id: Uuid },
}

pub enum QueuedCommentResult {
    Updated(Value),
    IssueNotFound,
    NotPending,
    AlreadyDispatching,
    StaleQueue,
    StaleRevision,
    OrderMismatch,
    EditForbidden,
    DiscardForbidden,
    DeliveryTooLarge,
}

pub struct ClaimedQueuedComment {
    pub id: Uuid,
    pub body: String,
    pub source_trust: Option<Value>,
}

const MAX_QUEUE_ENTRIES: usize = 500;
const MAX_QUEUE_BYTES: usize = 1024 * 1024;
const DISCARD_ERROR: &str = "Queued message discarded before dispatch";

#[derive(Serialize)]
struct RevisionInput<'a> {
    #[serde(rename = "queueId")]
    queue_id: Option<&'a str>,
    comments: Vec<(String, String)>,
}

/// First 32 lowercase hex chars of SHA-256 over the compact revision
/// JSON, shared by reads and every mutation result.
fn queue_revision(queue_id: Option<&str>, comments: &[(Uuid, String)]) -> String {
    let input = RevisionInput {
        queue_id,
        comments: comments
            .iter()
            .map(|(id, updated_at)| (id.to_string(), updated_at.clone()))
            .collect(),
    };
    let compact = serde_json::to_string(&input).expect("revision input serializes");
    let digest = Sha256::digest(compact.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..32].to_string()
}

const COMMENT_COLUMNS: &str = "id, company_id, issue_id, author_type, origin,     author_agent_id, author_user_id, on_behalf_of_user_id, created_by_run_id,     body, presentation, metadata, client_request_id,     conversation_session_generation, source_trust, created_at, updated_at,     deleted_at, deleted_by_type, deleted_by_agent_id, deleted_by_user_id,     deleted_by_run_id, schema_blocks";

fn comment_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    let author_agent_id = opt_text(row, "author_agent_id")?;
    let author_type = match opt_text(row, "author_type")? {
        Some(kind) => kind,
        None if author_agent_id.is_some() => "agent".to_owned(),
        None => "user".to_owned(),
    };
    Ok(redact_value(&json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "issueId": text(row, "issue_id")?,
        "authorType": author_type,
        "origin": text(row, "origin")?,
        "authorAgentId": author_agent_id,
        "authorUserId": opt_text(row, "author_user_id")?,
        "onBehalfOfUserId": opt_text(row, "on_behalf_of_user_id")?,
        "createdByRunId": opt_text(row, "created_by_run_id")?,
        "body": text(row, "body")?,
        "presentation": kept_with_comment(row, "presentation")?,
        "metadata": kept_with_comment(row, "metadata")?,
        "clientRequestId": opt_text(row, "client_request_id")?,
        "conversationSessionGeneration": opt_int(row, "conversation_session_generation")?,
        "sourceTrust": opt_json_or_null(row, "source_trust")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
        "deletedAt": opt_text(row, "deleted_at")?,
        "deletedByType": opt_text(row, "deleted_by_type")?,
        "deletedByAgentId": opt_text(row, "deleted_by_agent_id")?,
        "deletedByUserId": opt_text(row, "deleted_by_user_id")?,
        "deletedByRunId": opt_text(row, "deleted_by_run_id")?,
        "derivedAuthorAgentId": Value::Null,
        "derivedCreatedByRunId": Value::Null,
        "derivedAuthorSource": Value::Null,
        "fastResponseRequestId": Value::Null,
        "actorProfile": Value::Null,
        "kvLabels": json!({}),
        "schemaBlocks": opt_json_or_null(row, "schema_blocks")?,
        "noSync": false,
    })))
}

struct QueueEntry {
    comment: Value,
    author_user_id: Option<String>,
    author_agent_id: Option<Uuid>,
    author_type: String,
    body: String,
    updated_at: String,
}

fn queue_entry(comment: Value) -> QueueEntry {
    let field_text = |key: &str| comment.get(key).and_then(Value::as_str).map(str::to_owned);
    QueueEntry {
        author_type: field_text("authorType").unwrap_or_default(),
        body: field_text("body").unwrap_or_default(),
        updated_at: field_text("updatedAt").unwrap_or_default(),
        author_user_id: field_text("authorUserId"),
        author_agent_id: field_text("authorAgentId").and_then(|text| Uuid::parse_str(&text).ok()),
        comment,
    }
}

async fn load_live_comment(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
    comment_id: Uuid,
) -> StoreResult<Option<QueueEntry>> {
    let sql = format!(
        "SELECT {COMMENT_COLUMNS} FROM issue_comments          WHERE id = ? AND company_id = ? AND issue_id = ? AND deleted_at IS NULL"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(comment_id.to_string())
        .bind(cid.to_string())
        .bind(issue_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    match row {
        Some(row) => Ok(Some(queue_entry(comment_value(&row)?))),
        None => Ok(None),
    }
}

fn payload_issue_id(payload: &Value) -> Option<Uuid> {
    payload
        .get("issueId")
        .or_else(|| payload.get("taskId"))
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
}

struct PendingQueue {
    wake_id: String,
    wake_status: String,
    run_id: Option<Uuid>,
    requested_by_actor_id: Option<String>,
    requested_by_actor_type: Option<String>,
    wake_payload: Value,
    entries: Vec<QueueEntry>,
    legacy_comment: Option<Uuid>,
}

async fn wake_entries(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
    wake_id: &str,
    status: &str,
    run_id: Option<Uuid>,
    payload: &Value,
    actor_type: Option<&str>,
    actor_id: Option<&str>,
    assignee: Uuid,
) -> StoreResult<Option<Vec<QueueEntry>>> {
    let indexed_rows = sqlx::query(
        "SELECT comment_id FROM queued_comments          WHERE company_id = ? AND queue_id = ? ORDER BY position, comment_id",
    )
    .bind(cid.to_string())
    .bind(wake_id)
    .fetch_all(&mut *conn)
    .await?;
    if !indexed_rows.is_empty() {
        let mut entries = Vec::new();
        for row in &indexed_rows {
            let comment_id = parse_uuid("comment_id", &text(row, "comment_id")?)?;
            if let Some(entry) = load_live_comment(conn, cid, issue_id, comment_id).await? {
                entries.push(entry);
            }
        }
        return Ok(Some(entries));
    }
    // Legacy projection: the one verified comment anchored by the
    // wake payload, with a two-way linked queued run when queued.
    if status == "queued" {
        let Some(run_id) = run_id else {
            return Ok(None);
        };
        let linked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs              WHERE id = ? AND company_id = ? AND agent_id = ?                AND wakeup_request_id = ? AND status = 'queued'",
        )
        .bind(run_id.to_string())
        .bind(cid.to_string())
        .bind(assignee.to_string())
        .bind(wake_id)
        .fetch_one(&mut *conn)
        .await?;
        if linked == 0 {
            return Ok(None);
        }
    }
    let Some(verified) =
        tree_control::verified_queue_comment(conn, cid, issue_id, payload, actor_type, actor_id)
            .await?
    else {
        return Ok(None);
    };
    let entry = load_live_comment(conn, cid, issue_id, verified.id).await?;
    Ok(entry.map(|entry| vec![entry]))
}

async fn select_pending_queue(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
    assignee: Option<Uuid>,
) -> StoreResult<Option<PendingQueue>> {
    let Some(assignee) = assignee else {
        return Ok(None);
    };
    let wakes = sqlx::query(
        "SELECT id, status, run_id, payload, requested_by_actor_type,                 requested_by_actor_id          FROM agent_wakeup_requests          WHERE company_id = ? AND agent_id = ?            AND status IN ('queued', 'deferred_issue_execution')          ORDER BY requested_at, id",
    )
    .bind(cid.to_string())
    .bind(assignee.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let mut agent_only: Option<PendingQueue> = None;
    for wake in &wakes {
        let wake_id = text(wake, "id")?;
        let status = text(wake, "status")?;
        let payload: Value = match opt_text(wake, "payload")? {
            Some(raw) => match serde_json::from_str(&raw) {
                Ok(value) => value,
                Err(_) => continue,
            },
            None => continue,
        };
        if payload_issue_id(&payload) != Some(issue_id) {
            continue;
        }
        let run_id = match opt_text(wake, "run_id")? {
            Some(raw) => Some(parse_uuid("run_id", &raw)?),
            None => None,
        };
        let actor_type = opt_text(wake, "requested_by_actor_type")?;
        let actor_id = opt_text(wake, "requested_by_actor_id")?;
        let indexed_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM queued_comments WHERE company_id = ? AND queue_id = ?",
        )
        .bind(cid.to_string())
        .bind(&wake_id)
        .fetch_one(&mut *conn)
        .await?;
        let entries = wake_entries(
            conn,
            cid,
            issue_id,
            &wake_id,
            &status,
            run_id,
            &payload,
            actor_type.as_deref(),
            actor_id.as_deref(),
            assignee,
        )
        .await?;
        let Some(entries) = entries else {
            continue;
        };
        if entries.is_empty() {
            continue;
        }
        let legacy_comment = if indexed_count == 0 {
            entries
                .first()
                .and_then(|entry| entry.comment["id"].as_str())
                .and_then(|text| Uuid::parse_str(text).ok())
        } else {
            None
        };
        let queue = PendingQueue {
            wake_id,
            wake_status: status,
            run_id,
            requested_by_actor_id: actor_id,
            requested_by_actor_type: actor_type,
            wake_payload: payload,
            entries,
            legacy_comment,
        };
        if queue
            .entries
            .iter()
            .any(|entry| entry.author_type == "user")
        {
            return Ok(Some(queue));
        }
        if agent_only.is_none() {
            agent_only = Some(queue);
        }
    }
    Ok(agent_only)
}

impl PendingQueue {
    /// The messages with when they were changed last.
    fn revision_pairs(&self) -> Vec<(Uuid, String)> {
        let pair = |entry: &QueueEntry| {
            let id = Uuid::parse_str(entry.comment["id"].as_str()?).ok()?;
            Some((id, entry.updated_at.clone()))
        };
        self.entries.iter().filter_map(pair).collect()
    }

    fn ids(&self) -> Vec<Uuid> {
        self.revision_pairs()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }
}

struct IssueQueueRow {
    assignee_agent_id: Option<Uuid>,
    execution_run_id: Option<Uuid>,
    checkout_run_id: Option<Uuid>,
}

async fn load_issue_queue_row(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
) -> StoreResult<Option<IssueQueueRow>> {
    let row = sqlx::query(
        "SELECT assignee_agent_id, execution_run_id, checkout_run_id \
         FROM issues WHERE id = ? AND company_id = ?",
    )
    .bind(issue_id.to_string())
    .bind(cid.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some(row) => Ok(Some(IssueQueueRow {
            assignee_agent_id: super::opt_uuid(&row, "assignee_agent_id")?,
            execution_run_id: super::opt_uuid(&row, "execution_run_id")?,
            checkout_run_id: super::opt_uuid(&row, "checkout_run_id")?,
        })),
        None => Ok(None),
    }
}

async fn verified_running_target(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
    run_id: Uuid,
) -> StoreResult<bool> {
    let run = match Store::get_run_on(&mut *conn, run_id).await {
        Ok(run) => run,
        Err(StoreError::NotFound(_)) => return Ok(false),
        Err(err) => return Err(err),
    };
    if run.company_id != cid || run.status != paperclip_domain::HeartbeatRunStatus::Running {
        return Ok(false);
    }
    let linked = tree_control::run_issue_id(conn, &run).await?;
    Ok(linked == Some(issue_id))
}

/// The run that works on the task now, other than the one that waits with the
/// messages.
async fn running_before(
    conn: &mut sqlx::AnyConnection,
    (cid, issue_id): (Uuid, Uuid),
    row: &IssueQueueRow,
    waiting: Option<Uuid>,
) -> StoreResult<Option<Uuid>> {
    for pointer in [row.execution_run_id, row.checkout_run_id] {
        if let Some(pointer) = pointer.filter(|pointer| Some(*pointer) != waiting)
            && verified_running_target(conn, cid, issue_id, pointer).await?
        {
            return Ok(Some(pointer));
        }
    }
    Ok(None)
}

async fn build_snapshot(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
    writer_id: Option<&str>,
) -> StoreResult<Value> {
    let issue_row = load_issue_queue_row(conn, cid, issue_id).await?;
    let selected = match &issue_row {
        Some(row) => select_pending_queue(conn, cid, issue_id, row.assignee_agent_id).await?,
        None => None,
    };
    let Some(queue) = selected else {
        return Ok(json!({
            "issueId": issue_id.to_string(),
            "queueId": Value::Null,
            "state": Value::Null,
            "targetRunId": Value::Null,
            "revision": queue_revision(None, &[]),
            "protocol": "legacy",
            "steeringDisposition": "unsupported",
            "executionWait": Value::Null,
            "firstTurnCommentIds": Value::Null,
            "entries": [],
        }));
    };
    // A different running run holding the issue pointers displays the
    // waiting queue as deferred, targeting that run.
    let other_running = match &issue_row {
        Some(row) => running_before(conn, (cid, issue_id), row, queue.run_id).await?,
        None => None,
    };
    let deferred = queue.wake_status == "deferred_issue_execution" || other_running.is_some();
    let target_run_id: Option<Uuid> = if deferred {
        other_running.or_else(|| {
            if queue.wake_status == "deferred_issue_execution" {
                queue.run_id
            } else {
                None
            }
        })
    } else {
        None
    };
    let revision_pairs = queue.revision_pairs();
    let entries: Vec<Value> = queue
        .entries
        .iter()
        .enumerate()
        .map(|(position, entry)| {
            let can_edit = writer_id.is_some() && entry.author_user_id.as_deref() == writer_id;
            let can_discard = writer_id.is_some()
                && (entry.author_user_id.as_deref() == writer_id
                    || entry.author_agent_id.is_some());
            json!({
                "source": Value::Null,
                "comment": entry.comment,
                "position": position,
                "canEdit": can_edit,
                "canDiscard": can_discard,
            })
        })
        .collect();
    Ok(json!({
        "issueId": issue_id.to_string(),
        "queueId": queue.wake_id,
        "state": if deferred { "deferred" } else { "queued" },
        "targetRunId": target_run_id.map(|id| id.to_string()),
        "revision": queue_revision(Some(&queue.wake_id), &revision_pairs),
        "protocol": "legacy",
        "steeringDisposition": "unsupported",
        "executionWait": Value::Null,
        "firstTurnCommentIds": Value::Null,
        "entries": entries,
    }))
}

/// Rewrite the wake payload and linked run context projections for
/// the surviving ordered IDs. Nested and run keys track the last ID;
/// top-level wake keys track the last comment by the wake's original
/// board author (`anchor`), or are removed when none survives.
pub(super) async fn rewrite_queue_projections_on(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    wake_id: &str,
    run_id: Option<Uuid>,
    ordered: &[Uuid],
    anchor: Option<Uuid>,
    stamp: &str,
) -> StoreResult<()> {
    let ordered_texts: Vec<String> = ordered.iter().map(Uuid::to_string).collect();
    let last = ordered_texts.last().cloned();
    let wake_row =
        sqlx::query("SELECT payload FROM agent_wakeup_requests WHERE id = ? AND company_id = ?")
            .bind(wake_id)
            .bind(cid.to_string())
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(wake_row) = wake_row {
        let mut payload: Value = opt_text(&wake_row, "payload")?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .filter(|value| value.is_object())
            .unwrap_or_else(|| json!({}));
        let object = payload.as_object_mut().expect("payload object");
        object.remove("wakeCommentIds");
        match &anchor {
            Some(anchor) => {
                object.insert("commentId".to_owned(), json!(anchor.to_string()));
                object.insert("wakeCommentId".to_owned(), json!(anchor.to_string()));
            }
            None => {
                object.remove("commentId");
                object.remove("wakeCommentId");
            }
        }
        let nested = object
            .entry("_paperclipWakeContext".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(nested) = nested.as_object_mut() {
            match &last {
                Some(last) => {
                    nested.insert("wakeCommentIds".to_owned(), json!(ordered_texts));
                    nested.insert("wakeCommentId".to_owned(), json!(last));
                    nested.insert("commentId".to_owned(), json!(last));
                }
                None => {
                    nested.remove("wakeCommentIds");
                    nested.remove("wakeCommentId");
                    nested.remove("commentId");
                }
            }
        }
        sqlx::query(
            "UPDATE agent_wakeup_requests SET payload = ?, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(payload.to_string())
        .bind(stamp)
        .bind(wake_id)
        .bind(cid.to_string())
        .execute(&mut *conn)
        .await?;
    }
    if let Some(run_id) = run_id {
        let run_row = sqlx::query(
            "SELECT context_snapshot FROM heartbeat_runs \
             WHERE id = ? AND company_id = ?",
        )
        .bind(run_id.to_string())
        .bind(cid.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(run_row) = run_row {
            let mut context: Value = opt_text(&run_row, "context_snapshot")?
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .filter(|value| value.is_object())
                .unwrap_or_else(|| json!({}));
            let object = context.as_object_mut().expect("context object");
            match &last {
                Some(last) => {
                    object.insert("wakeCommentIds".to_owned(), json!(ordered_texts));
                    object.insert("commentId".to_owned(), json!(last));
                    object.insert("wakeCommentId".to_owned(), json!(last));
                }
                None => {
                    object.remove("wakeCommentIds");
                    object.remove("commentId");
                    object.remove("wakeCommentId");
                }
            }
            sqlx::query(
                "UPDATE heartbeat_runs SET context_snapshot = ?, updated_at = ? \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(context.to_string())
            .bind(stamp)
            .bind(run_id.to_string())
            .bind(cid.to_string())
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

fn anchor_for(entries: &[QueueEntry], original_author: Option<&str>) -> Option<Uuid> {
    let author = original_author?;
    entries.iter().rev().find_map(|entry| {
        if entry.author_user_id.as_deref() == Some(author) {
            entry.comment["id"]
                .as_str()
                .and_then(|text| Uuid::parse_str(text).ok())
        } else {
            None
        }
    })
}

/// Materialize a legacy verified receipt into an index row when the
/// wake has none. Returns the materialized comment ID.
pub(super) async fn materialize_legacy_queue_on(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
    wake_id: &str,
    payload: &Value,
    actor_type: Option<&str>,
    actor_id: Option<&str>,
    stamp: &str,
) -> StoreResult<Option<Uuid>> {
    let existing: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM queued_comments WHERE company_id = ? AND queue_id = ?",
    )
    .bind(cid.to_string())
    .bind(wake_id)
    .fetch_one(&mut *conn)
    .await?;
    if existing > 0 {
        return Ok(None);
    }
    let Some(comment_id) = tree_control::interaction_comment(payload, issue_id) else {
        return Ok(None);
    };
    let verified =
        tree_control::verified_queue_comment(conn, cid, issue_id, payload, actor_type, actor_id)
            .await?;
    if verified.as_ref().map(|value| value.id) != Some(comment_id) {
        return Ok(None);
    }
    sqlx::query(
        "INSERT INTO queued_comments \
             (company_id, issue_id, queue_id, comment_id, position, created_at) \
         VALUES (?, ?, ?, ?, 0, ?)",
    )
    .bind(cid.to_string())
    .bind(issue_id.to_string())
    .bind(wake_id)
    .bind(comment_id.to_string())
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    Ok(Some(comment_id))
}

async fn insert_queue_activity(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    writer_id: &str,
    action: &str,
    issue_id: Uuid,
    details: Value,
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO activity_log \
             (id, company_id, actor_type, actor_id, action, entity_type, \
              entity_id, agent_id, run_id, details, created_at) \
         VALUES (?, ?, 'user', ?, ?, 'issue', ?, NULL, NULL, ?, ?)",
    )
    .bind(super::new_id().to_string())
    .bind(cid.to_string())
    .bind(writer_id)
    .bind(action)
    .bind(issue_id.to_string())
    .bind(redact_value(&details).to_string())
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn receipt_is_dispatching(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
    assignee: Option<Uuid>,
    queue_id: &str,
) -> StoreResult<bool> {
    let Some(assignee) = assignee else {
        return Ok(false);
    };
    let Ok(wake_uuid) = Uuid::parse_str(queue_id) else {
        return Ok(false);
    };
    let row = sqlx::query(
        "SELECT status, run_id, payload FROM agent_wakeup_requests \
         WHERE id = ? AND company_id = ? AND agent_id = ?",
    )
    .bind(wake_uuid.to_string())
    .bind(cid.to_string())
    .bind(assignee.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let payload: Value = match opt_text(&row, "payload")? {
        Some(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(value) => value,
            Err(_) => return Ok(false),
        },
        None => return Ok(false),
    };
    if payload_issue_id(&payload) != Some(issue_id) {
        return Ok(false);
    }
    if text(&row, "status")? == "claimed" {
        return Ok(true);
    }
    if let Some(run_id) = opt_text(&row, "run_id")? {
        let run_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM heartbeat_runs WHERE id = ? AND company_id = ?")
                .bind(&run_id)
                .bind(cid.to_string())
                .fetch_optional(&mut *conn)
                .await?;
        if run_status.as_deref() == Some("running") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn next_stamp_after(previous: &str) -> StoreResult<String> {
    let parsed = parse_time("updated_at", previous)?;
    Ok(fmt_time(parsed + Duration::milliseconds(1)))
}

/// The queue that somebody means, if it is still as they saw it.
async fn queue_on(
    conn: &mut sqlx::AnyConnection,
    (cid, issue_id): (Uuid, Uuid),
    (queue_id, revision): (&str, &str),
    stamp: &str,
) -> StoreResult<Result<PendingQueue, QueuedCommentResult>> {
    let issue_row = load_issue_queue_row(&mut *conn, cid, issue_id).await?;
    let Some(issue_row) = issue_row else {
        return Ok(Err(QueuedCommentResult::IssueNotFound));
    };
    let selected =
        select_pending_queue(&mut *conn, cid, issue_id, issue_row.assignee_agent_id).await?;
    let Some(mut queue) = selected else {
        if receipt_is_dispatching(
            &mut *conn,
            cid,
            issue_id,
            issue_row.assignee_agent_id,
            queue_id,
        )
        .await?
        {
            return Ok(Err(QueuedCommentResult::AlreadyDispatching));
        }
        return Ok(Err(QueuedCommentResult::NotPending));
    };
    if queue.wake_id != queue_id {
        if receipt_is_dispatching(
            &mut *conn,
            cid,
            issue_id,
            issue_row.assignee_agent_id,
            queue_id,
        )
        .await?
        {
            return Ok(Err(QueuedCommentResult::AlreadyDispatching));
        }
        return Ok(Err(QueuedCommentResult::StaleQueue));
    }
    if queue.legacy_comment.is_some() {
        materialize_legacy_queue_on(
            &mut *conn,
            cid,
            issue_id,
            &queue.wake_id,
            &queue.wake_payload.clone(),
            queue.requested_by_actor_type.as_deref(),
            queue.requested_by_actor_id.as_deref(),
            stamp,
        )
        .await?;
        queue.legacy_comment = None;
    }
    if queue_revision(Some(&queue.wake_id), &queue.revision_pairs()) != revision {
        return Ok(Err(QueuedCommentResult::StaleRevision));
    }
    Ok(Ok(queue))
}

/// What became of a wish to have the waiting messages heard at once.
pub enum QueueInterrupt {
    /// This run was stopped for them. Its program is still to be told.
    Stopped { run: Uuid, snapshot: Value },
    /// They are not as they were seen.
    Refused(QueuedCommentResult),
    /// No run of their agent works before them, so that they are heard next
    /// anyway.
    NotWaiting,
    /// Another run works now.
    StaleTarget,
}

impl Store {
    /// Board queue snapshot for one issue. `writer_id` is the board
    /// caller's effective identity for canEdit/canDiscard; viewers
    /// and non-board readers pass `None`.
    pub async fn get_queued_comments(
        &self,
        cid: Uuid,
        issue_id: Uuid,
        writer_id: Option<&str>,
    ) -> StoreResult<Value> {
        let mut conn = self.pool().acquire().await?;
        build_snapshot(&mut conn, cid, issue_id, writer_id).await
    }

    /// Whether the messages that somebody means still wait as they saw them.
    pub async fn check_queued_comments(
        &self,
        (cid, issue_id): (Uuid, Uuid),
        (queue_id, revision): (&str, &str),
        comment: Uuid,
    ) -> StoreResult<Option<QueuedCommentResult>> {
        let mut tx = self.begin_tree_write(cid).await?;
        let stamp = fmt_time(super::now());
        let queue = queue_on(&mut tx, (cid, issue_id), (queue_id, revision), &stamp).await?;
        Ok(match queue {
            Ok(queue) if queue.ids().contains(&comment) => None,
            Ok(_) => Some(QueuedCommentResult::NotPending),
            Err(refused) => Some(refused),
        })
    }

    /// Stop the run that works before the waiting messages, so that they are
    /// heard next. `target` is the run that somebody saw at work.
    pub async fn interrupt_for_queue(
        &self,
        (cid, issue_id): (Uuid, Uuid),
        writer_id: &str,
        (queue_id, revision): (&str, &str),
        target: Option<&str>,
    ) -> StoreResult<QueueInterrupt> {
        // With the lock under which the next run begins.
        let mut tx = self.begin_tree_write(cid).await?;
        let stamp = fmt_time(super::now());
        let queue = queue_on(&mut tx, (cid, issue_id), (queue_id, revision), &stamp).await?;
        let queue = match queue {
            Ok(queue) => queue,
            Err(refused) => return Ok(QueueInterrupt::Refused(refused)),
        };
        let Some(row) = load_issue_queue_row(&mut tx, cid, issue_id).await? else {
            return Ok(QueueInterrupt::Refused(QueuedCommentResult::IssueNotFound));
        };
        let running = running_before(&mut tx, (cid, issue_id), &row, queue.run_id).await?;
        let Some(running) = running else {
            return Ok(QueueInterrupt::NotWaiting);
        };
        if target != Some(running.to_string().as_str()) {
            return Ok(QueueInterrupt::StaleTarget);
        }
        // One that gives the task away finishes first.
        let agent = Self::get_run_on(&mut *tx, running).await?.agent_id;
        if row.assignee_agent_id != Some(agent) {
            return Ok(QueueInterrupt::NotWaiting);
        }
        let issue = Self::get_issue_on(&mut *tx, issue_id).await?;
        let (who, why) = ((row.assignee_agent_id, None), TaskStop::Waiting);
        let stopped =
            tree_control::interrupt_running_issue(&mut tx, &issue, who, why, &stamp).await?;
        if stopped != Some(running) {
            return Ok(QueueInterrupt::StaleTarget);
        }
        let details = json!({ "queueId": queue_id, "targetRunId": running });
        let action = "issue.queued_comments_interrupted";
        insert_queue_activity(&mut tx, cid, writer_id, action, issue_id, details, &stamp).await?;
        let snapshot = build_snapshot(&mut tx, cid, issue_id, Some(writer_id)).await?;
        tx.commit().await?;
        Ok(QueueInterrupt::Stopped {
            run: running,
            snapshot,
        })
    }

    /// One locked edit/reorder/discard. Classification uses the
    /// submitted queue ID against the currently selected pending
    /// queue, then revision, then the entry rules; every outcome
    /// except `Updated` rolls back without writing.
    pub async fn change_queued_comments(
        &self,
        cid: Uuid,
        issue_id: Uuid,
        writer_id: &str,
        queue_id: &str,
        revision: &str,
        change: QueuedCommentChange,
        extract_refs: impl Fn(&str, &[(Uuid, String)], Uuid) -> Vec<(Uuid, String)>,
    ) -> StoreResult<QueuedCommentResult> {
        let mut tx = self.begin_tree_write(cid).await?;
        let stamp = fmt_time(super::now());
        let queue = queue_on(&mut tx, (cid, issue_id), (queue_id, revision), &stamp).await?;
        let queue = match queue {
            Ok(queue) => queue,
            Err(refused) => return Ok(refused),
        };
        let entry_ids = queue.ids();
        match change {
            QueuedCommentChange::Edit { comment_id, body } => {
                let Some(entry) = queue
                    .entries
                    .iter()
                    .find(|entry| entry.comment["id"] == json!(comment_id.to_string()))
                else {
                    return Ok(QueuedCommentResult::NotPending);
                };
                if entry.author_user_id.as_deref() != Some(writer_id) {
                    return Ok(QueuedCommentResult::EditForbidden);
                }
                let merged_bytes: usize = queue
                    .entries
                    .iter()
                    .map(|entry| entry.body.len())
                    .sum::<usize>()
                    - entry.body.len()
                    + body.len();
                if merged_bytes > MAX_QUEUE_BYTES {
                    return Ok(QueuedCommentResult::DeliveryTooLarge);
                }
                let now_stamp = fmt_time(super::now());
                let new_updated = if now_stamp > entry.updated_at {
                    now_stamp
                } else {
                    next_stamp_after(&entry.updated_at)?
                };
                sqlx::query(
                    "UPDATE issue_comments SET body = ?, schema_blocks = '[]', updated_at = ? \
                     WHERE id = ? AND company_id = ? AND issue_id = ? \
                       AND deleted_at IS NULL",
                )
                .bind(&body)
                .bind(&new_updated)
                .bind(comment_id.to_string())
                .bind(cid.to_string())
                .bind(issue_id.to_string())
                .execute(&mut *tx)
                .await?;
                super::board_events::retell_comment_on(&mut tx, comment_id, Some(&body)).await?;
                sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ? AND company_id = ?")
                    .bind(&stamp)
                    .bind(issue_id.to_string())
                    .bind(cid.to_string())
                    .execute(&mut *tx)
                    .await?;
                let pair_query = sqlx::query(
                    "SELECT id, identifier FROM issues \
                     WHERE company_id = ? AND identifier IS NOT NULL AND identifier <> '' \
                     ORDER BY id",
                )
                .bind(cid.to_string());
                let pair_rows = pair_query.fetch_all(&mut *tx).await?;
                let mut pairs: Vec<(Uuid, String)> = Vec::new();
                for row in &pair_rows {
                    if let (Ok(id), Some(identifier)) = (
                        parse_uuid("id", &text(row, "id")?),
                        opt_text(row, "identifier")?,
                    ) {
                        pairs.push((id, identifier));
                    }
                }
                let targets = extract_refs(&body, &pairs, issue_id);
                Self::replace_issue_reference_mentions_on(
                    &mut tx,
                    cid,
                    issue_id,
                    "comment",
                    &comment_id.to_string(),
                    None,
                    &targets,
                )
                .await?;
                rewrite_queue_projections_on(
                    &mut tx,
                    cid,
                    &queue.wake_id,
                    queue.run_id,
                    &entry_ids,
                    anchor_for(&queue.entries, queue.requested_by_actor_id.as_deref()),
                    &stamp,
                )
                .await?;
                let snapshot = build_snapshot(&mut tx, cid, issue_id, Some(writer_id)).await?;
                insert_queue_activity(
                    &mut tx,
                    cid,
                    writer_id,
                    "issue.queued_comment_edited",
                    issue_id,
                    json!({
                        "commentId": comment_id.to_string(),
                        "queueId": queue_id,
                        "revision": snapshot["revision"].clone(),
                    }),
                    &stamp,
                )
                .await?;
                tx.commit().await?;
                Ok(QueuedCommentResult::Updated(snapshot))
            }
            QueuedCommentChange::Reorder {
                ordered_comment_ids,
            } => {
                let mut ordered: Vec<Uuid> = Vec::with_capacity(ordered_comment_ids.len());
                let mut valid = ordered_comment_ids.len() == entry_ids.len();
                if valid {
                    let mut seen: std::collections::BTreeSet<Uuid> =
                        std::collections::BTreeSet::new();
                    for raw in &ordered_comment_ids {
                        match Uuid::parse_str(raw) {
                            Ok(parsed) if seen.insert(parsed) => ordered.push(parsed),
                            _ => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    if valid && ordered.iter().any(|id| !entry_ids.contains(id)) {
                        valid = false;
                    }
                }
                if !valid {
                    return Ok(QueuedCommentResult::OrderMismatch);
                }
                for (position, comment_id) in ordered.iter().enumerate() {
                    sqlx::query(
                        "UPDATE queued_comments SET position = ? \
                         WHERE company_id = ? AND queue_id = ? AND comment_id = ?",
                    )
                    .bind(position as i64)
                    .bind(cid.to_string())
                    .bind(&queue.wake_id)
                    .bind(comment_id.to_string())
                    .execute(&mut *tx)
                    .await?;
                }
                let by_id: BTreeMap<Uuid, &QueueEntry> = queue
                    .entries
                    .iter()
                    .filter_map(|entry| {
                        entry.comment["id"]
                            .as_str()
                            .and_then(|text| Uuid::parse_str(text).ok())
                            .map(|id| (id, entry))
                    })
                    .collect();
                let reordered_entries: Vec<QueueEntry> = ordered
                    .iter()
                    .filter_map(|id| by_id.get(id).map(|entry| (*entry).clone_entry()))
                    .collect();
                rewrite_queue_projections_on(
                    &mut tx,
                    cid,
                    &queue.wake_id,
                    queue.run_id,
                    &ordered,
                    anchor_for(&reordered_entries, queue.requested_by_actor_id.as_deref()),
                    &stamp,
                )
                .await?;
                let snapshot = build_snapshot(&mut tx, cid, issue_id, Some(writer_id)).await?;
                insert_queue_activity(
                    &mut tx,
                    cid,
                    writer_id,
                    "issue.queued_comments_reordered",
                    issue_id,
                    json!({
                        "orderedCommentIds": ordered_comment_ids,
                        "queueId": queue_id,
                        "revision": snapshot["revision"].clone(),
                    }),
                    &stamp,
                )
                .await?;
                tx.commit().await?;
                Ok(QueuedCommentResult::Updated(snapshot))
            }
            QueuedCommentChange::Discard { comment_id } => {
                let Some(entry) = queue
                    .entries
                    .iter()
                    .find(|entry| entry.comment["id"] == json!(comment_id.to_string()))
                else {
                    return Ok(QueuedCommentResult::NotPending);
                };
                let owns = entry.author_user_id.as_deref() == Some(writer_id);
                let board_may_discard_agent = entry.author_agent_id.is_some();
                if !owns && !board_may_discard_agent {
                    return Ok(QueuedCommentResult::DiscardForbidden);
                }
                Self::replace_issue_reference_mentions_on(
                    &mut tx,
                    cid,
                    issue_id,
                    "comment",
                    &comment_id.to_string(),
                    None,
                    &[],
                )
                .await?;
                sqlx::query(
                    "UPDATE issue_comments SET deleted_at = ?, \
                        deleted_by_type = 'user', deleted_by_agent_id = NULL, \
                        deleted_by_user_id = ?, updated_at = ? \
                     WHERE id = ? AND company_id = ? AND issue_id = ? \
                       AND deleted_at IS NULL",
                )
                .bind(&stamp)
                .bind(writer_id)
                .bind(&stamp)
                .bind(comment_id.to_string())
                .bind(cid.to_string())
                .bind(issue_id.to_string())
                .execute(&mut *tx)
                .await?;
                let (company, comment) = (cid.to_string(), comment_id.to_string());
                super::decision_training::forget_comment_on(&mut tx, &company, &comment, &stamp)
                    .await?;
                super::board_events::retell_comment_on(&mut tx, comment_id, None).await?;
                sqlx::query(
                    "DELETE FROM queued_comments \
                     WHERE company_id = ? AND queue_id = ? AND comment_id = ?",
                )
                .bind(cid.to_string())
                .bind(&queue.wake_id)
                .bind(comment_id.to_string())
                .execute(&mut *tx)
                .await?;
                let remaining: Vec<Uuid> = entry_ids
                    .iter()
                    .copied()
                    .filter(|id| *id != comment_id)
                    .collect();
                for (position, remaining_id) in remaining.iter().enumerate() {
                    sqlx::query(
                        "UPDATE queued_comments SET position = ? \
                         WHERE company_id = ? AND queue_id = ? AND comment_id = ?",
                    )
                    .bind(position as i64)
                    .bind(cid.to_string())
                    .bind(&queue.wake_id)
                    .bind(remaining_id.to_string())
                    .execute(&mut *tx)
                    .await?;
                }
                let remaining_entries: Vec<QueueEntry> = queue
                    .entries
                    .iter()
                    .filter(|entry| entry.comment["id"] != json!(comment_id.to_string()))
                    .map(QueueEntry::clone_entry)
                    .collect();
                let mut cancelled_run_id: Option<Uuid> = None;
                if remaining.is_empty() {
                    rewrite_queue_projections_on(
                        &mut tx,
                        cid,
                        &queue.wake_id,
                        queue.run_id,
                        &[],
                        None,
                        &stamp,
                    )
                    .await?;
                    let wake_cancelled = sqlx::query(
                        "UPDATE agent_wakeup_requests SET status = 'cancelled', \
                            finished_at = ?, error = ?, updated_at = ? \
                         WHERE id = ? AND company_id = ? AND status = ?",
                    )
                    .bind(&stamp)
                    .bind(DISCARD_ERROR)
                    .bind(&stamp)
                    .bind(&queue.wake_id)
                    .bind(cid.to_string())
                    .bind(&queue.wake_status)
                    .execute(&mut *tx)
                    .await?;
                    if wake_cancelled.rows_affected() == 0 {
                        return Ok(QueuedCommentResult::AlreadyDispatching);
                    }
                    if let Some(run_id) = queue.run_id {
                        let run_cancelled = sqlx::query(
                            "UPDATE heartbeat_runs SET status = 'cancelled', \
                                finished_at = ?, error = ?, \
                                error_code = 'queued_comment_discarded', \
                                updated_at = ? \
                             WHERE id = ? AND company_id = ? AND status = 'queued'",
                        )
                        .bind(&stamp)
                        .bind(DISCARD_ERROR)
                        .bind(&stamp)
                        .bind(run_id.to_string())
                        .bind(cid.to_string())
                        .execute(&mut *tx)
                        .await?;
                        if run_cancelled.rows_affected() == 0 {
                            return Ok(QueuedCommentResult::AlreadyDispatching);
                        }
                        cancelled_run_id = Some(run_id);
                        sqlx::query(
                            "UPDATE issues SET checkout_run_id = NULL, updated_at = ? \
                             WHERE id = ? AND company_id = ? AND checkout_run_id = ?",
                        )
                        .bind(&stamp)
                        .bind(issue_id.to_string())
                        .bind(cid.to_string())
                        .bind(run_id.to_string())
                        .execute(&mut *tx)
                        .await?;
                        sqlx::query(
                            "UPDATE issues SET execution_run_id = NULL, \
                                execution_locked_at = NULL, updated_at = ? \
                             WHERE id = ? AND company_id = ? AND execution_run_id = ?",
                        )
                        .bind(&stamp)
                        .bind(issue_id.to_string())
                        .bind(cid.to_string())
                        .bind(run_id.to_string())
                        .execute(&mut *tx)
                        .await?;
                    }
                } else {
                    rewrite_queue_projections_on(
                        &mut tx,
                        cid,
                        &queue.wake_id,
                        queue.run_id,
                        &remaining,
                        anchor_for(&remaining_entries, queue.requested_by_actor_id.as_deref()),
                        &stamp,
                    )
                    .await?;
                }
                sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ? AND company_id = ?")
                    .bind(&stamp)
                    .bind(issue_id.to_string())
                    .bind(cid.to_string())
                    .execute(&mut *tx)
                    .await?;
                let snapshot = build_snapshot(&mut tx, cid, issue_id, Some(writer_id)).await?;
                insert_queue_activity(
                    &mut tx,
                    cid,
                    writer_id,
                    "issue.queued_comment_discarded",
                    issue_id,
                    json!({
                        "commentId": comment_id.to_string(),
                        "queueId": queue_id,
                        "revision": snapshot["revision"].clone(),
                        "cancelledRunId": cancelled_run_id.map(|id| id.to_string()),
                    }),
                    &stamp,
                )
                .await?;
                tx.commit().await?;
                Ok(QueuedCommentResult::Updated(snapshot))
            }
        }
    }
}

impl Store {
    /// Bodies claimed by one queued run, in queue order. Indexed
    /// rows join through the wake's run link; a legacy verified
    /// wake without rows projects its single anchored comment.
    pub async fn claimed_queued_comments(
        &self,
        cid: Uuid,
        issue_id: Uuid,
        run_id: Uuid,
    ) -> StoreResult<Vec<ClaimedQueuedComment>> {
        let mut conn = self.pool().acquire().await?;
        let rows = sqlx::query(
            "SELECT c.id AS id, c.body AS body, c.source_trust AS source_trust \
             FROM queued_comments q \
             JOIN agent_wakeup_requests w \
               ON w.id = q.queue_id AND w.company_id = q.company_id \
             JOIN issue_comments c \
               ON c.id = q.comment_id AND c.company_id = q.company_id \
               AND c.issue_id = q.issue_id AND c.deleted_at IS NULL \
             WHERE q.company_id = ? AND q.issue_id = ? AND w.run_id = ? \
             ORDER BY q.position, q.comment_id",
        )
        .bind(cid.to_string())
        .bind(issue_id.to_string())
        .bind(run_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
        let mut claimed: Vec<ClaimedQueuedComment> = Vec::new();
        for row in &rows {
            let trust = opt_json_or_null(row, "source_trust")?;
            claimed.push(ClaimedQueuedComment {
                id: parse_uuid("id", &text(row, "id")?)?,
                body: text(row, "body")?,
                source_trust: if trust.is_null() { None } else { Some(trust) },
            });
        }
        if !claimed.is_empty() {
            return Ok(claimed);
        }
        let wake = sqlx::query(
            "SELECT payload, requested_by_actor_type, requested_by_actor_id \
             FROM agent_wakeup_requests \
             WHERE company_id = ? AND run_id = ? \
             ORDER BY requested_at, id LIMIT 1",
        )
        .bind(cid.to_string())
        .bind(run_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let Some(wake) = wake else {
            return Ok(claimed);
        };
        let Some(payload_text) = opt_text(&wake, "payload")? else {
            return Ok(claimed);
        };
        let Ok(payload) = serde_json::from_str::<Value>(&payload_text) else {
            return Ok(claimed);
        };
        let verified = tree_control::verified_queue_comment(
            &mut conn,
            cid,
            issue_id,
            &payload,
            opt_text(&wake, "requested_by_actor_type")?.as_deref(),
            opt_text(&wake, "requested_by_actor_id")?.as_deref(),
        )
        .await?;
        if let Some(verified) = verified {
            claimed.push(ClaimedQueuedComment {
                id: verified.id,
                body: verified.body,
                source_trust: None,
            });
        }
        Ok(claimed)
    }
}

async fn live_queue_totals(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    queue_id: &str,
) -> StoreResult<(usize, usize, Vec<Uuid>)> {
    let rows = sqlx::query(
        "SELECT q.comment_id AS comment_id, c.body AS body \
         FROM queued_comments q \
         JOIN issue_comments c \
           ON c.id = q.comment_id AND c.company_id = q.company_id \
           AND c.issue_id = q.issue_id AND c.deleted_at IS NULL \
         WHERE q.company_id = ? AND q.queue_id = ? \
         ORDER BY q.position, q.comment_id",
    )
    .bind(cid.to_string())
    .bind(queue_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut ids = Vec::new();
    let mut bytes = 0usize;
    for row in &rows {
        ids.push(parse_uuid("comment_id", &text(row, "comment_id")?)?);
        bytes += text(row, "body")?.len();
    }
    Ok((ids.len(), bytes, ids))
}

/// Admission (W2-12): returns the existing run when the verified
/// comment already sits in a live queue or coalesces into the same
/// author's still-queued wake within bounds. `None` means the
/// caller creates the new wake and then calls
/// [`insert_queue_row_on`].
pub(super) async fn admit_verified_board_comment(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    agent_id: Uuid,
    issue_id: Uuid,
    comment_id: Uuid,
    body: &str,
    actor_id: &str,
    explicit_idempotency: bool,
    stamp: &str,
) -> StoreResult<Option<Uuid>> {
    if body.len() > MAX_QUEUE_BYTES {
        return Err(StoreError::Conflict(
            "Queued messages are too large for one delivery".to_owned(),
        ));
    }
    let existing = sqlx::query(
        "SELECT w.run_id AS run_id FROM queued_comments q \
         JOIN agent_wakeup_requests w \
           ON w.id = q.queue_id AND w.company_id = q.company_id \
         WHERE q.company_id = ? AND q.comment_id = ? \
           AND w.status IN ('queued', 'deferred_issue_execution') \
         LIMIT 1",
    )
    .bind(cid.to_string())
    .bind(comment_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(row) = existing
        && let Some(run_text) = opt_text(&row, "run_id")?
    {
        return Ok(Some(parse_uuid("run_id", &run_text)?));
    }
    if explicit_idempotency {
        return Ok(None);
    }
    // What a run answers for a chat goes out to it, so nothing else joins that.
    let target = sqlx::query(
        "SELECT w.id AS id, w.run_id AS run_id FROM agent_wakeup_requests w \
         JOIN heartbeat_runs r \
           ON r.id = w.run_id AND r.company_id = w.company_id \
           AND r.wakeup_request_id = w.id AND r.status = 'queued' \
         WHERE w.company_id = ? AND w.agent_id = ? AND w.status = 'queued' \
           AND w.requested_by_actor_id = ? \
           AND COALESCE(json_extract(w.payload, '$.source'), '') <> 'chat:slack' \
           AND json_extract(w.payload, '$.issueId') = ? \
         ORDER BY w.requested_at, w.id LIMIT 1",
    )
    .bind(cid.to_string())
    .bind(agent_id.to_string())
    .bind(actor_id)
    .bind(issue_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(target) = target else {
        return Ok(None);
    };
    let wake_id = text(&target, "id")?;
    let Some(run_text) = opt_text(&target, "run_id")? else {
        return Ok(None);
    };
    let run_id = parse_uuid("run_id", &run_text)?;
    let (count, bytes, mut ordered) = live_queue_totals(conn, cid, &wake_id).await?;
    if count >= MAX_QUEUE_ENTRIES || bytes + body.len() > MAX_QUEUE_BYTES {
        return Ok(None);
    }
    sqlx::query(
        "INSERT INTO queued_comments \
             (company_id, issue_id, queue_id, comment_id, position, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(cid.to_string())
    .bind(issue_id.to_string())
    .bind(&wake_id)
    .bind(comment_id.to_string())
    .bind(count as i64)
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    ordered.push(comment_id);
    rewrite_queue_projections_on(
        conn,
        cid,
        &wake_id,
        Some(run_id),
        &ordered,
        Some(comment_id),
        stamp,
    )
    .await?;
    Ok(Some(run_id))
}

/// Post-insert hook for a freshly created verified wake: index its
/// single comment at position 0 and rewrite both projections.
pub(super) async fn insert_queue_row_on(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    issue_id: Uuid,
    wake_id: &str,
    run_id: Option<Uuid>,
    comment_id: Uuid,
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO queued_comments \
             (company_id, issue_id, queue_id, comment_id, position, created_at) \
         VALUES (?, ?, ?, ?, 0, ?)",
    )
    .bind(cid.to_string())
    .bind(issue_id.to_string())
    .bind(wake_id)
    .bind(comment_id.to_string())
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    rewrite_queue_projections_on(
        conn,
        cid,
        wake_id,
        run_id,
        &[comment_id],
        Some(comment_id),
        stamp,
    )
    .await?;
    Ok(())
}

/// True when the wake already has index rows (claim-path fence).
pub(super) async fn wake_has_queue_rows(
    conn: &mut sqlx::AnyConnection,
    cid: Uuid,
    wake_id: &str,
) -> StoreResult<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM queued_comments WHERE company_id = ? AND queue_id = ?",
    )
    .bind(cid.to_string())
    .bind(wake_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(count > 0)
}

impl QueueEntry {
    fn clone_entry(&self) -> QueueEntry {
        QueueEntry {
            comment: self.comment.clone(),
            author_user_id: self.author_user_id.clone(),
            author_agent_id: self.author_agent_id,
            author_type: self.author_type.clone(),
            body: self.body.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}
