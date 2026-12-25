//! Summaries of projects and workspaces (W4-28, plan
//! `docs/plans/parity/w4-28-summaries.md`). Mirrors the queries of TS
//! `services/summary-slots.ts`. A version is shown only to those who may
//! read every private task its writer could read, and every task that its
//! writer was told about.

use std::collections::BTreeSet;

use paperclip_domain::{IssuePriority, IssueStatus};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::resource_visibility::{
    ReadCondition, ReadScope, issue_read_condition, readable_issue_ids_on,
};
use super::task_workspace::TaskWorkspaceChange;
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, WakeAdmission, WakeupInput,
    case_revision_from, fmt_time, int, json_text, new_id, now, opt_text, parse_uuid, text,
};

/// The versions that a list shows.
const MOST_REVISIONS: i64 = 20;
/// The tasks of each kind that a task to write a summary names.
const MOST_TOLD: i64 = 12;

const ENDED: &str = "The task to write the summary ended without one.";

/// What a summary is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    Project,
    Overview,
    ProjectWorkspace,
    ExecutionWorkspace,
}

impl ScopeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Overview => "workspaces_overview",
            Self::ProjectWorkspace => "project_workspace",
            Self::ExecutionWorkspace => "execution_workspace",
        }
    }

    pub fn parse(said: &str) -> Option<Self> {
        [
            Self::Project,
            Self::Overview,
            Self::ProjectWorkspace,
            Self::ExecutionWorkspace,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == said)
    }

    /// The column of a task that says it belongs there.
    fn column(self) -> Option<&'static str> {
        match self {
            Self::Project => Some("project_id"),
            Self::Overview => None,
            Self::ProjectWorkspace => Some("project_workspace_id"),
            Self::ExecutionWorkspace => Some("execution_workspace_id"),
        }
    }
}

/// The place of a summary.
#[derive(Debug, Clone)]
pub struct SummaryPlace {
    pub company: Uuid,
    pub kind: ScopeKind,
    /// None for the overview only.
    pub scope_id: Option<Uuid>,
    pub key: String,
}

/// The project a place belongs to.
#[derive(Debug, Clone, Copy)]
pub struct PlaceProject {
    pub id: Uuid,
    pub is_private: bool,
}

#[derive(Debug, Clone)]
pub struct SummarySlot {
    pub id: Uuid,
    pub document: Option<Uuid>,
    /// The task that writes the next one, while a run is on it or to come.
    pub writing: Option<WritingTask>,
    pub last_generated_at: Option<String>,
    /// A task that is open, and that nobody works on any more.
    left: Option<Uuid>,
    told: BTreeSet<Uuid>,
    /// As it is shown to somebody who may read everything in it.
    shown: Value,
}

#[derive(Debug, Clone)]
pub struct WritingTask {
    pub id: Uuid,
    pub agent: Option<Uuid>,
    pub checkout_run: Option<Uuid>,
    pub execution_run: Option<Uuid>,
    shown: Value,
}

/// A task as it is named in the task to write a summary.
#[derive(Debug, Clone)]
pub struct ToldTask {
    pub id: Uuid,
    pub identifier: Option<String>,
    pub title: String,
    pub priority: String,
    pub updated_at: String,
}

/// The tasks of a place, by how they stand.
#[derive(Debug, Clone, Default)]
pub struct Told {
    pub blocked: Vec<ToldTask>,
    pub in_review: Vec<ToldTask>,
    pub in_progress: Vec<ToldTask>,
    pub done: Vec<ToldTask>,
}

/// What the task of a run says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunRules {
    /// It reads only what is open to everybody.
    pub reads_open_only: bool,
    /// What it changes in the files of its agent is saved.
    pub keeps_agent_files: bool,
}

/// A task for an agent that writes something for the pages. It is not in the
/// lists of tasks.
pub struct HiddenTask<'a> {
    pub id: Uuid,
    pub writer: Uuid,
    pub project: Option<Uuid>,
    pub title: &'a str,
    pub description: &'a str,
    /// Whether runs on it read only what is open to everybody.
    pub reads_open_only: bool,
    pub by: &'a IssueCreator,
    /// Why the agent is woken up.
    pub reason: &'a str,
    pub mutation: &'a str,
}

/// A new version of a text.
#[derive(Debug, Clone)]
pub struct NewText<'a> {
    pub writer: Uuid,
    pub run: Uuid,
    pub markdown: &'a str,
    pub title: Option<&'a str>,
    pub change_summary: Option<&'a str>,
}

/// A summary as it is written.
#[derive(Debug, Clone)]
pub struct NewSummary {
    pub task: Uuid,
    pub writer: Uuid,
    /// What the writer may read, with the person it works for.
    pub scope: ReadScope,
    pub run: Uuid,
    pub markdown: String,
    pub title: Option<String>,
    pub change_summary: Option<String>,
    /// The version it was written after.
    pub base: Option<Uuid>,
    pub model: Option<String>,
}

fn opt_id(row: &AnyRow, column: &str) -> StoreResult<Option<Uuid>> {
    opt_text(row, column)?
        .map(|id| parse_uuid(column, &id))
        .transpose()
}

fn slot_from(row: &AnyRow) -> StoreResult<SummarySlot> {
    let task = opt_id(row, "task_id")?;
    let status = opt_text(row, "task_status")?;
    let ended = matches!(status.as_deref(), None | Some("done" | "cancelled"));
    let works = !ended && status.as_deref() != Some("blocked") && int(row, "task_runs")? != 0;
    let writes = text(row, "status")? == "generating";
    let writing = match task {
        Some(id) if writes && works => {
            let agent = opt_id(row, "task_agent")?;
            Some(WritingTask {
                id,
                agent,
                checkout_run: opt_id(row, "task_checkout")?,
                execution_run: opt_id(row, "task_execution")?,
                shown: json!({
                    "id": id,
                    "identifier": opt_text(row, "task_identifier")?,
                    "title": opt_text(row, "task_title")?,
                    "status": status,
                    "assigneeAgentId": agent,
                }),
            })
        }
        _ => None,
    };
    let failed = writes && writing.is_none();
    let told = json_text(row, "told_issue_ids")?;
    let told = told.as_array().into_iter().flatten();
    let document = opt_id(row, "document_id")?;
    let last_generated_at = opt_text(row, "last_generated_at")?;
    Ok(SummarySlot {
        id: parse_uuid("id", &text(row, "id")?)?,
        document,
        left: task.filter(|_| writing.is_none() && !ended),
        told: told.filter_map(|id| id.as_str()?.parse().ok()).collect(),
        shown: json!({
            "id": text(row, "id")?,
            "companyId": text(row, "company_id")?,
            "scopeKind": text(row, "scope_kind")?,
            "scopeId": opt_text(row, "scope_id")?,
            "slotKey": text(row, "slot_key")?,
            "documentId": document,
            "status": if failed { "failed".to_owned() } else { text(row, "status")? },
            "failureReason": match failed {
                true => Some(ENDED.to_owned()),
                false => opt_text(row, "failure_reason")?,
            },
            "generatingIssueId": writing.as_ref().map(|task| task.id),
            "lastGeneratedAt": last_generated_at,
            "lastGeneratedByAgentId": opt_text(row, "last_generated_by_agent_id")?,
            "lastModel": opt_text(row, "last_model")?,
            "createdAt": text(row, "created_at")?,
            "updatedAt": text(row, "updated_at")?,
        }),
        writing,
        last_generated_at,
    })
}

async fn slot_on(
    conn: &mut AnyConnection,
    place: &SummaryPlace,
) -> StoreResult<Option<SummarySlot>> {
    let row = sqlx::query(
        "SELECT s.*, i.id AS task_id, i.identifier AS task_identifier, i.title AS task_title, \
         i.status AS task_status, i.assignee_agent_id AS task_agent, \
         i.checkout_run_id AS task_checkout, i.execution_run_id AS task_execution, \
         EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.issue_id = i.id \
           AND r.status IN ('queued', 'running', 'scheduled_retry')) AS task_runs \
         FROM summary_slots s LEFT JOIN issues i \
           ON i.id = s.generating_issue_id AND i.company_id = s.company_id \
         WHERE s.company_id = ? AND s.scope_kind = ? AND COALESCE(s.scope_id, '') = ? \
           AND s.slot_key = ?",
    )
    .bind(place.company.to_string())
    .bind(place.kind.as_str())
    .bind(place.scope_text())
    .bind(place.key.clone())
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(slot_from).transpose()
}

fn document_from(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "title": opt_text(row, "title")?,
        "format": text(row, "format")?,
        "body": text(row, "latest_body")?,
        "latestRevisionId": opt_text(row, "latest_revision_id")?,
        "latestRevisionNumber": int(row, "latest_revision_number")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "updatedByAgentId": opt_text(row, "updated_by_agent_id")?,
        "updatedByUserId": opt_text(row, "updated_by_user_id")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

impl SummaryPlace {
    fn scope_text(&self) -> String {
        self.scope_id.map(|id| id.to_string()).unwrap_or_default()
    }
}

impl Told {
    fn all(&self) -> impl Iterator<Item = &ToldTask> {
        [
            &self.blocked,
            &self.in_review,
            &self.in_progress,
            &self.done,
        ]
        .into_iter()
        .flatten()
    }
}

impl Store {
    pub async fn rules_of_run(&self, run: Uuid) -> StoreResult<RunRules> {
        let row = sqlx::query(
            "SELECT i.reads_open_only, i.keeps_agent_files FROM heartbeat_runs r \
             JOIN issues i ON i.id = r.issue_id WHERE r.id = ?",
        )
        .bind(run.to_string())
        .fetch_optional(self.pool())
        .await?;
        Ok(match &row {
            Some(row) => RunRules {
                reads_open_only: int(row, "reads_open_only")? != 0,
                keeps_agent_files: int(row, "keeps_agent_files")? != 0,
            },
            None => RunRules {
                reads_open_only: false,
                keeps_agent_files: true,
            },
        })
    }

    pub async fn summary_slot(&self, place: &SummaryPlace) -> StoreResult<Option<SummarySlot>> {
        let mut conn = self.pool().acquire().await?;
        slot_on(&mut conn, place).await
    }

    /// Whether `scope` may see what a place is about.
    pub async fn summary_place_readable(
        &self,
        place: &SummaryPlace,
        scope: &ReadScope,
    ) -> StoreResult<bool> {
        let Some(id) = place.scope_id else {
            return Ok(place.kind == ScopeKind::Overview);
        };
        match place.kind {
            ScopeKind::Overview => Ok(false),
            ScopeKind::ExecutionWorkspace => {
                self.execution_workspace_readable(place.company, scope, id)
                    .await
            }
            ScopeKind::Project | ScopeKind::ProjectWorkspace => {
                match self.summary_project(place).await? {
                    Some(project) => {
                        self.project_readable(place.company, scope, project.id)
                            .await
                    }
                    None => Ok(false),
                }
            }
        }
    }

    /// The project that a place belongs to, if it is there.
    pub async fn summary_project(&self, place: &SummaryPlace) -> StoreResult<Option<PlaceProject>> {
        let sql = match place.kind {
            ScopeKind::Overview => return Ok(None),
            ScopeKind::Project => {
                "SELECT p.id, p.visibility FROM projects p WHERE p.id = ? AND p.company_id = ?"
            }
            ScopeKind::ProjectWorkspace => {
                "SELECT p.id, p.visibility FROM project_workspaces w \
                 JOIN projects p ON p.id = w.project_id AND p.company_id = w.company_id \
                 WHERE w.id = ? AND w.company_id = ?"
            }
            ScopeKind::ExecutionWorkspace => {
                "SELECT p.id, p.visibility FROM execution_workspaces w \
                 JOIN projects p ON p.id = w.project_id AND p.company_id = w.company_id \
                 WHERE w.id = ? AND w.company_id = ?"
            }
        };
        let row = sqlx::query(sql)
            .bind(place.scope_text())
            .bind(place.company.to_string())
            .fetch_optional(self.pool())
            .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(PlaceProject {
            id: parse_uuid("id", &text(&row, "id")?)?,
            is_private: text(&row, "visibility")? != "open",
        }))
    }

    /// The newest versions of a document that `scope` may read.
    pub async fn readable_revisions(
        &self,
        company: Uuid,
        document: Option<Uuid>,
        scope: &ReadScope,
        most: i64,
    ) -> StoreResult<Vec<Value>> {
        let readable = revision_read_condition(scope);
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT r.* FROM document_revisions r WHERE r.document_id = ? AND r.company_id = ? \
             AND {} ORDER BY r.revision_number DESC LIMIT ?",
            readable.sql
        )))
        .bind(document.map(|id| id.to_string()))
        .bind(company.to_string());
        for value in readable.binds {
            query = query.bind(value);
        }
        let rows = query.bind(most).fetch_all(self.pool()).await?;
        rows.iter().map(case_revision_from).collect()
    }

    /// A document whose latest version `scope` may read.
    pub async fn readable_text(
        &self,
        company: Uuid,
        document: Option<Uuid>,
        scope: &ReadScope,
    ) -> StoreResult<Option<Value>> {
        let readable = revision_read_condition(scope);
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT d.* FROM documents d JOIN document_revisions r ON r.id = d.latest_revision_id \
             WHERE d.id = ? AND d.company_id = ? AND {}",
            readable.sql
        )))
        .bind(document.map(|id| id.to_string()))
        .bind(company.to_string());
        for value in readable.binds {
            query = query.bind(value);
        }
        let row = query.fetch_optional(self.pool()).await?;
        row.as_ref().map(document_from).transpose()
    }

    /// A slot with its text and the task that writes the next one, as far
    /// as `scope` may read them.
    pub async fn shown_summary(
        &self,
        company: Uuid,
        slot: &SummarySlot,
        scope: &ReadScope,
    ) -> StoreResult<Value> {
        let document = self.readable_text(company, slot.document, scope).await?;
        let mut shown = slot.shown.clone();
        if document.is_none() {
            shown["documentId"] = Value::Null;
        }
        let mut writing = Value::Null;
        if let Some(task) = &slot.writing {
            let ids = BTreeSet::from([task.id]);
            let readable = self.readable_issue_ids(company, scope, &ids).await?;
            if readable.is_empty() {
                shown["generatingIssueId"] = Value::Null;
            } else {
                writing = task.shown.clone();
            }
        }
        Ok(json!({ "slot": shown, "document": document, "generatingIssue": writing }))
    }

    /// The newest versions that `scope` may read.
    pub async fn summary_revisions(
        &self,
        company: Uuid,
        slot: &SummarySlot,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        self.readable_revisions(company, slot.document, scope, MOST_REVISIONS)
            .await
    }

    /// The tasks of a place, for the task to write its summary: only those
    /// that all who may read that task may read too. These are the members of
    /// `project` when it is private, else everybody. Done ones since `since`.
    pub async fn told_for_summary(
        &self,
        place: &SummaryPlace,
        project: Option<PlaceProject>,
        writer: Uuid,
        since: OffsetDateTime,
    ) -> StoreResult<Told> {
        let private = project.filter(|project| project.is_private);
        let scope = match private {
            Some(_) => ReadScope::Agent {
                agent_id: writer,
                on_behalf_of: None,
            },
            None => ReadScope::User(String::new()),
        };
        let mut told = Told::default();
        for (status, since, group) in [
            ("blocked", None, &mut told.blocked),
            ("in_review", None, &mut told.in_review),
            ("in_progress", None, &mut told.in_progress),
            ("done", Some(since), &mut told.done),
        ] {
            let mut query = String::from(
                "SELECT i.id, i.identifier, i.title, i.priority, i.updated_at FROM issues i \
                 WHERE i.company_id = ? AND i.hidden_at IS NULL AND i.status = ? \
                 AND i.updated_at >= ? AND i.conversation_user_id IS NULL",
            );
            let mut binds = vec![
                place.company.to_string(),
                status.to_owned(),
                since.map(fmt_time).unwrap_or_default(),
            ];
            if let (Some(column), Some(id)) = (place.kind.column(), place.scope_id) {
                query.push_str(&format!(" AND i.{column} = ?"));
                binds.push(id.to_string());
            }
            if let Some(project) = private {
                query.push_str(" AND i.project_id = ?");
                binds.push(project.id.to_string());
            }
            let readable = issue_read_condition("i", &scope);
            query.push_str(&format!(
                " AND {} ORDER BY i.updated_at DESC, i.id LIMIT {MOST_TOLD}",
                readable.sql
            ));
            binds.extend(readable.binds);
            let mut query = sqlx::query(sqlx::AssertSqlSafe(query));
            for value in binds {
                query = query.bind(value);
            }
            for row in &query.fetch_all(self.pool()).await? {
                group.push(ToldTask {
                    id: parse_uuid("id", &text(row, "id")?)?,
                    identifier: opt_text(row, "identifier")?,
                    title: text(row, "title")?,
                    priority: text(row, "priority")?,
                    updated_at: text(row, "updated_at")?,
                });
            }
        }
        Ok(told)
    }

    /// Save the task to write a summary, and start it. False when another
    /// one is being worked on, which stays. One that nobody works on any
    /// more is cancelled.
    pub async fn start_summary(
        &self,
        place: &SummaryPlace,
        task: &HiddenTask<'_>,
        told: &Told,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_tree_write(place.company).await?;
        let slot = slot_on(&mut tx, place).await?;
        if slot.as_ref().is_some_and(|slot| slot.writing.is_some()) {
            return Ok(false);
        }
        if let Some(left) = slot.and_then(|slot| slot.left) {
            cancel_on(&mut tx, left).await?;
        }
        self.give_hidden_task_on(&mut tx, place.company, task)
            .await?;
        let stamp = fmt_time(now());
        let told: Vec<Uuid> = told.all().map(|task| task.id).collect();
        sqlx::query(
            "INSERT INTO summary_slots (id, company_id, scope_kind, scope_id, slot_key, status, \
             generating_issue_id, told_issue_ids, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'generating', ?, ?, ?, ?) \
             ON CONFLICT (company_id, scope_kind, COALESCE(scope_id, ''), slot_key) \
             DO UPDATE SET status = 'generating', failure_reason = NULL, \
             generating_issue_id = excluded.generating_issue_id, \
             told_issue_ids = excluded.told_issue_ids, updated_at = excluded.updated_at",
        )
        .bind(new_id().to_string())
        .bind(place.company.to_string())
        .bind(place.kind.as_str())
        .bind(place.scope_id.map(|id| id.to_string()))
        .bind(place.key.clone())
        .bind(task.id.to_string())
        .bind(json!(told).to_string())
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Make a task that is not in the lists, and wake its agent up for it.
    pub(super) async fn give_hidden_task_on(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        new: &HiddenTask<'_>,
    ) -> StoreResult<()> {
        let issue = NewIssue {
            project_id: new.project,
            goal_id: None,
            parent_id: None,
            title: new.title.to_owned(),
            description: Some(new.description.to_owned()),
            priority: IssuePriority::Medium,
            assignee_agent_id: Some(new.writer),
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        // It changes no files, so it gets no worktree of its own.
        let by = IssueCreator {
            workspace: TaskWorkspaceChange {
                preference: Some(Some("agent_default".to_owned())),
                ..TaskWorkspaceChange::default()
            },
            ..new.by.clone()
        };
        Self::create_issue_in_tx(conn, company, new.id, &issue, &by, None).await?;
        sqlx::query(
            "UPDATE issues SET status = 'todo', hidden_at = ?, reads_open_only = ?, \
             keeps_agent_files = 0 WHERE id = ?",
        )
        .bind(fmt_time(now()))
        .bind(i64::from(new.reads_open_only))
        .bind(new.id.to_string())
        .execute(&mut *conn)
        .await?;
        let agent = by.agent_id.map(|id| id.to_string());
        let (actor_type, actor_id) = match (&agent, &by.user_id) {
            (Some(agent), _) => (Some("agent"), Some(agent.as_str())),
            (None, Some(user)) => (Some("user"), Some(user.as_str())),
            (None, None) => (None, None),
        };
        let wake = WakeupInput {
            company_id: company,
            agent_id: new.writer,
            issue_id: Some(new.id),
            source: "assignment",
            trigger_detail: None,
            payload: &json!({
                "issueId": new.id,
                "reason": new.reason,
                "mutation": new.mutation,
            }),
            idempotency_key: None,
            actor_type,
            actor_id,
        };
        self.enqueue_wakeup_inner(conn, &wake, WakeAdmission::Normal)
            .await?;
        Ok(())
    }

    /// Save a summary, with the tasks that its writer knew of. The caller has
    /// checked who writes it. Returns the version.
    pub async fn save_summary(&self, place: &SummaryPlace, new: &NewSummary) -> StoreResult<Value> {
        let superseded =
            || StoreError::Conflict("Summary generation was superseded by a newer task".to_owned());
        let company = place.company;
        let known = self.all_readable_issue_ids(company, &new.scope).await?;

        let mut tx = self.begin_write().await?;
        let slot = slot_on(&mut tx, place).await?.ok_or_else(superseded)?;
        let runs = |task: &WritingTask| {
            task.id == new.task
                && task.agent == Some(new.writer)
                && [task.checkout_run, task.execution_run].contains(&Some(new.run))
        };
        if !slot.writing.as_ref().is_some_and(runs) {
            return Err(superseded());
        }
        let latest: Option<Option<String>> = sqlx::query_scalar(
            "SELECT latest_revision_id FROM documents WHERE id = ? AND company_id = ?",
        )
        .bind(slot.document.map(|id| id.to_string()))
        .bind(company.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let latest = latest.flatten();
        if let (Some(base), Some(latest)) = (new.base, latest)
            && base.to_string() != latest
        {
            return Err(StoreError::Conflict(
                "Summary was updated by someone else".to_owned(),
            ));
        }
        // It may repeat what the last one was told, as far as that was open.
        // Also if that is private by now: the run may have read it before.
        let repeated: Vec<String> = sqlx::query_scalar(
            "SELECT s.issue_id FROM document_revision_sources s \
             JOIN documents d ON d.latest_revision_id = s.revision_id \
             JOIN issues i ON i.id = s.issue_id WHERE d.id = ? AND s.was_private = 0",
        )
        .bind(slot.document.map(|id| id.to_string()))
        .fetch_all(&mut *tx)
        .await?;
        let mut told = slot.told.clone();
        for id in &repeated {
            told.insert(parse_uuid("issue_id", id)?);
        }
        let text = NewText {
            writer: new.writer,
            run: new.run,
            markdown: &new.markdown,
            title: new.title.as_deref(),
            change_summary: new.change_summary.as_deref(),
        };
        let (document, revision) = save_text_on(&mut tx, company, slot.document, &text).await?;

        let mut sources: BTreeSet<Uuid> = known.union(&told).copied().collect();
        // Its own task holds no more than what it was told.
        sources.remove(&new.task);
        let everybody = ReadScope::User(String::new());
        let open = readable_issue_ids_on(&mut tx, company, &everybody, &sources).await?;
        sources.retain(|id| !open.contains(id) || told.contains(id));
        note_sources_on(&mut tx, revision, &sources, &open).await?;

        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE summary_slots SET document_id = ?, status = 'idle', failure_reason = NULL, \
             generating_issue_id = NULL, told_issue_ids = '[]', last_generated_at = ?, \
             last_generated_by_agent_id = ?, last_model = ?, updated_at = ? WHERE id = ?",
        )
        .bind(document.to_string())
        .bind(stamp.clone())
        .bind(new.writer.to_string())
        .bind(new.model.clone())
        .bind(stamp)
        .bind(slot.id.to_string())
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query("SELECT * FROM document_revisions WHERE id = ?")
            .bind(revision.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let shown = case_revision_from(&row)?;
        tx.commit().await?;
        Ok(shown)
    }
}

/// Nobody works on this task any more.
pub(super) async fn cancel_on(conn: &mut AnyConnection, task: Uuid) -> StoreResult<()> {
    let at = now();
    let status = IssueStatus::Cancelled;
    Store::write_issue_status(conn, task, status, Some(at), &fmt_time(at)).await
}

/// Save a text as the newest version of its document, which is made if there
/// is none. Returns the document and the version.
pub(super) async fn save_text_on(
    conn: &mut AnyConnection,
    company: Uuid,
    document: Option<Uuid>,
    new: &NewText<'_>,
) -> StoreResult<(Uuid, Uuid)> {
    let stamp = fmt_time(now());
    let (company, writer) = (company.to_string(), new.writer.to_string());
    let last: Option<i64> = sqlx::query_scalar(
        "SELECT latest_revision_number FROM documents WHERE id = ? AND company_id = ?",
    )
    .bind(document.map(|id| id.to_string()))
    .bind(company.clone())
    .fetch_optional(&mut *conn)
    .await?;
    let (id, number) = match (document, last) {
        (Some(id), Some(last)) => (id, last + 1),
        _ => (new_id(), 1),
    };
    if number == 1 {
        sqlx::query(
            "INSERT INTO documents (id, company_id, format, latest_body, \
             latest_revision_number, created_by_agent_id, created_at, updated_at) \
             VALUES (?, ?, 'markdown', '', 0, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company.clone())
        .bind(writer.clone())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *conn)
        .await?;
    }
    let revision = new_id();
    sqlx::query(
        "INSERT INTO document_revisions (id, company_id, document_id, revision_number, title, \
         format, body, change_summary, created_by_agent_id, created_by_run_id, created_at) \
         VALUES (?, ?, ?, ?, ?, 'markdown', ?, ?, ?, ?, ?)",
    )
    .bind(revision.to_string())
    .bind(company)
    .bind(id.to_string())
    .bind(number)
    .bind(new.title.map(str::to_owned))
    .bind(new.markdown.to_owned())
    .bind(new.change_summary.map(str::to_owned))
    .bind(writer.clone())
    .bind(new.run.to_string())
    .bind(stamp.clone())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE documents SET title = ?, format = 'markdown', latest_body = ?, \
         latest_revision_id = ?, latest_revision_number = ?, updated_by_agent_id = ?, \
         updated_by_user_id = NULL, updated_at = ? WHERE id = ?",
    )
    .bind(new.title.map(str::to_owned))
    .bind(new.markdown.to_owned())
    .bind(revision.to_string())
    .bind(number)
    .bind(writer)
    .bind(stamp)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    Ok((id, revision))
}

/// Keep what the writer of a version knew of. `open` is what everybody may
/// read.
pub(super) async fn note_sources_on(
    conn: &mut AnyConnection,
    revision: Uuid,
    sources: &BTreeSet<Uuid>,
    open: &BTreeSet<Uuid>,
) -> StoreResult<()> {
    for source in sources {
        sqlx::query(
            "INSERT INTO document_revision_sources (revision_id, issue_id, was_private) \
             VALUES (?, ?, ?)",
        )
        .bind(revision.to_string())
        .bind(source.to_string())
        .bind(i64::from(!open.contains(source)))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Whether `scope` may read what the version `r` was written from.
fn revision_read_condition(scope: &ReadScope) -> ReadCondition {
    let issue = issue_read_condition("i", scope);
    let gone = match scope {
        ReadScope::Admin(_) | ReadScope::System => "FALSE",
        _ => "s.was_private = 1",
    };
    ReadCondition {
        sql: format!(
            "NOT EXISTS (SELECT 1 FROM document_revision_sources s \
             LEFT JOIN issues i ON i.id = s.issue_id WHERE s.revision_id = r.id \
             AND CASE WHEN i.id IS NULL THEN {gone} ELSE NOT {} END)",
            issue.sql
        ),
        binds: issue.binds,
    }
}
