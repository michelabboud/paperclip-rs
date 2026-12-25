//! Examples of decisions to learn from (W4-20): what was known about a task
//! when somebody decided, and what they decided. Mirrors TS
//! `services/decision-training.ts`.
//!
//! An example is a copy, so whatever takes content away takes it out of the
//! examples too: a deleted comment, a deleted task, and what a run got from a
//! tool whose content is deleted.

use std::collections::{BTreeMap, BTreeSet};

use paperclip_domain::redaction::{redact_text, redact_value};
use serde_json::{Map, Value, json};
use sqlx::any::AnyRow;
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::resource_visibility::{ReadScope, approval_read_condition, issue_read_condition};
use super::{Store, StoreError, StoreResult, fmt_time, like_escape, new_id, now, opt_text, text};

/// What is done with copies of content that was deleted.
pub const RETENTION: &str = "scrub_deleted_comments_v1";

/// The apps of Google by which a connection is made, and what a sign-in may
/// be made for. What comes from there is not kept in examples.
const GOOGLE_APPS: &str = "'gmail', 'google-calendar', 'google-chat', 'google-docs', \
    'google-drive', 'google-people', 'google-sheets', 'google-slides', 'google-workspace', \
    'google-workspace-search'";
const GOOGLE_PROFILES: &str = "'gmail.read', 'gmail.draft', 'gmail.archive', 'drive.read', \
    'drive.write', 'docs.read', 'docs.write', 'sheets.read', 'sheets.write', 'slides.read', \
    'slides.write', 'calendar.read', 'calendar.write', 'chat.read', 'chat.write', \
    'people.read', 'workspace-search.read', 'workspace.all'";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingKind {
    Interaction,
    Approval,
    /// A decision in a stage of a review. There are none here yet.
    ExecutionDecision,
}

impl TrainingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interaction => "interaction",
            Self::Approval => "approval",
            Self::ExecutionDecision => "execution_decision",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        [Self::Interaction, Self::Approval, Self::ExecutionDecision]
            .into_iter()
            .find(|kind| kind.as_str() == word)
    }
}

/// The decision that is made an example of.
#[derive(Debug, Clone, Copy)]
pub struct TrainingSource {
    pub company: Uuid,
    pub kind: TrainingKind,
    pub id: Uuid,
    pub issue: Uuid,
    /// The address of a repository without what may be a login.
    pub shown_address: fn(&str) -> String,
}

/// What was known then.
#[derive(Debug, Clone)]
pub struct Captured {
    pub cutoff_at: String,
    pub outcome: Option<String>,
    pub snapshot: Value,
    /// The execution workspace that something about the code is from.
    pub workspace: Option<Uuid>,
}

/// Which examples are wanted.
#[derive(Debug, Clone, Default)]
pub struct TrainingQuery {
    pub id: Option<Uuid>,
    pub project: Option<Uuid>,
    pub kind: Option<TrainingKind>,
    pub author: Option<String>,
    pub search: Option<String>,
}

/// An example, with the task it is about.
#[derive(Debug, Clone)]
pub struct TrainingExample {
    pub id: Uuid,
    pub company: Uuid,
    pub author: String,
    pub notes: String,
    /// As it is told.
    pub example: Value,
    /// See [`Captured::workspace`].
    pub workspace: Option<Uuid>,
    pub issue_title: String,
    pub issue_identifier: Option<String>,
}

fn json_in(row: &AnyRow, column: &str) -> StoreResult<Value> {
    let text = opt_text(row, column)?;
    Ok(text
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null))
}

/// Texts of a row under other names.
fn texts(row: &AnyRow, columns: &[(&str, &str)]) -> StoreResult<Map<String, Value>> {
    let mut found = Map::new();
    for (column, name) in columns {
        found.insert((*name).to_owned(), json!(opt_text(row, column)?));
    }
    Ok(found)
}

/// The connections to Google of company `?`.
fn google_connections() -> String {
    let key = |place: &str| format!("json_extract({place}, '$.sourceTemplateKey')");
    format!(
        "SELECT tc.id FROM tool_connections tc JOIN tool_applications ta \
         ON ta.id = tc.application_id AND ta.company_id = tc.company_id \
         WHERE tc.company_id = ? AND (COALESCE({}, {}, {}, json_extract(ta.metadata, '$.source')) \
           IN ({GOOGLE_APPS}) \
           OR json_extract(tc.config, '$.oauth.connectorProfile') IN ({GOOGLE_PROFILES}))",
        key("tc.config"),
        key("tc.transport_config"),
        key("ta.metadata")
    )
}

/// The runs on this task that got something from Google, themselves or in an
/// earlier run of the same session.
async fn google_runs_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: &str,
) -> StoreResult<BTreeSet<String>> {
    let used = |run: &str| {
        let called = |table: &str| {
            format!(
                "EXISTS (SELECT 1 FROM {table} u WHERE u.company_id = {run}.company_id \
                 AND u.run_id = {run}.id AND u.connection_id IN (SELECT id FROM google))"
            )
        };
        format!(
            "({} OR {} OR EXISTS (SELECT 1 \
               FROM json_each({run}.context_snapshot, '$.toolActionRequestIds') c \
               JOIN tool_action_requests q ON q.id = c.value \
               JOIN tool_invocations i ON i.id = q.invocation_id \
               WHERE i.connection_id IN (SELECT id FROM google)))",
            called("tool_invocations"),
            called("tool_call_events")
        )
    };
    let sql = format!(
        "WITH google (id) AS ({}) SELECT r.id FROM heartbeat_runs r \
         WHERE r.company_id = ? AND r.issue_id = ? AND EXISTS (SELECT 1 FROM google) \
           AND ({} OR EXISTS (SELECT 1 FROM heartbeat_runs s \
             WHERE (s.session_id_before IN (r.session_id_before, r.session_id_after) \
                 OR s.session_id_after IN (r.session_id_before, r.session_id_after) \
                 OR s.session_root = r.session_root) \
               AND s.company_id || '' = r.company_id AND s.agent_id || '' = r.agent_id AND {}))",
        google_connections(),
        used("r"),
        used("s")
    );
    let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(company.to_string())
        .bind(issue.to_owned())
        .fetch_all(&mut *conn)
        .await?;
    Ok(ids.into_iter().collect())
}

/// Whether this question asks for something to be done at Google.
async fn is_google_question(
    conn: &mut AnyConnection,
    company: Uuid,
    question: &str,
) -> StoreResult<bool> {
    let sql = format!(
        "WITH google (id) AS ({}) SELECT q.id FROM tool_action_requests q \
         JOIN tool_invocations i ON i.id = q.invocation_id \
         WHERE q.company_id = ? AND q.interaction_id = ? \
           AND i.connection_id IN (SELECT id FROM google) LIMIT 1",
        google_connections()
    );
    let found: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(company.to_string())
        .bind(question.to_owned())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

/// Of a run only that it was there.
fn run_without(run: &Value, why: &str) -> Value {
    json!({
        "id": run["id"],
        "agentId": run["agentId"],
        "status": run["status"],
        "startedAt": run["startedAt"],
        "finishedAt": run["finishedAt"],
        why: true,
    })
}

const NO_GOOGLE: &str = "googleWorkspaceContentOmitted";
const DELETED: &str = "contentDeleted";

/// Take out of a snapshot what came from Google.
fn leave_out_google(snapshot: &mut Value, runs: &BTreeSet<String>, is_question: bool) {
    for run in snapshot["runs"].as_array_mut().into_iter().flatten() {
        let is_google = run["id"].as_str().is_some_and(|id| runs.contains(id));
        if is_google && run[NO_GOOGLE] != true && run[DELETED] != true {
            *run = run_without(run, NO_GOOGLE);
        }
    }
    if is_question {
        for key in ["payload", "result"] {
            if let Some(part) = snapshot["decision"]["payload"][key].as_object_mut() {
                part.remove("toolAction");
                part.remove("detailsMarkdown");
                part.insert(NO_GOOGLE.to_owned(), json!(true));
            }
        }
    }
}

/// The first commit that is named somewhere in here.
fn commit_in(value: &Value) -> Option<String> {
    let is_commit = |text: &str| {
        (7..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    match value {
        Value::Array(all) => all.iter().find_map(commit_in),
        Value::Object(all) => {
            let names = [
                "commitSha",
                "commitSHA",
                "gitCommitSha",
                "headSha",
                "commit",
            ];
            let mut own = names.iter().filter_map(|name| all.get(*name)?.as_str());
            own.find(|text| is_commit(text))
                .map(str::to_owned)
                .or_else(|| all.values().find_map(commit_in))
        }
        _ => None,
    }
}

/// A decision before the rest is known.
struct Decided {
    cutoff_at: String,
    outcome: Option<String>,
    payload: Value,
    actor: Value,
    run: Option<String>,
}

async fn decision_on(
    conn: &mut AnyConnection,
    source: TrainingSource,
    stamp: &str,
) -> StoreResult<Decided> {
    let missing = || StoreError::NotFound(format!("decision {}", source.id));
    let binds = [source.company, source.issue, source.id].map(|id| id.to_string());
    let sql = match source.kind {
        TrainingKind::Interaction => {
            "SELECT kind, title, summary, payload, result, status, resolved_at, \
             resolved_by_user_id, resolved_by_agent_id, created_by_user_id, \
             created_by_agent_id, source_run_id FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND id = ?"
        }
        TrainingKind::Approval => {
            "SELECT a.type, a.payload, a.status, a.decision_note, a.decided_at, \
             a.decided_by_user_id, a.requested_by_user_id, a.requested_by_agent_id \
             FROM approvals a WHERE a.company_id = ? AND EXISTS (SELECT 1 FROM issue_approvals l \
               WHERE l.issue_id = ? AND l.approval_id = a.id AND l.company_id = a.company_id) \
             AND a.id = ?"
        }
        TrainingKind::ExecutionDecision => return Err(missing()),
    };
    let mut query = sqlx::query(sql);
    for bind in binds {
        query = query.bind(bind);
    }
    let row = query.fetch_optional(&mut *conn).await?;
    let row = row.ok_or_else(missing)?;
    let status = text(&row, "status")?;
    let is_question = source.kind == TrainingKind::Interaction;
    let when = if is_question {
        "resolved_at"
    } else {
        "decided_at"
    };
    let when = opt_text(&row, when)?.filter(|_| status != "pending");
    let is_over = when.is_some();
    let (payload, actor, run) = if is_question {
        let mut payload = texts(
            &row,
            &[("kind", "kind"), ("title", "title"), ("summary", "summary")],
        )?;
        payload.insert("payload".to_owned(), json_in(&row, "payload")?);
        let result = json_in(&row, "result")?;
        let result = if is_over { result } else { Value::Null };
        payload.insert("result".to_owned(), result);
        let actor: [(&str, &str); 2] = if is_over {
            [
                ("resolved_by_user_id", "userId"),
                ("resolved_by_agent_id", "agentId"),
            ]
        } else {
            [
                ("created_by_user_id", "userId"),
                ("created_by_agent_id", "agentId"),
            ]
        };
        (
            payload,
            texts(&row, &actor)?,
            opt_text(&row, "source_run_id")?,
        )
    } else {
        let mut payload = texts(&row, &[("type", "type")])?;
        payload.insert("payload".to_owned(), json_in(&row, "payload")?);
        let note = opt_text(&row, "decision_note")?.filter(|_| is_over);
        payload.insert("decisionNote".to_owned(), json!(note));
        let actor = if is_over {
            texts(&row, &[("decided_by_user_id", "userId")])?
        } else {
            let asked = [
                ("requested_by_user_id", "userId"),
                ("requested_by_agent_id", "agentId"),
            ];
            texts(&row, &asked)?
        };
        (payload, actor, None)
    };
    Ok(Decided {
        cutoff_at: when.unwrap_or_else(|| stamp.to_owned()),
        outcome: is_over.then_some(status),
        payload: Value::Object(payload),
        actor: Value::Object(actor),
        run,
    })
}

/// The comments up to then. Of deleted ones only that they were there.
async fn comments_on(
    conn: &mut AnyConnection,
    source: TrainingSource,
    until: &str,
) -> StoreResult<Vec<Value>> {
    let rows = sqlx::query(
        "SELECT id, author_type, author_agent_id, author_user_id, created_by_run_id, body, \
         presentation, metadata, source_trust, deleted_at, created_at, updated_at \
         FROM issue_comments \
         WHERE company_id = ? AND issue_id = ? AND created_at <= ? ORDER BY created_at, id",
    )
    .bind(source.company.to_string())
    .bind(source.issue.to_string())
    .bind(until.to_owned())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let id = text(row, "id")?;
            if let Some(when) = opt_text(row, "deleted_at")? {
                return Ok(deleted_comment(&id, source.issue, &when));
            }
            let mut comment = texts(
                row,
                &[
                    ("id", "id"),
                    ("author_type", "authorType"),
                    ("author_agent_id", "authorAgentId"),
                    ("author_user_id", "authorUserId"),
                    ("created_by_run_id", "createdByRunId"),
                    ("body", "body"),
                    ("deleted_at", "deletedAt"),
                    ("created_at", "createdAt"),
                    ("updated_at", "updatedAt"),
                ],
            )?;
            comment.insert("issueId".to_owned(), json!(source.issue));
            for (column, key) in [
                ("presentation", "presentation"),
                ("metadata", "metadata"),
                ("source_trust", "sourceTrust"),
            ] {
                comment.insert(key.to_owned(), json_in(row, column)?);
            }
            Ok(Value::Object(comment))
        })
        .collect()
}

fn deleted_comment(id: &str, issue: impl serde::Serialize, when: &str) -> Value {
    json!({
        "id": id,
        "issueId": issue,
        "body": "",
        "presentation": null,
        "metadata": null,
        "deletedAt": when,
        "retentionRedaction": { "reason": "source_comment_deleted", "policy": RETENTION },
    })
}

/// The runs on the task that were over then, with the commit each one names.
async fn runs_on(
    conn: &mut AnyConnection,
    source: TrainingSource,
    until: &str,
) -> StoreResult<Vec<(Value, Option<String>)>> {
    let rows = sqlx::query(
        "SELECT id, agent_id, invocation_source, trigger_detail, status, started_at, finished_at, \
         error, error_code, CAST(exit_code AS TEXT) AS exit_code, responsible_user_id, \
         usage_json, result_json, context_snapshot, created_at, \
         updated_at FROM heartbeat_runs WHERE company_id = ? AND issue_id = ? \
           AND started_at IS NOT NULL AND started_at <= ? AND updated_at <= ? \
         ORDER BY started_at, id",
    )
    .bind(source.company.to_string())
    .bind(source.issue.to_string())
    .bind(until.to_owned())
    .bind(until.to_owned())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let mut run = texts(
                row,
                &[
                    ("id", "id"),
                    ("agent_id", "agentId"),
                    ("invocation_source", "invocationSource"),
                    ("trigger_detail", "triggerDetail"),
                    ("status", "status"),
                    ("started_at", "startedAt"),
                    ("finished_at", "finishedAt"),
                    ("error_code", "errorCode"),
                    ("responsible_user_id", "responsibleUserId"),
                    ("created_at", "createdAt"),
                    ("updated_at", "updatedAt"),
                ],
            )?;
            let code = opt_text(row, "exit_code")?.and_then(|code| code.parse::<i64>().ok());
            run.insert("exitCode".to_owned(), json!(code));
            // It leaves the house, so what looks like a key is left out.
            let error = opt_text(row, "error")?;
            run.insert("error".to_owned(), json!(error.as_deref().map(redact_text)));
            run.insert("usageJson".to_owned(), json_in(row, "usage_json")?);
            let mut result = json_in(row, "result_json")?;
            if let Some(result) = result.as_object_mut() {
                // With these the session could be gone on with.
                result.remove("sessionId");
                result.remove("session_id");
            }
            run.insert("resultJson".to_owned(), redact_value(&result));
            let commit = commit_in(&json_in(row, "context_snapshot")?);
            Ok((Value::Object(run), commit))
        })
        .collect()
}

/// The code that was worked on.
#[derive(Default)]
struct Code {
    address: Option<String>,
    branch: Option<String>,
    /// One that somebody named.
    commit: Option<String>,
    workspace: Option<Uuid>,
}

async fn code_on(
    conn: &mut AnyConnection,
    source: TrainingSource,
    project: Option<Uuid>,
    until: &str,
) -> StoreResult<Code> {
    let own = sqlx::query(
        "SELECT id, repo_url, COALESCE(branch_name, base_ref) AS ref, metadata_json AS metadata \
         FROM execution_workspaces WHERE company_id = ? AND source_issue_id = ? \
           AND opened_at <= ? AND last_used_at <= ? AND updated_at <= ? \
         ORDER BY last_used_at DESC, id DESC LIMIT 1",
    )
    .bind(source.company.to_string())
    .bind(source.issue.to_string())
    .bind(until.to_owned())
    .bind(until.to_owned())
    .bind(until.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    let shared = match project {
        Some(project) => {
            sqlx::query(
                "SELECT repo_url, COALESCE(repo_ref, default_ref) AS ref, metadata \
                 FROM project_workspaces WHERE company_id = ? AND project_id = ? \
                   AND created_at <= ? AND updated_at <= ? \
                 ORDER BY is_primary DESC, updated_at DESC, id LIMIT 1",
            )
            .bind(source.company.to_string())
            .bind(project.to_string())
            .bind(until.to_owned())
            .bind(until.to_owned())
            .fetch_optional(&mut *conn)
            .await?
        }
        None => None,
    };
    let mut code = Code::default();
    if let Some(own) = &own {
        code.workspace = Some(super::parse_uuid("id", &text(own, "id")?)?);
    }
    for row in [own, shared].iter().flatten() {
        code.address = code.address.or(opt_text(row, "repo_url")?);
        code.branch = code.branch.or(opt_text(row, "ref")?);
        code.commit = code.commit.or(commit_in(&json_in(row, "metadata")?));
    }
    code.address = code.address.map(|address| (source.shown_address)(&address));
    Ok(code)
}

async fn capture_on(conn: &mut AnyConnection, source: TrainingSource) -> StoreResult<Captured> {
    let issue = Store::get_issue_on(&mut *conn, source.issue).await?;
    if issue.company_id != source.company {
        return Err(StoreError::NotFound(format!("issue {}", source.issue)));
    }
    let stamp = fmt_time(now());
    let decided = decision_on(conn, source, &stamp).await?;
    let until = decided.cutoff_at;
    let comments = comments_on(conn, source, &until).await?;
    let runs = runs_on(conn, source, &until).await?;
    let code = code_on(conn, source, issue.project_id, &until).await?;

    let exact = decided.run.and_then(|id| {
        let run = runs.iter().find(|(run, _)| run["id"] == json!(id));
        run?.1.clone()
    });
    let nearest = runs.iter().rev().find_map(|(_, commit)| commit.clone());
    let (commit, how) = match (exact, nearest, code.commit) {
        (Some(commit), _, _) => (Some(commit), "exact"),
        (_, Some(commit), _) => (Some(commit), "nearest_run"),
        (_, _, Some(commit)) => (Some(commit), "workspace"),
        _ => (None, "none"),
    };
    let issue = serde_json::to_value(&issue)
        .map_err(|err| StoreError::InvalidJson("issue".to_owned(), err.to_string()))?;
    let last = comments.last().map(|comment| comment["id"].clone());
    let count = comments.len();
    let runs: Vec<_> = runs.into_iter().map(|(run, _)| run).collect();
    let mut snapshot = json!({
        "version": 1,
        "retention": {
            "policy": RETENTION,
            "commentDeletion": "redact",
            "issueDeletion": "cascade",
        },
        "capturedAt": stamp,
        "cutoff": { "at": until, "lastCommentId": last, "commentCount": count },
        "issue": issue,
        "comments": comments,
        "runs": runs,
        "decision": {
            "kind": source.kind.as_str(),
            "payload": decided.payload,
            "actor": decided.actor,
            "outcome": decided.outcome,
        },
        "code": {
            "repoUrl": code.address,
            "ref": code.branch,
            "commitSha": commit,
            "resolution": how,
        },
    });
    let google = google_runs_on(conn, source.company, &source.issue.to_string()).await?;
    let is_question = source.kind == TrainingKind::Interaction
        && is_google_question(conn, source.company, &source.id.to_string()).await?;
    leave_out_google(&mut snapshot, &google, is_question);
    Ok(Captured {
        cutoff_at: until,
        outcome: decided.outcome,
        snapshot,
        workspace: code.workspace,
    })
}

/// Take a deleted comment out of the examples of its task. For the statement
/// that deletes it, in the same transaction.
pub(crate) async fn forget_comment_on(
    conn: &mut AnyConnection,
    company: &str,
    comment: &str,
    when: &str,
) -> StoreResult<()> {
    let rows = sqlx::query(
        "SELECT t.id, t.issue_id, t.snapshot FROM decision_training_examples t \
         JOIN issue_comments c ON c.issue_id = t.issue_id AND c.company_id = t.company_id \
         WHERE t.company_id = ? AND c.id = ?",
    )
    .bind(company.to_owned())
    .bind(comment.to_owned())
    .fetch_all(&mut *conn)
    .await?;
    for row in &rows {
        let issue = text(row, "issue_id")?;
        let gone = deleted_comment(comment, &issue, when);
        replace_on(conn, row, "comments", comment, "retentionRedaction", &gone).await?;
    }
    Ok(())
}

/// Put `new` where the entry with this id is in a list of a snapshot, unless
/// that was done before, which `done` says.
async fn replace_on(
    conn: &mut AnyConnection,
    row: &AnyRow,
    list: &str,
    id: &str,
    done: &str,
    new: &Value,
) -> StoreResult<bool> {
    let mut snapshot = json_in(row, "snapshot")?;
    let entries = snapshot[list].as_array_mut();
    let entry = entries.and_then(|entries| {
        entries
            .iter_mut()
            .find(|entry| entry["id"] == json!(id) && entry.get(done).is_none())
    });
    let Some(entry) = entry else {
        return Ok(false);
    };
    *entry = new.clone();
    save_snapshot_on(conn, row, &snapshot).await?;
    Ok(true)
}

const EXAMPLE: &str = "SELECT t.id, t.company_id, t.source_kind, t.source_id, t.issue_id, \
    t.cutoff_at, t.notes, t.notes_history, t.decision_outcome, t.retention_policy, t.snapshot, \
    t.created_by_user_id, t.created_at, t.updated_at, t.execution_workspace_id, \
    i.title AS issue_title, \
    i.identifier AS issue_identifier FROM decision_training_examples t \
    JOIN issues i ON i.id = t.issue_id AND i.company_id = t.company_id";

fn example_from(row: &AnyRow) -> StoreResult<TrainingExample> {
    let mut example = texts(
        row,
        &[
            ("id", "id"),
            ("company_id", "companyId"),
            ("source_kind", "sourceKind"),
            ("source_id", "sourceId"),
            ("issue_id", "issueId"),
            ("cutoff_at", "cutoffAt"),
            ("notes", "notes"),
            ("decision_outcome", "decisionOutcome"),
            ("retention_policy", "retentionPolicy"),
            ("created_by_user_id", "createdByUserId"),
            ("created_at", "createdAt"),
            ("updated_at", "updatedAt"),
        ],
    )?;
    example.insert("notesHistory".to_owned(), json_in(row, "notes_history")?);
    example.insert("snapshot".to_owned(), json_in(row, "snapshot")?);
    let id = |column: &str| -> StoreResult<Uuid> {
        let text = text(row, column)?;
        super::parse_uuid(column, &text)
    };
    Ok(TrainingExample {
        id: id("id")?,
        company: id("company_id")?,
        author: text(row, "created_by_user_id")?,
        notes: text(row, "notes")?,
        example: Value::Object(example),
        workspace: opt_text(row, "execution_workspace_id")?
            .map(|id| super::parse_uuid("execution_workspace_id", &id))
            .transpose()?,
        issue_title: text(row, "issue_title")?,
        issue_identifier: opt_text(row, "issue_identifier")?,
    })
}

impl Store {
    /// What an example of this would hold, without keeping it.
    pub async fn preview_training(&self, source: TrainingSource) -> StoreResult<Captured> {
        let mut conn = self.pool.acquire().await?;
        capture_on(&mut conn, source).await
    }

    /// Make an example. Everybody can make one of the same decision.
    pub async fn create_training(
        &self,
        source: TrainingSource,
        notes: &str,
        person: &str,
    ) -> StoreResult<Uuid> {
        // Nothing can be deleted between copying and saving the copy.
        let mut tx = self.begin_write().await?;
        let captured = capture_on(&mut tx, source).await?;
        let (id, stamp) = (new_id(), fmt_time(now()));
        let made = sqlx::query(
            "INSERT INTO decision_training_examples (id, company_id, source_kind, source_id, \
             issue_id, cutoff_at, notes, decision_outcome, retention_policy, snapshot, \
             created_by_user_id, created_at, updated_at, execution_workspace_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (source_kind, source_id, created_by_user_id) DO NOTHING",
        )
        .bind(id.to_string())
        .bind(source.company.to_string())
        .bind(source.kind.as_str())
        .bind(source.id.to_string())
        .bind(source.issue.to_string())
        .bind(captured.cutoff_at)
        .bind(notes.to_owned())
        .bind(captured.outcome)
        .bind(RETENTION)
        .bind(captured.snapshot.to_string())
        .bind(person.to_owned())
        .bind(stamp.clone())
        .bind(stamp)
        .bind(captured.workspace.map(|id| id.to_string()))
        .execute(&mut *tx)
        .await?;
        if made.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "This decision is already trained by this user".to_owned(),
            ));
        }
        tx.commit().await?;
        Ok(id)
    }

    /// The examples of a company whose task, and whose approval, the reader
    /// may read now, the newest first.
    pub async fn training_examples(
        &self,
        company: Uuid,
        scope: &ReadScope,
        wanted: &TrainingQuery,
    ) -> StoreResult<Vec<TrainingExample>> {
        let readable = issue_read_condition("i", scope);
        let approval = approval_read_condition("a", scope);
        let mut sql = format!(
            "{EXAMPLE} WHERE t.company_id = ? AND {} AND (t.source_kind <> 'approval' \
             OR EXISTS (SELECT 1 FROM approvals a WHERE a.id = t.source_id \
               AND a.company_id = t.company_id AND {}))",
            readable.sql, approval.sql
        );
        let mut binds = vec![company.to_string()];
        binds.extend(readable.binds);
        binds.extend(approval.binds);
        let equals = [
            ("t.id", wanted.id.map(|id| id.to_string())),
            ("i.project_id", wanted.project.map(|id| id.to_string())),
            (
                "t.source_kind",
                wanted.kind.map(|kind| kind.as_str().to_owned()),
            ),
            ("t.created_by_user_id", wanted.author.clone()),
        ];
        for (column, value) in equals {
            if let Some(value) = value {
                sql.push_str(&format!(" AND {column} = ?"));
                binds.push(value);
            }
        }
        if let Some(search) = &wanted.search {
            sql.push_str(
                " AND (LOWER(t.notes) LIKE ? ESCAPE '\\' OR LOWER(i.title) LIKE ? ESCAPE '\\' \
                 OR LOWER(i.identifier) LIKE ? ESCAPE '\\')",
            );
            let like = format!("%{}%", like_escape(&search.to_ascii_lowercase()));
            binds.extend([like.clone(), like.clone(), like]);
        }
        sql.push_str(" ORDER BY t.created_at DESC, t.id DESC");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind(bind);
        }
        let mut conn = self.pool.acquire().await?;
        let rows = query.fetch_all(&mut *conn).await?;
        let mut found = rows
            .iter()
            .map(example_from)
            .collect::<StoreResult<Vec<_>>>()?;

        // Something can turn out to be from Google after it was copied.
        let mut google: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for one in &mut found {
            let word = |key: &str| one.example[key].as_str().unwrap_or_default().to_owned();
            let (issue, source) = (word("issueId"), word("sourceId"));
            let is_question = one.example["sourceKind"] == TrainingKind::Interaction.as_str()
                && is_google_question(&mut conn, company, &source).await?;
            let runs = match google.get(&issue) {
                Some(runs) => runs.clone(),
                None => google_runs_on(&mut conn, company, &issue).await?,
            };
            leave_out_google(&mut one.example["snapshot"], &runs, is_question);
            google.insert(issue, runs);
        }
        Ok(found)
    }

    /// Of which company and task an example is, and who made it.
    pub async fn training_author(&self, id: Uuid) -> StoreResult<Option<(Uuid, Uuid, String)>> {
        let row = sqlx::query(
            "SELECT company_id, issue_id, created_by_user_id FROM decision_training_examples \
             WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            let company = super::parse_uuid("company_id", &text(&row, "company_id")?)?;
            let issue = super::parse_uuid("issue_id", &text(&row, "issue_id")?)?;
            Ok((company, issue, text(&row, "created_by_user_id")?))
        })
        .transpose()
    }

    /// Write other notes, and keep the ones before. Says whether they were
    /// others.
    pub async fn note_training(&self, id: Uuid, person: &str, notes: &str) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let row =
            sqlx::query("SELECT notes, notes_history FROM decision_training_examples WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| StoreError::NotFound(format!("example {id}")))?;
        let before = text(&row, "notes")?;
        if before == notes {
            return Ok(false);
        }
        let stamp = fmt_time(now());
        let mut history = json_in(&row, "notes_history")?
            .as_array()
            .cloned()
            .unwrap_or_default();
        history.push(json!({ "author": person, "at": stamp, "body": before }));
        sqlx::query(
            "UPDATE decision_training_examples SET notes = ?, notes_history = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(notes.to_owned())
        .bind(Value::Array(history).to_string())
        .bind(stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Delete an example. Says whether it was there.
    pub async fn delete_training(&self, id: Uuid) -> StoreResult<bool> {
        let gone = sqlx::query("DELETE FROM decision_training_examples WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(gone.rows_affected() > 0)
    }

    /// The examples that this person made of these sources, by source.
    pub async fn trained_by(
        &self,
        company: Uuid,
        person: &str,
        sources: &[String],
    ) -> StoreResult<BTreeMap<String, String>> {
        if sources.is_empty() {
            return Ok(BTreeMap::new());
        }
        let marks = vec!["?"; sources.len()].join(", ");
        let sql = format!(
            "SELECT source_id, id FROM decision_training_examples WHERE company_id = ? \
             AND created_by_user_id = ? AND source_kind IN ('interaction', 'approval') \
             AND source_id IN ({marks})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(person.to_owned());
        for source in sources {
            query = query.bind(source.clone());
        }
        let rows = query.fetch_all(&self.pool).await?;
        rows.iter()
            .map(|row| Ok((row.try_get("source_id")?, row.try_get("id")?)))
            .collect()
    }
}

/// Take what a run did out of the examples, in the same transaction that takes
/// it out of the run. Says whether it was in one.
pub(crate) async fn forget_run_on(
    conn: &mut AnyConnection,
    company: Uuid,
    run: &str,
) -> StoreResult<bool> {
    let rows = sqlx::query(
        "SELECT t.id, t.snapshot, r.agent_id, r.status, r.started_at, r.finished_at \
         FROM decision_training_examples t \
         JOIN heartbeat_runs r ON r.issue_id = t.issue_id AND r.company_id = t.company_id \
         WHERE t.company_id = ? AND r.id = ?",
    )
    .bind(company.to_string())
    .bind(run.to_owned())
    .fetch_all(&mut *conn)
    .await?;
    let mut is_changed = false;
    for row in &rows {
        let mut known = texts(
            row,
            &[
                ("agent_id", "agentId"),
                ("status", "status"),
                ("started_at", "startedAt"),
                ("finished_at", "finishedAt"),
            ],
        )?;
        known.insert("id".to_owned(), json!(run));
        let gone = run_without(&Value::Object(known), DELETED);
        is_changed |= replace_on(conn, row, "runs", run, DELETED, &gone).await?;
    }
    Ok(is_changed)
}

/// Whether an example still has what a run did.
pub(crate) async fn run_remains_on(
    conn: &mut AnyConnection,
    company: Uuid,
    run: &str,
) -> StoreResult<bool> {
    let sql = format!(
        "SELECT t.id FROM heartbeat_runs r JOIN decision_training_examples t \
           ON t.issue_id = r.issue_id AND t.company_id = r.company_id \
         WHERE r.company_id = ? AND r.id = ? AND EXISTS (SELECT 1 \
           FROM json_each(t.snapshot, '$.runs') c WHERE json_extract(c.value, '$.id') = r.id \
             AND json_extract(c.value, '$.{DELETED}') IS NULL) LIMIT 1"
    );
    let found: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(run.to_owned())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(found.is_some())
}

/// Take what a tool was asked for and what it answered out of the examples of
/// a question. `clean` does it to its payload and its result, and says whether
/// there was something.
pub(crate) async fn forget_question_on(
    conn: &mut AnyConnection,
    company: Uuid,
    question: &str,
    clean: fn(&mut Value, &mut Value) -> bool,
) -> StoreResult<()> {
    let rows = sqlx::query(
        "SELECT id, snapshot FROM decision_training_examples \
         WHERE source_kind = 'interaction' AND source_id = ? AND company_id = ?",
    )
    .bind(question.to_owned())
    .bind(company.to_string())
    .fetch_all(&mut *conn)
    .await?;
    for row in &rows {
        let mut snapshot = json_in(row, "snapshot")?;
        let decided = &mut snapshot["decision"]["payload"];
        let (mut payload, mut result) = (decided["payload"].take(), decided["result"].take());
        let is_changed = clean(&mut payload, &mut result);
        decided["payload"] = payload;
        decided["result"] = result;
        if is_changed {
            save_snapshot_on(conn, row, &snapshot).await?;
        }
    }
    Ok(())
}

async fn save_snapshot_on(
    conn: &mut AnyConnection,
    row: &AnyRow,
    snapshot: &Value,
) -> StoreResult<()> {
    sqlx::query("UPDATE decision_training_examples SET snapshot = ?, updated_at = ? WHERE id = ?")
        .bind(snapshot.to_string())
        .bind(fmt_time(now()))
        .bind(text(row, "id")?)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commit_is_found_wherever_it_is_named() {
        let named = json!({ "a": [{ "commit": "main" }, { "git": { "headSha": "abc1234" } }] });
        assert_eq!(commit_in(&named).as_deref(), Some("abc1234"));
        assert_eq!(commit_in(&json!({ "commit": "zzzzzzz" })), None);
    }
}
