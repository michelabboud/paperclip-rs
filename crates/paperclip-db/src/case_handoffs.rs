//! Giving a case with its task to the next agent, or closing it (P94; TS
//! `services/case-handoffs.ts` and `heartbeat/case-handoff-lifecycle.ts`).
//!
//! Each handoff is saved before anything else happens. That record says what
//! is still to be done, also after a restart.

use std::collections::{BTreeSet, HashMap};

use paperclip_domain::now;
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::issue_privacy::share_with_assignee_on;
use super::resource_visibility::{
    ReadScope, case_read_condition, issue_read_condition, private_project, retain_case_sources_on,
};
use super::{
    IssueCreator, NewComment, NewIssue, Store, StoreError, StoreResult, fmt_time, int, json_text,
    new_id, opt_int, opt_text, opt_uuid, text,
};

/// The document of a task that says how its case is worked on.
pub const WORKFLOW: &str = "workflow";
/// Whether a task `i` is on its way to another agent. A newer decision on the
/// task ends that at once, also before somebody looks at the handoff.
pub(super) const ON_ITS_WAY: &str = "EXISTS (SELECT 1 FROM case_handoffs h \
     WHERE h.issue_id = i.id AND ((h.state = 'awaiting_release' \
         AND h.expected_issue_status_version = i.status_version) \
       OR (h.state = 'pending_dispatch' \
         AND h.applied_issue_status_version = i.status_version)))";
const OPEN: &str = "('awaiting_release', 'pending_dispatch', 'awaiting_completion')";
const OVER: &str = "('succeeded', 'failed', 'timed_out', 'cancelled', 'interrupted')";
/// So long one server looks after a handoff before another one may.
const LEASE: Duration = Duration::seconds(60);
/// The wait after a look that failed doubles up to the longest one.
const FIRST_WAIT: Duration = Duration::seconds(5);
const LONGEST_WAIT: Duration = Duration::seconds(60);
const LONGEST_ERROR: usize = 2000;
/// What is said of one that waits for the end of a run.
pub const STILL_RUNS: &str = "awaiting_source_release";

/// Why something is refused.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0} not found")]
    Missing(&'static str),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error("{0}")]
    Forbidden(&'static str),
}

impl From<sqlx::Error> for Refused {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

type Done<T> = Result<T, Refused>;

const OVERTAKEN: &str = "Handoff was superseded by a newer task or case decision";
const CASE_CHANGED: &str = "Case routing changed; reload before handing off";
const TASK_CHANGED: &str = "Task changed; reload before handing off";
const OTHER_CONTENT: &str = "Idempotency key was used for a different handoff";

/// Who hands over.
#[derive(Debug, Clone)]
pub struct HandoffActor {
    /// `agent` or `user`.
    pub kind: &'static str,
    pub id: String,
    pub by: IssueCreator,
    /// With what they came, to be asked again when it is done later.
    pub came_with: String,
}

#[derive(Debug)]
pub enum CaseOf<'a> {
    /// One that is there, and how often it was handed over.
    There(Uuid, i64),
    /// One to make, with `caseType`, `title`, `summary` and `fields`.
    New(&'a Value),
}

pub enum TaskOf<'a> {
    /// One that is there, how often its status or assignee changed, and what
    /// is to be written there.
    There(Uuid, i64, &'a [NewDocument]),
    New(Box<NewIssue>, &'a [NewDocument]),
}

#[derive(Debug, Clone)]
pub struct NewDocument {
    pub key: String,
    pub title: String,
    pub body: String,
}

pub struct NewHandoff<'a> {
    pub company: Uuid,
    pub key: &'a str,
    pub fingerprint: &'a str,
    pub actor: &'a HandoffActor,
    pub case: CaseOf<'a>,
    pub task: TaskOf<'a>,
    /// None to close the case.
    pub to: Option<Uuid>,
    pub phase: &'a str,
    pub instructions: &'a str,
    /// Take this workflow from now on, or none. Else it stays.
    pub workflow: Option<Option<Uuid>>,
}

#[derive(Debug, Clone)]
pub struct Handoff {
    pub id: Uuid,
    pub company: Uuid,
    pub case: Uuid,
    pub task: Uuid,
    pub version: i64,
    pub from: Option<Uuid>,
    pub to: Option<Uuid>,
    pub phase: String,
    pub actor_kind: String,
    pub actor_id: String,
    pub on_behalf_of: Option<String>,
    pub came_with: String,
    pub actor_run: Option<Uuid>,
    /// The run that has to end before the task is given over.
    pub source_run: Option<Uuid>,
    pub comment: Option<String>,
    pub state: String,
    pub fingerprint: String,
    pub created_at: String,
    /// As it is shown.
    pub shown: Value,
    responsible: Option<String>,
    expected: i64,
    applied: Option<i64>,
    transition: Value,
    prompt: Option<String>,
    base: Option<String>,
}

const COLUMNS: &str = "id, company_id, case_id, issue_id, version, from_agent_id, \
     destination_kind, to_agent_id, phase, instructions, comment_id, actor_type, actor_id, \
     on_behalf_of_user_id, came_with, actor_run_id, source_run_id, responsible_user_id, \
     expected_issue_status_version, applied_issue_status_version, workflow_transition, \
     workflow_prompt, base_workflow_revision_id, idempotency_key, input_fingerprint, state, \
     attempt_count, next_attempt_at, lease_expires_at, last_error_code, last_error, created_at, \
     assignment_applied_at, delivered_at, completed_at, cancelled_at, updated_at";

impl Handoff {
    fn from_row(row: &AnyRow) -> StoreResult<Self> {
        let uuid = |column: &str| {
            opt_uuid(row, column)?
                .ok_or_else(|| StoreError::InvalidData(column.to_owned(), "missing".to_owned()))
        };
        let transition = json_text(row, "workflow_transition")?;
        let mut shown = json!({
            "version": int(row, "version")?,
            "expectedIssueStatusVersion": int(row, "expected_issue_status_version")?,
            "appliedIssueStatusVersion": opt_int(row, "applied_issue_status_version")?,
            "attemptCount": int(row, "attempt_count")?,
            "workflowTransition": transition,
        });
        for (name, column) in [
            ("id", "id"),
            ("companyId", "company_id"),
            ("caseId", "case_id"),
            ("issueId", "issue_id"),
            ("fromAgentId", "from_agent_id"),
            ("destinationKind", "destination_kind"),
            ("toAgentId", "to_agent_id"),
            ("phase", "phase"),
            ("instructions", "instructions"),
            ("commentId", "comment_id"),
            ("actorType", "actor_type"),
            ("actorId", "actor_id"),
            ("sourceRunId", "source_run_id"),
            ("responsibleUserId", "responsible_user_id"),
            ("idempotencyKey", "idempotency_key"),
            ("state", "state"),
            ("nextAttemptAt", "next_attempt_at"),
            ("leaseExpiresAt", "lease_expires_at"),
            ("lastErrorCode", "last_error_code"),
            ("lastError", "last_error"),
            ("createdAt", "created_at"),
            ("assignmentAppliedAt", "assignment_applied_at"),
            ("deliveredAt", "delivered_at"),
            ("completedAt", "completed_at"),
            ("cancelledAt", "cancelled_at"),
            ("updatedAt", "updated_at"),
        ] {
            shown[name] = json!(opt_text(row, column)?);
        }
        Ok(Self {
            id: uuid("id")?,
            company: uuid("company_id")?,
            case: uuid("case_id")?,
            task: uuid("issue_id")?,
            version: int(row, "version")?,
            from: opt_uuid(row, "from_agent_id")?,
            to: opt_uuid(row, "to_agent_id")?,
            phase: text(row, "phase")?,
            actor_kind: text(row, "actor_type")?,
            actor_id: text(row, "actor_id")?,
            on_behalf_of: opt_text(row, "on_behalf_of_user_id")?,
            came_with: text(row, "came_with")?,
            actor_run: opt_uuid(row, "actor_run_id")?,
            source_run: opt_uuid(row, "source_run_id")?,
            comment: opt_text(row, "comment_id")?,
            state: text(row, "state")?,
            fingerprint: text(row, "input_fingerprint")?,
            created_at: text(row, "created_at")?,
            shown,
            responsible: opt_text(row, "responsible_user_id")?,
            expected: int(row, "expected_issue_status_version")?,
            applied: opt_int(row, "applied_issue_status_version")?,
            transition,
            prompt: opt_text(row, "workflow_prompt")?,
            base: opt_text(row, "base_workflow_revision_id")?,
        })
    }

    /// Under which its new agent is woken, once.
    pub fn wake_key(&self) -> String {
        format!("case-handoff:{}", self.id)
    }

    pub fn is_open(&self) -> bool {
        [
            "awaiting_release",
            "pending_dispatch",
            "awaiting_completion",
        ]
        .contains(&self.state.as_str())
    }

    fn by(&self) -> IssueCreator {
        let agent = (self.actor_kind == "agent").then(|| self.actor_id.parse().ok());
        IssueCreator {
            user_id: (self.actor_kind == "user").then(|| self.actor_id.clone()),
            agent_id: agent.flatten(),
            run_id: self.actor_run,
            ..IssueCreator::default()
        }
    }

    /// What it was when somebody asked is no more.
    fn is_overtaken(&self, case: &CaseRow, task: &TaskRow) -> bool {
        let (holder, version) = match (self.state.as_str(), self.applied) {
            ("pending_dispatch", Some(applied)) => (self.to, Some(applied)),
            ("awaiting_release", _) => (self.from, Some(self.expected)),
            // Its status changes until it is done.
            _ => (self.from, None),
        };
        case.task != Some(self.task)
            || case.version != self.version
            || version.is_some_and(|version| version != task.version)
            || task.agent != holder
            || task.user.is_some()
            || task.responsible != self.responsible
            || (self.to.is_some() && !task.is_begun_or_waits())
            || (self.to.is_none() && (case.status == "cancelled" || task.status == "cancelled"))
    }
}

/// What a look at an open handoff finds.
#[derive(Debug)]
pub enum Look {
    /// Another server looks after it, or it is over.
    Nothing,
    /// This run still works on the task.
    Waits(Handoff, Uuid),
    /// The task can be given over, or the case closed, if whoever asked still
    /// may.
    Ready(Handoff),
    /// The task has a new agent, which is to be woken.
    Wakes(Handoff),
}

struct CaseRow {
    id: Uuid,
    task: Option<Uuid>,
    phase: Option<String>,
    workflow: Option<Uuid>,
    version: i64,
    status: String,
}

struct TaskRow {
    status: String,
    version: i64,
    agent: Option<Uuid>,
    user: Option<String>,
    responsible: Option<String>,
    project: Option<Uuid>,
    is_private: bool,
    is_usual: bool,
    /// A run that works on it, or whose program is still ending.
    running: Option<Uuid>,
    waits_for_others: bool,
}

impl TaskRow {
    fn is_begun_or_waits(&self) -> bool {
        ["todo", "in_progress"].contains(&self.status.as_str())
    }

    fn can_be_given(&self) -> Done<()> {
        if !self.is_usual {
            return Err(Refused::Invalid(
                "Case handoffs require an ordinary work task",
            ));
        }
        if !self.is_begun_or_waits() {
            return Err(Refused::Invalid(
                "Resolve task mode, blockers, or review before handing off",
            ));
        }
        if self.waits_for_others {
            return Err(Refused::Invalid(
                "Resolve task dependencies before handing off",
            ));
        }
        Ok(())
    }
}

async fn case_on(conn: &mut AnyConnection, company: Uuid, id: Uuid) -> StoreResult<CaseRow> {
    let row = sqlx::query(
        "SELECT id, work_issue_id, phase, workflow_id, handoff_version, status \
         FROM cases WHERE company_id = ? AND id = ?",
    )
    .bind(company.to_string())
    .bind(id.to_string())
    .fetch_optional(conn)
    .await?
    .ok_or_else(|| StoreError::NotFound(format!("case {id}")))?;
    Ok(CaseRow {
        id,
        task: opt_uuid(&row, "work_issue_id")?,
        phase: opt_text(&row, "phase")?,
        workflow: opt_uuid(&row, "workflow_id")?,
        version: int(&row, "handoff_version")?,
        status: text(&row, "status")?,
    })
}

async fn task_on(conn: &mut AnyConnection, company: Uuid, id: Uuid) -> StoreResult<TaskRow> {
    let sql = format!(
        "SELECT i.status, i.status_version, i.assignee_agent_id, i.assignee_user_id, \
           i.responsible_user_id, i.project_id, i.visibility, \
           CASE WHEN i.work_mode = 'standard' AND i.hidden_at IS NULL \
             AND i.conversation_agent_id IS NULL AND i.scope <> 'channel' THEN 1 ELSE 0 END \
             AS is_usual, \
           (SELECT MIN(r.id) FROM heartbeat_runs r WHERE r.company_id = i.company_id \
             AND (r.tree_executor_boot_id IS NOT NULL OR (r.status NOT IN {OVER} \
               AND (r.status = 'running' OR r.id = i.execution_run_id OR r.id = i.checkout_run_id))) \
             AND (r.issue_id = i.id OR r.id = i.execution_run_id OR r.id = i.checkout_run_id)) \
             AS running, \
           CASE WHEN EXISTS (SELECT 1 FROM issue_relations r JOIN issues b ON b.id = r.issue_id \
             WHERE r.company_id = i.company_id AND r.related_issue_id = i.id \
               AND r.type = 'blocks' AND b.status <> 'done') THEN 1 ELSE 0 END AS waits \
         FROM issues i WHERE i.company_id = ? AND i.id = ?"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(id.to_string())
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("issue {id}")))?;
    Ok(TaskRow {
        status: text(&row, "status")?,
        version: int(&row, "status_version")?,
        agent: opt_uuid(&row, "assignee_agent_id")?,
        user: opt_text(&row, "assignee_user_id")?,
        responsible: opt_text(&row, "responsible_user_id")?,
        project: opt_uuid(&row, "project_id")?,
        is_private: text(&row, "visibility")? != "open",
        is_usual: int(&row, "is_usual")? != 0,
        running: opt_uuid(&row, "running")?,
        waits_for_others: int(&row, "waits")? != 0,
    })
}

async fn handoff_on(
    conn: &mut AnyConnection,
    condition: &'static str,
    binds: &[String],
) -> StoreResult<Option<Handoff>> {
    let sql = format!("SELECT {COLUMNS} FROM case_handoffs WHERE {condition}");
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in binds {
        query = query.bind(bind.clone());
    }
    let row = query.fetch_optional(conn).await?;
    row.as_ref().map(Handoff::from_row).transpose()
}

/// The one that an actor asked for under this key.
async fn before_on(
    conn: &mut AnyConnection,
    company: Uuid,
    actor: &HandoffActor,
    key: &str,
) -> StoreResult<Option<Handoff>> {
    let binds = [
        company.to_string(),
        actor.kind.to_owned(),
        actor.id.clone(),
        key.to_owned(),
    ];
    let is_it = "company_id = ? AND actor_type = ? AND actor_id = ? AND idempotency_key = ?";
    handoff_on(conn, is_it, &binds).await
}

/// Refuse to have the words of a case where more people read them than the case.
async fn fits_on(
    conn: &mut AnyConnection,
    company: Uuid,
    case: Uuid,
    (id, task): (Uuid, &TaskRow),
) -> Done<()> {
    let sources: Vec<(String, String)> = sqlx::query_as(
        "SELECT source_kind, source_id FROM case_access_sources WHERE company_id = ? \
           AND case_id = ? \
         UNION SELECT 'project', project_id FROM cases WHERE company_id = ? AND id = ? \
           AND project_id IS NOT NULL",
    )
    .bind(company.to_string())
    .bind(case.to_string())
    .bind(company.to_string())
    .bind(case.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let place = task.project.map(|id| id.to_string());
    let wrong_project =
        Refused::Invalid("Primary task must preserve the case's private project boundary");
    for (kind, source) in sources {
        if kind == "project" {
            let is_open: Option<i64> = sqlx::query_scalar(
                "SELECT CAST(CASE WHEN visibility = 'open' THEN 1 ELSE 0 END AS BIGINT) \
                 FROM projects WHERE company_id = ? AND id = ?",
            )
            .bind(company.to_string())
            .bind(source.clone())
            .fetch_optional(&mut *conn)
            .await?;
            match is_open {
                None => return Err(Refused::Missing("Case source project")),
                Some(0) if place.as_deref() != Some(source.as_str()) => return Err(wrong_project),
                Some(_) => continue,
            }
        }
        if source == id.to_string() {
            continue;
        }
        let private = private_project("i");
        let sql = format!(
            "SELECT i.project_id, CAST(CASE WHEN i.visibility <> 'open' THEN 1 ELSE 0 END \
               AS BIGINT), CAST(CASE WHEN {private} THEN 1 ELSE 0 END AS BIGINT) \
             FROM issues i WHERE i.company_id = ? AND i.id = ?"
        );
        let found: Option<(Option<String>, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(source.clone())
            .fetch_optional(&mut *conn)
            .await?;
        let Some((project, is_private, in_private)) = found else {
            return Err(Refused::Missing("Case source task"));
        };
        if in_private == 1 && project != place {
            return Err(wrong_project);
        }
        if is_private == 0 {
            continue;
        }
        // Who may read a private task may read what is below it, but not what
        // stands beside it.
        let is_below: i64 = sqlx::query_scalar(
            "WITH RECURSIVE above (id) AS (SELECT i.privacy_parent_issue_id FROM issues i \
                 WHERE i.id = ? \
               UNION SELECT p.privacy_parent_issue_id FROM above a JOIN issues p ON p.id = a.id) \
             SELECT COUNT(*) FROM above WHERE id = ?",
        )
        .bind(id.to_string())
        .bind(source)
        .fetch_one(&mut *conn)
        .await?;
        if !task.is_private && is_below == 0 {
            return Err(Refused::Invalid(
                "Primary task must preserve the case's private task boundary",
            ));
        }
        if is_below == 0 {
            return Err(Refused::Invalid(
                "Primary task must be below the private task the case came from",
            ));
        }
    }
    Ok(())
}

/// The last revision of a document of a task, by its key.
async fn revision_on(
    conn: &mut AnyConnection,
    task: Uuid,
    key: &str,
) -> StoreResult<Option<String>> {
    let found: Option<Option<String>> = sqlx::query_scalar(
        "SELECT d.latest_revision_id FROM issue_documents t JOIN documents d \
           ON d.id = t.document_id WHERE t.issue_id = ? AND t.key = ?",
    )
    .bind(task.to_string())
    .bind(key.to_owned())
    .fetch_optional(conn)
    .await?;
    Ok(found.flatten())
}

/// Write a document of a task. `base` is the revision that it had, if any.
async fn write_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    document: &NewDocument,
    base: Option<&str>,
    by: &IssueCreator,
) -> Done<String> {
    let (stamp, revision) = (fmt_time(now()), new_id().to_string());
    let (agent, user) = (by.agent_id.map(|id| id.to_string()), by.user_id.clone());
    let there: Option<(String, i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT d.id, CAST(d.latest_revision_number AS BIGINT), d.latest_revision_id, d.locked_at \
         FROM issue_documents t JOIN documents d ON d.id = t.document_id \
         WHERE t.issue_id = ? AND t.key = ?",
    )
    .bind(task.to_string())
    .bind(document.key.clone())
    .fetch_optional(&mut *conn)
    .await?;
    let (id, number) = match there {
        Some((_, _, latest, locked)) if locked.is_some() || latest.as_deref() != base => {
            return Err(Refused::Conflict(
                "The workflow document of the task changed or is locked",
            ));
        }
        Some((id, number, _, _)) => {
            sqlx::query(
                "UPDATE documents SET title = ?, latest_body = ?, latest_revision_id = ?, \
                   latest_revision_number = CAST(? AS INTEGER), updated_by_agent_id = ?, \
                   updated_by_user_id = ?, updated_at = ? WHERE id = ?",
            )
            .bind(document.title.clone())
            .bind(document.body.clone())
            .bind(revision.clone())
            .bind(number + 1)
            .bind(agent.clone())
            .bind(user.clone())
            .bind(stamp.clone())
            .bind(id.clone())
            .execute(&mut *conn)
            .await?;
            (id, number + 1)
        }
        None if base.is_some() => return Err(Refused::Conflict(OVERTAKEN)),
        None => {
            let id = new_id().to_string();
            sqlx::query(
                "INSERT INTO documents (id, company_id, title, format, latest_body, \
                   latest_revision_id, latest_revision_number, created_by_agent_id, \
                   created_by_user_id, updated_by_agent_id, updated_by_user_id, created_at, \
                   updated_at) VALUES (?, ?, ?, 'markdown', ?, ?, 1, ?, ?, ?, ?, ?, ?)",
            )
            .bind(id.clone())
            .bind(company.to_string())
            .bind(document.title.clone())
            .bind(document.body.clone())
            .bind(revision.clone())
            .bind(agent.clone())
            .bind(user.clone())
            .bind(agent.clone())
            .bind(user.clone())
            .bind(stamp.clone())
            .bind(stamp.clone())
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, \
                   created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company.to_string())
            .bind(task.to_string())
            .bind(id.clone())
            .bind(document.key.clone())
            .bind(stamp.clone())
            .bind(stamp.clone())
            .execute(&mut *conn)
            .await?;
            (id, 1)
        }
    };
    sqlx::query(
        "INSERT INTO document_revisions (id, company_id, document_id, revision_number, title, \
           format, body, change_summary, created_by_agent_id, created_by_user_id, \
           created_by_run_id, created_at) \
         VALUES (?, ?, ?, CAST(? AS INTEGER), ?, 'markdown', ?, ?, ?, ?, ?, ?)",
    )
    .bind(revision.clone())
    .bind(company.to_string())
    .bind(id)
    .bind(number)
    .bind(document.title.clone())
    .bind(document.body.clone())
    .bind(base.map(|_| "Adopt case workflow".to_owned()))
    .bind(agent)
    .bind(user)
    .bind(by.run_id.map(|id| id.to_string()))
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    Ok(revision)
}

/// Have the task go to its new agent, and tell which version it has then.
async fn assign_on(conn: &mut AnyConnection, handoff: &Handoff) -> StoreResult<i64> {
    let task = handoff.task.to_string();
    sqlx::query(
        "UPDATE issues SET assignee_agent_id = ?, assignee_user_id = NULL, status = 'todo', \
           checkout_run_id = NULL, execution_run_id = NULL, execution_locked_at = NULL, \
           updated_at = ? WHERE id = ?",
    )
    .bind(handoff.to.map(|id| id.to_string()))
    .bind(fmt_time(now()))
    .bind(task.clone())
    .execute(&mut *conn)
    .await?;
    share_with_assignee_on(conn, handoff.task, &handoff.by()).await?;
    let version = sqlx::query_scalar("SELECT status_version FROM issues WHERE id = ?")
        .bind(task)
        .fetch_one(conn)
        .await?;
    Ok(version)
}

/// Whether the new agent could read all that the case is made of once it has
/// the task.
async fn would_read_on(conn: &mut AnyConnection, handoff: &Handoff) -> StoreResult<bool> {
    let Some(agent_id) = handoff.to else {
        return Ok(true);
    };
    let scope = ReadScope::Agent {
        agent_id,
        // Nobody in particular has no rights that could be missing.
        on_behalf_of: handoff
            .responsible
            .clone()
            .filter(|id| Uuid::parse_str(id).is_ok()),
    };
    sqlx::query("SAVEPOINT would_read")
        .execute(&mut *conn)
        .await?;
    assign_on(conn, handoff).await?;
    let condition = case_read_condition("c", &scope);
    let sql = format!(
        "SELECT COUNT(*) FROM cases c WHERE c.id = ? AND {}",
        condition.sql
    );
    let mut query =
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql)).bind(handoff.case.to_string());
    for value in condition.binds {
        query = query.bind(value);
    }
    let count = query.fetch_one(&mut *conn).await?;
    sqlx::query("ROLLBACK TO SAVEPOINT would_read")
        .execute(&mut *conn)
        .await?;
    sqlx::query("RELEASE SAVEPOINT would_read")
        .execute(&mut *conn)
        .await?;
    Ok(count > 0)
}

/// By whom something happened to a handoff: whoever asked for it, somebody else
/// or the server.
enum Who<'a> {
    Asked,
    Other(&'a HandoffActor),
    Server,
}

/// Whether a task is on its way to another agent, so that no run may begin on
/// it. That is over as soon as its new agent was woken.
pub(super) async fn is_on_its_way(conn: &mut AnyConnection, task: Uuid) -> StoreResult<bool> {
    let sql = format!("SELECT COUNT(*) FROM issues i WHERE i.id = ? AND {ON_ITS_WAY}");
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(task.to_string())
        .fetch_one(conn)
        .await?;
    Ok(count > 0)
}

impl Store {
    /// Say in the history of the case and in the feed what happened.
    async fn tell_handoff_on(
        &self,
        conn: &mut AnyConnection,
        handoff: &Handoff,
        kind: &'static str,
        who: Who<'_>,
    ) -> StoreResult<()> {
        let (actor_kind, id, run) = match who {
            Who::Asked => (
                handoff.actor_kind.as_str(),
                handoff.actor_id.as_str(),
                handoff.actor_run,
            ),
            Who::Other(actor) => (actor.kind, actor.id.as_str(), actor.by.run_id),
            Who::Server => ("system", "case-handoff", handoff.source_run),
        };
        let stamp = fmt_time(now());
        let shown = &handoff.shown;
        let mut details = json!({
            "handoffId": handoff.id, "issueId": handoff.task, "phase": handoff.phase,
            "version": handoff.version, "destinationKind": shown["destinationKind"],
            "fromAgentId": handoff.from, "toAgentId": handoff.to,
            "workflowTransition": handoff.transition,
        });
        if let Some(why) = shown["lastError"].as_str() {
            details["reason"] = json!(why);
        }
        let said = |wanted: &str| (actor_kind == wanted).then(|| id.to_owned());
        sqlx::query(
            "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, actor_user_id, \
               actor_agent_id, run_id, payload_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(handoff.company.to_string())
        .bind(handoff.case.to_string())
        .bind(kind)
        .bind(actor_kind.to_owned())
        .bind(said("user"))
        .bind(said("agent"))
        .bind(run.map(|id| id.to_string()))
        .bind(details.to_string())
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *conn)
        .await?;
        self.log_activity_on(
            conn,
            handoff.company,
            actor_kind,
            id,
            &format!("case.{kind}"),
            "case",
            &handoff.case.to_string(),
            said("agent").and_then(|id| id.parse().ok()),
            run,
            &details,
        )
        .await
    }

    /// The task goes to its new agent now.
    async fn give_on(
        &self,
        conn: &mut AnyConnection,
        case: &CaseRow,
        handoff: &Handoff,
    ) -> Done<Handoff> {
        let mut transition = handoff.transition.clone();
        let on = (handoff.company, handoff.task);
        let revision = match &handoff.prompt {
            Some(prompt) => {
                let document = NewDocument {
                    key: WORKFLOW.to_owned(),
                    title: "Workflow".to_owned(),
                    body: prompt.clone(),
                };
                let base = handoff.base.as_deref();
                Some(write_on(conn, on, &document, base, &handoff.by()).await?)
            }
            None => revision_on(conn, handoff.task, WORKFLOW).await?,
        };
        transition["documentRevisionId"] = json!(revision);
        let applied = assign_on(conn, handoff).await?;
        let stamp = fmt_time(now());
        sqlx::query("UPDATE cases SET phase = ?, workflow_id = ?, updated_at = ? WHERE id = ?")
            .bind(handoff.phase.clone())
            .bind(transition["to"]["workflowId"].as_str().map(str::to_owned))
            .bind(stamp.clone())
            .bind(case.id.to_string())
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "UPDATE case_handoffs SET state = 'pending_dispatch', \
               applied_issue_status_version = CAST(? AS BIGINT), workflow_transition = ?, \
               assignment_applied_at = ?, updated_at = ?, last_error_code = NULL, \
               last_error = NULL WHERE id = ?",
        )
        .bind(applied)
        .bind(transition.to_string())
        .bind(stamp.clone())
        .bind(stamp)
        .bind(handoff.id.to_string())
        .execute(&mut *conn)
        .await?;
        let given = found_on(conn, handoff.id).await?;
        self.tell_handoff_on(conn, &given, "handoff_applied", Who::Asked)
            .await?;
        let details = json!({
            "previousAssigneeAgentId": handoff.from, "assigneeAgentId": handoff.to,
            "caseId": handoff.case, "handoffId": handoff.id, "status": "todo",
        });
        self.log_activity_on(
            conn,
            handoff.company,
            &handoff.actor_kind,
            &handoff.actor_id,
            "issue.reassigned",
            "issue",
            &handoff.task.to_string(),
            handoff.by().agent_id,
            handoff.actor_run,
            &details,
        )
        .await?;
        Ok(given)
    }

    /// The one that was asked for under this key before.
    pub async fn handoff_before(
        &self,
        company: Uuid,
        actor: &HandoffActor,
        key: &str,
        fingerprint: &str,
    ) -> Done<Option<Handoff>> {
        let mut conn = self.pool().acquire().await?;
        let before = before_on(&mut conn, company, actor, key).await?;
        match before {
            Some(before) if before.fingerprint != fingerprint => {
                Err(Refused::Conflict(OTHER_CONTENT))
            }
            before => Ok(before),
        }
    }

    /// Hand a case over, with all that is to be made for it. Says also whether
    /// that was done before.
    pub async fn hand_over(&self, new: &NewHandoff<'_>) -> Done<(Handoff, bool)> {
        let (company, actor) = (new.company, new.actor);
        let mut tx = self.begin_tree_write(company).await?;
        if let Some(before) = before_on(&mut tx, company, actor, new.key).await? {
            return if before.fingerprint == new.fingerprint {
                Ok((before, true))
            } else {
                Err(Refused::Conflict(OTHER_CONTENT))
            };
        }
        let case = match new.case {
            CaseOf::There(id, version) => {
                let case = case_on(&mut tx, company, id).await?;
                if case.version != version {
                    return Err(Refused::Conflict(CASE_CHANGED));
                }
                case
            }
            CaseOf::New(said) => new_case_on(&mut tx, company, said, actor).await?,
        };
        let is_known = matches!(new.task, TaskOf::There(..));
        let id = match &new.task {
            TaskOf::There(id, _, _) => *id,
            TaskOf::New(issue, documents) => {
                if case.task.is_some() {
                    return Err(Refused::Conflict(CASE_CHANGED));
                }
                let id = new_id();
                let trust = actor.by.trust.as_ref();
                Self::create_issue_in_tx(&mut tx, company, id, issue, &actor.by, trust).await?;
                for document in *documents {
                    write_on(&mut tx, (company, id), document, None, &actor.by).await?;
                }
                id
            }
        };
        let task = task_on(&mut tx, company, id).await?;
        if let TaskOf::There(_, version, _) = new.task {
            if task.version != version {
                return Err(Refused::Conflict(TASK_CHANGED));
            }
            if case.task.is_some_and(|task| task != id) {
                return Err(Refused::Conflict(CASE_CHANGED));
            }
        }
        if new.to.is_some() {
            task.can_be_given()?;
        } else if !task.is_usual || task.user.is_some() || task.status == "cancelled" {
            return Err(Refused::Invalid(
                "Terminal handoff requires an ordinary standard work task of an agent",
            ));
        }
        if let (true, Some(agent)) = (is_known, actor.by.agent_id) {
            if task.agent != Some(agent) || task.user.is_some() {
                return Err(Refused::Forbidden(
                    "Agents may hand off only their own task",
                ));
            }
            if task.running.is_some() && task.running != actor.by.run_id {
                return Err(Refused::Conflict("Another run owns this task"));
            }
        }
        let others: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cases WHERE work_issue_id = ? AND id <> ?")
                .bind(id.to_string())
                .bind(case.id.to_string())
                .fetch_one(&mut *tx)
                .await?;
        if others > 0 {
            return Err(Refused::Conflict(
                "Task is already the primary task of another case",
            ));
        }
        self.end_overtaken_on(&mut tx, company, (case.id, id))
            .await?;
        // Also what the run that asks works on, as its words go along.
        retain_case_sources_on(&mut tx, company, case.id, actor.by.run_id, None, &[]).await?;
        fits_on(&mut tx, company, case.id, (id, &task)).await?;
        retain_case_sources_on(&mut tx, company, case.id, None, Some(id), &[]).await?;
        link_on(&mut tx, company, (case.id, id), actor.by.run_id).await?;
        if let TaskOf::There(_, _, documents) = new.task {
            for document in documents {
                write_on(&mut tx, (company, id), document, None, &actor.by).await?;
            }
        }
        let handoff = save_on(&mut tx, new, &case, (id, &task)).await?;
        if !would_read_on(&mut tx, &handoff).await? {
            return Err(Refused::Forbidden("Recipient cannot access the case"));
        }
        self.tell_handoff_on(&mut tx, &handoff, "handoff_requested", Who::Asked)
            .await?;
        let handoff = match (new.to.is_some(), task.running) {
            (true, None) => self.give_on(&mut tx, &case, &handoff).await?,
            _ => handoff,
        };
        tx.commit().await?;
        Ok((handoff, false))
    }

    /// Refuse when the case or the task is being handed over, unless something
    /// came between, which ends that.
    async fn end_overtaken_on(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        (case, task): (Uuid, Uuid),
    ) -> Done<()> {
        let open: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM case_handoffs WHERE (case_id = ? OR issue_id = ?) AND state IN {OPEN}"
        )))
        .bind(case.to_string())
        .bind(task.to_string())
        .fetch_all(&mut *conn)
        .await?;
        for id in open {
            let handoff = found_on(conn, super::parse_uuid("id", &id)?).await?;
            let its_case = case_on(conn, company, handoff.case).await?;
            let its_task = task_on(conn, company, handoff.task).await?;
            if !handoff.is_overtaken(&its_case, &its_task) {
                return Err(Refused::Conflict(
                    "A handoff is already pending for this case",
                ));
            }
            self.end_handoff_on(conn, &handoff, OVERTAKEN, Who::Server)
                .await?;
        }
        Ok(())
    }

    /// What is to be looked at now. One that is to close a case only when its
    /// task is done, or something came between.
    pub async fn due_handoffs(&self, at: OffsetDateTime, most: i64) -> StoreResult<Vec<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT h.id FROM case_handoffs h JOIN issues i ON i.id = h.issue_id \
               JOIN cases c ON c.id = h.case_id \
             WHERE h.state IN {OPEN} AND (h.next_attempt_at <= ? \
                 OR (h.state = 'awaiting_release' AND h.last_error_code = '{STILL_RUNS}' \
                   AND EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.id = h.source_run_id \
                     AND r.status IN {OVER} AND r.tree_executor_boot_id IS NULL))) \
               AND (h.lease_expires_at IS NULL OR h.lease_expires_at <= ?) \
               AND (h.destination_kind = 'agent' OR i.status IN ('done', 'cancelled') \
                 OR c.status = 'cancelled' OR i.assignee_user_id IS NOT NULL \
                 OR COALESCE(i.assignee_agent_id, '') <> COALESCE(h.from_agent_id, '') \
                 OR COALESCE(i.responsible_user_id, '') <> COALESCE(h.responsible_user_id, '')) \
             ORDER BY h.next_attempt_at, h.id LIMIT CAST(? AS BIGINT)"
        )))
        .bind(fmt_time(at))
        .bind(fmt_time(at))
        .bind(most)
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| super::parse_uuid("id", id)).collect()
    }

    /// Look after an open handoff for a while. One that was overtaken ends.
    pub async fn look_at_handoff(&self, id: Uuid, at: OffsetDateTime) -> StoreResult<Look> {
        let Some(company) = self.company_of_handoff(id).await? else {
            return Ok(Look::Nothing);
        };
        let mut tx = self.begin_tree_write(company).await?;
        let taken = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE case_handoffs SET lease_expires_at = ?, attempt_count = attempt_count + 1, \
               updated_at = ? WHERE id = ? AND state IN {OPEN} \
               AND (lease_expires_at IS NULL OR lease_expires_at <= ?)"
        )))
        .bind(fmt_time(at + LEASE))
        .bind(fmt_time(at))
        .bind(id.to_string())
        .bind(fmt_time(at))
        .execute(&mut *tx)
        .await?;
        if taken.rows_affected() == 0 {
            return Ok(Look::Nothing);
        }
        let handoff = found_on(&mut tx, id).await?;
        // The server can have stopped right after it woke the agent, which goes
        // on with the task since. A wake that was skipped woke nobody.
        let woken: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_wakeup_requests WHERE company_id = ? \
               AND idempotency_key = ? AND status <> 'skipped'",
        )
        .bind(company.to_string())
        .bind(handoff.wake_key())
        .fetch_one(&mut *tx)
        .await?;
        if woken > 0 {
            self.delivered_on(&mut tx, id).await?;
            tx.commit().await?;
            return Ok(Look::Nothing);
        }
        let case = case_on(&mut tx, company, handoff.case).await?;
        let task = task_on(&mut tx, company, handoff.task).await?;
        let look = if handoff.is_overtaken(&case, &task) {
            self.end_handoff_on(&mut tx, &handoff, OVERTAKEN, Who::Server)
                .await?;
            Look::Nothing
        } else {
            match (handoff.state.as_str(), task.running) {
                ("pending_dispatch", _) => Look::Wakes(handoff),
                ("awaiting_completion", _) if task.status != "done" => Look::Nothing,
                ("awaiting_release", Some(run)) => Look::Waits(handoff, run),
                _ => Look::Ready(handoff),
            }
        };
        tx.commit().await?;
        Ok(look)
    }

    async fn company_of_handoff(&self, id: Uuid) -> StoreResult<Option<Uuid>> {
        let found: Option<String> =
            sqlx::query_scalar("SELECT company_id FROM case_handoffs WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(self.pool())
                .await?;
        found
            .map(|id| super::parse_uuid("company_id", &id))
            .transpose()
    }

    /// Give the task over, or close the case, after a look found that ready.
    pub async fn settle_handoff(&self, id: Uuid) -> Done<Option<Handoff>> {
        let Some(company) = self.company_of_handoff(id).await? else {
            return Ok(None);
        };
        let mut tx = self.begin_tree_write(company).await?;
        let handoff = found_on(&mut tx, id).await?;
        let case = case_on(&mut tx, company, handoff.case).await?;
        let task = task_on(&mut tx, company, handoff.task).await?;
        if !handoff.is_open() || handoff.is_overtaken(&case, &task) {
            return Err(Refused::Conflict(OVERTAKEN));
        }
        let settled = match handoff.state.as_str() {
            "awaiting_release" => {
                if task.running.is_some() {
                    return Ok(None);
                }
                task.can_be_given()?;
                fits_on(&mut tx, company, case.id, (handoff.task, &task)).await?;
                if !would_read_on(&mut tx, &handoff).await? {
                    return Err(Refused::Forbidden("Recipient cannot access the case"));
                }
                self.give_on(&mut tx, &case, &handoff).await?
            }
            "awaiting_completion" if task.status == "done" => {
                self.close_on(&mut tx, &handoff).await?
            }
            _ => handoff,
        };
        tx.commit().await?;
        Ok(Some(settled))
    }

    async fn close_on(&self, conn: &mut AnyConnection, handoff: &Handoff) -> StoreResult<Handoff> {
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE cases SET status = 'done', completed_at = COALESCE(completed_at, ?), \
               phase = 'done', updated_at = ? WHERE id = ?",
        )
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(handoff.case.to_string())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE case_handoffs SET state = 'completed', completed_at = ?, updated_at = ?, \
               lease_expires_at = NULL, last_error_code = NULL, last_error = NULL WHERE id = ?",
        )
        .bind(stamp.clone())
        .bind(stamp)
        .bind(handoff.id.to_string())
        .execute(&mut *conn)
        .await?;
        let closed = found_on(conn, handoff.id).await?;
        self.tell_handoff_on(conn, &closed, "handoff_completed", Who::Server)
            .await?;
        Ok(closed)
    }

    /// Its new agent was woken.
    pub async fn handoff_delivered(&self, id: Uuid) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        self.delivered_on(&mut tx, id).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn delivered_on(&self, conn: &mut AnyConnection, id: Uuid) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let done = sqlx::query(
            "UPDATE case_handoffs SET state = 'delivered', delivered_at = ?, updated_at = ?, \
               lease_expires_at = NULL, last_error_code = NULL, last_error = NULL \
             WHERE id = ? AND state = 'pending_dispatch'",
        )
        .bind(stamp.clone())
        .bind(stamp)
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
        if done.rows_affected() > 0 {
            let handoff = found_on(conn, id).await?;
            self.tell_handoff_on(conn, &handoff, "handoff_delivered", Who::Server)
                .await?;
        }
        Ok(())
    }

    /// Look at it again later, and say why it is not done yet.
    pub async fn handoff_later(
        &self,
        id: Uuid,
        at: OffsetDateTime,
        (code, why): (&str, &str),
    ) -> StoreResult<()> {
        let attempts: i64 =
            sqlx::query_scalar("SELECT attempt_count FROM case_handoffs WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(self.pool())
                .await?
                .unwrap_or_default();
        let doubled = i32::try_from(attempts.clamp(1, 5) - 1).unwrap_or_default();
        let wait = (FIRST_WAIT * 2_i32.pow(doubled.unsigned_abs())).min(LONGEST_WAIT);
        let why: String = why.chars().take(LONGEST_ERROR).collect();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE case_handoffs SET lease_expires_at = NULL, next_attempt_at = ?, \
               last_error_code = ?, last_error = ?, updated_at = ? \
             WHERE id = ? AND state IN {OPEN}"
        )))
        .bind(fmt_time(at + wait))
        .bind(code.to_owned())
        .bind(why)
        .bind(fmt_time(at))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn end_handoff_on(
        &self,
        conn: &mut AnyConnection,
        handoff: &Handoff,
        why: &str,
        who: Who<'_>,
    ) -> StoreResult<Handoff> {
        let stamp = fmt_time(now());
        let done = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE case_handoffs SET state = 'cancelled', cancelled_at = ?, updated_at = ?, \
               lease_expires_at = NULL, last_error_code = 'superseded', last_error = ? \
             WHERE id = ? AND state IN {OPEN}"
        )))
        .bind(stamp.clone())
        .bind(stamp)
        .bind(why.to_owned())
        .bind(handoff.id.to_string())
        .execute(&mut *conn)
        .await?;
        let ended = found_on(conn, handoff.id).await?;
        if done.rows_affected() > 0 {
            self.tell_handoff_on(conn, &ended, "handoff_cancelled", who)
                .await?;
        }
        Ok(ended)
    }

    /// Call an open handoff off. One that is over stays as it is.
    pub async fn cancel_handoff(
        &self,
        handoff: &Handoff,
        why: &str,
        by: Option<&HandoffActor>,
    ) -> StoreResult<Handoff> {
        let mut tx = self.begin_tree_write(handoff.company).await?;
        let who = by.map_or(Who::Server, Who::Other);
        let ended = self.end_handoff_on(&mut tx, handoff, why, who).await?;
        tx.commit().await?;
        Ok(ended)
    }

    /// Look at an open handoff at once.
    pub async fn hurry_handoff(&self, handoff: &Handoff) -> StoreResult<Handoff> {
        let stamp = fmt_time(now());
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE case_handoffs SET next_attempt_at = ?, last_error_code = NULL, \
               last_error = NULL, updated_at = ? WHERE id = ? AND state IN {OPEN}"
        )))
        .bind(stamp.clone())
        .bind(stamp)
        .bind(handoff.id.to_string())
        .execute(self.pool())
        .await?;
        let mut conn = self.pool().acquire().await?;
        found_on(&mut conn, handoff.id).await
    }

    pub async fn handoff_of_case(&self, case: Uuid, id: Uuid) -> StoreResult<Option<Handoff>> {
        let mut conn = self.pool().acquire().await?;
        let binds = [case.to_string(), id.to_string()];
        handoff_on(&mut conn, "case_id = ? AND id = ?", &binds).await
    }

    /// The handoffs of a case, the last one first, from before this one.
    pub async fn handoffs_of_case(
        &self,
        case: Uuid,
        before: Option<(&str, &str)>,
        most: i64,
    ) -> StoreResult<Vec<Handoff>> {
        let (at, id) = before.unwrap_or(("9999", ""));
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM case_handoffs WHERE case_id = ? \
               AND (created_at < ? OR (created_at = ? AND id < ?)) \
             ORDER BY created_at DESC, id DESC LIMIT CAST(? AS BIGINT)"
        )))
        .bind(case.to_string())
        .bind(at.to_owned())
        .bind(at.to_owned())
        .bind(id.to_owned())
        .bind(most)
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(Handoff::from_row).collect()
    }

    /// Whether this run gave away the task it worked on.
    pub async fn has_given_away(&self, run: Uuid) -> StoreResult<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM case_handoffs WHERE source_run_id = ? \
               AND destination_kind = 'agent' AND state <> 'cancelled'",
        )
        .bind(run.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(count > 0)
    }

    /// Whether this run gave away this task, so that it has to end.
    pub async fn is_given_away(&self, run: Uuid, task: Uuid) -> StoreResult<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM case_handoffs WHERE source_run_id = ? AND issue_id = ? \
               AND destination_kind = 'agent' AND state <> 'cancelled'",
        )
        .bind(run.to_string())
        .bind(task.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(count > 0)
    }

    pub async fn status_version(&self, task: Uuid) -> StoreResult<i64> {
        let version = sqlx::query_scalar("SELECT status_version FROM issues WHERE id = ?")
            .bind(task.to_string())
            .fetch_one(self.pool())
            .await?;
        Ok(version)
    }

    /// The main task of a case and the agent it is given to.
    pub async fn main_task_of(
        &self,
        company: Uuid,
        case: Uuid,
    ) -> StoreResult<Option<(Uuid, Option<Uuid>)>> {
        let mut conn = self.pool().acquire().await?;
        let Some(task) = case_on(&mut conn, company, case).await?.task else {
            return Ok(None);
        };
        let agent = task_on(&mut conn, company, task).await?.agent;
        Ok(Some((task, agent)))
    }

    /// Which agents wrote in the history of a case or its documents, and
    /// whether something there, or a task it came from, is by one without trust.
    pub async fn writers_of_case(&self, case: Uuid) -> StoreResult<(BTreeSet<Uuid>, bool)> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT actor_agent_id FROM case_events WHERE case_id = ? \
               AND actor_agent_id IS NOT NULL \
             UNION SELECT created_by_agent_id FROM cases WHERE id = ? \
               AND created_by_agent_id IS NOT NULL \
             UNION SELECT r.created_by_agent_id FROM case_documents t \
               JOIN document_revisions r ON r.document_id = t.document_id \
               WHERE t.case_id = ? AND r.created_by_agent_id IS NOT NULL",
        )
        .bind(case.to_string())
        .bind(case.to_string())
        .bind(case.to_string())
        .fetch_all(self.pool())
        .await?;
        let untrusted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM (SELECT d.id FROM case_documents t \
                 JOIN documents d ON d.id = t.document_id \
                 WHERE t.case_id = ? AND d.source_trust IS NOT NULL \
                   AND COALESCE(JSON_EXTRACT(d.source_trust, '$.disposition'), '') <> 'promoted' \
               UNION ALL SELECT i.id FROM case_access_sources s \
                 JOIN issues i ON i.id = s.source_id AND i.company_id = s.company_id \
                 WHERE s.case_id = ? AND s.source_kind = 'issue' \
                   AND (JSON_EXTRACT(i.source_trust, '$.level') = 'untrusted' \
                     OR JSON_EXTRACT(i.source_trust, '$.disposition') = 'quarantined')) q",
        )
        .bind(case.to_string())
        .bind(case.to_string())
        .fetch_one(self.pool())
        .await?;
        let ids = ids.iter().map(|id| super::parse_uuid("agent", id));
        Ok((ids.collect::<StoreResult<_>>()?, untrusted > 0))
    }

    /// The tasks that a case came from.
    pub async fn source_tasks_of_case(&self, case: Uuid) -> StoreResult<Vec<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT source_id FROM case_access_sources WHERE case_id = ? \
               AND source_kind = 'issue' ORDER BY created_at, id",
        )
        .bind(case.to_string())
        .fetch_all(self.pool())
        .await?;
        ids.iter()
            .map(|id| super::parse_uuid("source_id", id))
            .collect()
    }

    /// How cases are worked on: their main task if this reader may see it, with
    /// an open handoff, their workflow and how far they are.
    pub async fn work_on_cases(
        &self,
        company: Uuid,
        cases: &[String],
        scope: &ReadScope,
    ) -> StoreResult<HashMap<String, Value>> {
        let mut all = HashMap::new();
        for some in cases.chunks(super::resource_visibility::ID_CHUNK) {
            let marks = vec!["?"; some.len()].join(", ");
            let condition = issue_read_condition("i", scope);
            let sql = format!(
                "SELECT c.id, c.work_issue_id, c.phase, c.workflow_id, c.handoff_version, \
                   w.name AS workflow, i.id AS task, i.identifier, i.title, i.status, \
                   i.status_version, i.assignee_agent_id, a.name AS agent \
                 FROM cases c LEFT JOIN workflows w ON w.id = c.workflow_id \
                   LEFT JOIN issues i ON i.id = c.work_issue_id AND i.company_id = c.company_id \
                     AND {} \
                   LEFT JOIN agents a ON a.id = i.assignee_agent_id \
                 WHERE c.company_id = ? AND c.id IN ({marks})",
                condition.sql
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for value in condition.binds {
                query = query.bind(value);
            }
            query = query.bind(company.to_string());
            for id in some {
                query = query.bind(id.clone());
            }
            for row in &query.fetch_all(self.pool()).await? {
                let task = opt_text(row, "task")?;
                let work = match &task {
                    None => Value::Null,
                    Some(id) => json!({
                        "id": id, "identifier": opt_text(row, "identifier")?,
                        "title": opt_text(row, "title")?, "status": opt_text(row, "status")?,
                        "statusVersion": opt_int(row, "status_version")?,
                        "assigneeAgentId": opt_text(row, "assignee_agent_id")?,
                        "assigneeAgentName": opt_text(row, "agent")?,
                    }),
                };
                let workflow = opt_text(row, "workflow_id")?;
                let shown = workflow.as_ref().map(|id| {
                    Ok::<_, StoreError>(json!({ "id": id, "name": opt_text(row, "workflow")? }))
                });
                let shown = shown.transpose()?;
                let said = json!({
                    // Not even its id when it is hidden.
                    "workIssueId": task, "phase": opt_text(row, "phase")?,
                    "workflowId": workflow, "workflow": shown,
                    "handoffVersion": int(row, "handoff_version")?,
                    "workIssue": work, "pendingHandoff": null,
                });
                all.insert(text(row, "id")?, said);
            }
            let sql = format!(
                "SELECT {COLUMNS} FROM case_handoffs WHERE company_id = ? AND state IN {OPEN} \
                   AND case_id IN ({marks})"
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
            for id in some {
                query = query.bind(id.clone());
            }
            for row in &query.fetch_all(self.pool()).await? {
                let handoff = Handoff::from_row(row)?;
                let of = all.get_mut(&handoff.case.to_string());
                if let Some(of) = of.filter(|of| of["workIssueId"] == json!(handoff.task)) {
                    of["pendingHandoff"] = handoff.shown;
                }
            }
        }
        Ok(all)
    }
}

async fn found_on(conn: &mut AnyConnection, id: Uuid) -> StoreResult<Handoff> {
    let found = handoff_on(conn, "id = ?", &[id.to_string()]).await?;
    found.ok_or_else(|| StoreError::NotFound(format!("handoff {id}")))
}

async fn link_on(
    conn: &mut AnyConnection,
    company: Uuid,
    (case, task): (Uuid, Uuid),
    run: Option<Uuid>,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    sqlx::query(
        "INSERT INTO case_issue_links (id, company_id, case_id, issue_id, role, \
           created_by_run_id, created_at, updated_at) VALUES (?, ?, ?, ?, 'work', ?, ?, ?) \
         ON CONFLICT (case_id, issue_id) DO NOTHING",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(case.to_string())
    .bind(task.to_string())
    .bind(run.map(|id| id.to_string()))
    .bind(stamp.clone())
    .bind(stamp)
    .execute(conn)
    .await?;
    Ok(())
}

async fn new_case_on(
    conn: &mut AnyConnection,
    company: Uuid,
    said: &Value,
    actor: &HandoffActor,
) -> StoreResult<CaseRow> {
    let (prefix, number): (String, i64) = sqlx::query_as(
        "SELECT c.issue_prefix, CAST(COALESCE((SELECT MAX(case_number) FROM cases \
           WHERE company_id = c.id), 0) + 1 AS BIGINT) FROM companies c WHERE c.id = ?",
    )
    .bind(company.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let (id, stamp) = (new_id(), fmt_time(now()));
    let word = |key: &str| said[key].as_str().map(str::to_owned);
    let project = word("projectId");
    let fields = match &said["fields"] {
        fields @ Value::Object(_) => fields.to_string(),
        _ => "{}".to_owned(),
    };
    let agent = actor.by.agent_id.map(|id| id.to_string());
    let user = (actor.kind == "user").then(|| actor.id.clone());
    sqlx::query(
        "INSERT INTO cases (id, company_id, project_id, case_number, identifier, case_type, \
           title, summary, fields_json, created_by_agent_id, created_by_user_id, created_at, \
           updated_at) VALUES (?, ?, ?, CAST(? AS INTEGER), ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company.to_string())
    .bind(project.clone())
    .bind(number)
    .bind(format!("{}-C{number}", prefix.to_uppercase()))
    .bind(word("caseType"))
    .bind(word("title"))
    .bind(word("summary"))
    .bind(fields)
    .bind(agent.clone())
    .bind(user.clone())
    .bind(stamp.clone())
    .bind(stamp.clone())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, actor_user_id, \
           actor_agent_id, run_id, payload_json, created_at, updated_at) \
         VALUES (?, ?, ?, 'created', ?, ?, ?, ?, '{}', ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(id.to_string())
    .bind(actor.kind)
    .bind(user)
    .bind(agent)
    .bind(actor.by.run_id.map(|id| id.to_string()))
    .bind(stamp.clone())
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    let project = project.and_then(|id| id.parse().ok());
    retain_case_sources_on(conn, company, id, actor.by.run_id, None, &[project]).await?;
    case_on(conn, company, id).await
}

/// What a case and its task say, as it was before and will be then.
struct Turn {
    transition: Value,
    prompt: Option<String>,
    base: Option<String>,
}

async fn turn_on(
    conn: &mut AnyConnection,
    new: &NewHandoff<'_>,
    case: &CaseRow,
    task: Uuid,
) -> Done<Turn> {
    let company = new.company.to_string();
    let mut named = async |id: Option<Uuid>| -> Done<Option<(String, String, String)>> {
        let Some(id) = id else { return Ok(None) };
        let found: Option<(String, String)> =
            sqlx::query_as("SELECT name, prompt FROM workflows WHERE company_id = ? AND id = ?")
                .bind(company.clone())
                .bind(id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
        Ok(found.map(|(name, prompt)| (id.to_string(), name, prompt)))
    };
    let before = named(case.workflow).await?;
    let chosen = named(new.workflow.flatten()).await?;
    if new.workflow.flatten().is_some() && chosen.is_none() {
        return Err(Refused::Missing("Workflow"));
    }
    let next = match new.workflow {
        None => &before,
        Some(_) => &chosen,
    };
    let is_it = |one: &Option<(String, String, String)>, phase: Value| {
        let one = one.as_ref();
        json!({
            "workflowId": one.map(|one| &one.0), "name": one.map(|one| &one.1), "phase": phase,
        })
    };
    let (from, to) = (
        is_it(&before, json!(case.phase)),
        is_it(next, json!(new.phase)),
    );
    let prompt = chosen.map(|one| one.2);
    let base = revision_on(conn, task, WORKFLOW).await?;
    Ok(Turn {
        transition: json!({ "from": from, "to": to, "documentRevisionId": base }),
        prompt,
        base,
    })
}

/// Write the instructions on the task, and the handoff itself.
async fn save_on(
    conn: &mut AnyConnection,
    new: &NewHandoff<'_>,
    case: &CaseRow,
    (id, task): (Uuid, &TaskRow),
) -> Done<Handoff> {
    let (company, actor) = (new.company, new.actor);
    let turn = turn_on(conn, new, case, id).await?;
    let body = match new.to {
        Some(_) => format!("Handoff to {}\n\n{}", new.phase, new.instructions),
        None => format!("Case completion requested\n\n{}", new.instructions),
    };
    let speaks_for = actor.by.responsible_user_id.as_deref();
    let comment = NewComment {
        company,
        issue: id,
        agent: actor.by.agent_id,
        user: (actor.kind == "user").then_some(actor.id.as_str()),
        run: actor.by.run_id,
        body: &body,
        client_request_id: None,
        source_trust: None,
        on_behalf_of: speaks_for,
        files: &[],
        program: None,
    };
    let comment = Store::create_comment_on(conn, &comment).await?;
    let (stamp, handoff) = (fmt_time(now()), new_id());
    let version = case.version + 1;
    sqlx::query(
        "UPDATE cases SET work_issue_id = ?, handoff_version = CAST(? AS BIGINT), \
           updated_at = ? WHERE id = ?",
    )
    .bind(id.to_string())
    .bind(version)
    .bind(stamp.clone())
    .bind(case.id.to_string())
    .execute(&mut *conn)
    .await?;
    let state = match (new.to, task.running) {
        (None, _) => "awaiting_completion",
        (Some(_), Some(_)) => "awaiting_release",
        (Some(_), None) => "pending_dispatch",
    };
    let text_of = |id: Option<Uuid>| id.map(|id| id.to_string());
    sqlx::query(
        "INSERT INTO case_handoffs (id, company_id, case_id, issue_id, version, from_agent_id, \
           destination_kind, to_agent_id, phase, instructions, comment_id, actor_type, actor_id, \
           on_behalf_of_user_id, came_with, actor_run_id, source_run_id, responsible_user_id, \
           expected_issue_status_version, workflow_transition, workflow_prompt, \
           base_workflow_revision_id, idempotency_key, input_fingerprint, state, \
           next_attempt_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, CAST(? AS BIGINT), ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
           CAST(? AS BIGINT), ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(handoff.to_string())
    .bind(company.to_string())
    .bind(case.id.to_string())
    .bind(id.to_string())
    .bind(version)
    .bind(text_of(task.agent))
    .bind(if new.to.is_some() { "agent" } else { "done" })
    .bind(text_of(new.to))
    .bind(new.phase.to_owned())
    .bind(new.instructions.to_owned())
    .bind(comment.to_string())
    .bind(actor.kind)
    .bind(actor.id.clone())
    .bind(speaks_for.map(str::to_owned))
    .bind(actor.came_with.clone())
    .bind(text_of(actor.by.run_id))
    .bind(text_of(task.running))
    .bind(task.responsible.clone())
    .bind(task.version)
    .bind(turn.transition.to_string())
    .bind(turn.prompt)
    .bind(turn.base)
    .bind(new.key.to_owned())
    .bind(new.fingerprint.to_owned())
    .bind(state)
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    Ok(found_on(conn, handoff).await?)
}
