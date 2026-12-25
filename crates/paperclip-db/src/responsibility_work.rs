//! The work under a responsibility: filing it, taking it out, handing it to
//! an agent, and what ran for it (W4-30, W4-08; TS
//! `services/responsibilities.ts`, `services/responsibility-runs.ts`). Plan:
//! `docs/plans/parity/w4-30-responsibility-work.md`.

use paperclip_domain::{Issue, IssuePriority};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::resource_visibility::{
    ReadCondition, ReadScope, issue_read_condition, project_read_condition,
};
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, fmt_time, new_id, now, opt_text,
    responsibility_link_from, text,
};

const LINK: &str =
    "id, company_id, responsibility_id, project_id, issue_id, routine_id, skill_id, created_at";

/// The routines under a responsibility, filed there or in a project that is.
/// Takes its id twice.
pub(crate) const MEMBER_ROUTINES: &str = "SELECT ro.id FROM responsibility_links l \
       JOIN routines ro ON ro.id = l.routine_id AND ro.company_id = l.company_id \
       WHERE l.responsibility_id = ? \
     UNION SELECT ro.id FROM responsibility_links l \
       JOIN routines ro ON ro.project_id = l.project_id AND ro.company_id = l.company_id \
       WHERE l.responsibility_id = ?";

/// The tasks under a responsibility in the same way. Takes its id twice.
pub(crate) const MEMBER_TASKS: &str = "SELECT l.issue_id AS id FROM responsibility_links l \
       WHERE l.responsibility_id = ? AND l.issue_id IS NOT NULL \
     UNION SELECT t.id FROM responsibility_links l \
       JOIN issues t ON t.project_id = l.project_id AND t.company_id = l.company_id \
       WHERE l.responsibility_id = ?";

/// What can be filed under a responsibility in one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkKind {
    Project,
    Task,
    Routine,
    Skill,
}

impl WorkKind {
    pub(crate) fn column(self) -> &'static str {
        match self {
            Self::Project => "project_id",
            Self::Task => "issue_id",
            Self::Routine => "routine_id",
            Self::Skill => "skill_id",
        }
    }

    /// As the activity log says it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Task => "issue",
            Self::Routine => "routine",
            Self::Skill => "skill",
        }
    }

    /// By the name that [`Self::as_str`] gives it.
    pub fn named(name: &str) -> Option<Self> {
        let kinds = [Self::Project, Self::Task, Self::Routine, Self::Skill];
        kinds.into_iter().find(|kind| kind.as_str() == name)
    }

    pub(crate) fn table(self) -> &'static str {
        match self {
            Self::Project => "projects",
            Self::Task => "issues",
            Self::Routine => "routines",
            Self::Skill => "company_skills",
        }
    }

    fn missing(self) -> StoreError {
        let name = match self {
            Self::Project => "Project",
            Self::Task => "Task",
            Self::Routine => "Routine",
            Self::Skill => "Skill",
        };
        StoreError::NotFound(format!("{name} not found"))
    }
}

/// From where filed work is taken out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveFrom {
    Nowhere,
    One(Uuid),
    /// Every other one of the same person that is proposed or active.
    All,
}

#[derive(Debug, Default)]
pub struct Filed {
    /// Each link, and whether it is new.
    pub filed: Vec<(Value, bool)>,
    pub unfiled: Vec<Value>,
}

/// A task for an agent under a responsibility.
#[derive(Debug, Clone)]
pub struct Delegation<'a> {
    pub responsibility: Uuid,
    pub project: Option<Uuid>,
    pub title: &'a str,
    pub description: &'a str,
    pub agent: Uuid,
    /// The agent runs the responsibility from now on.
    pub takes_over: bool,
    pub by: &'a IssueCreator,
}

impl Store {
    /// Make a task for an agent and file it, in one step. Returns it with the
    /// link. The responsibility has to be active still.
    pub async fn delegate_responsibility(
        &self,
        company: Uuid,
        new: &Delegation<'_>,
    ) -> StoreResult<(Issue, Value)> {
        let id = new_id();
        let issue = NewIssue {
            project_id: new.project,
            goal_id: None,
            parent_id: None,
            title: new.title.to_owned(),
            description: Some(new.description.to_owned()),
            priority: IssuePriority::Medium,
            assignee_agent_id: Some(new.agent),
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let responsibility = new.responsibility.to_string();
        let mut tx = self.begin_tree_write(company).await?;
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM responsibilities WHERE id = ? AND company_id = ?",
        )
        .bind(responsibility.clone())
        .bind(company.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if status.as_deref() != Some("active") {
            return Err(StoreError::Conflict(
                "The responsibility is not active any more".to_owned(),
            ));
        }
        Self::create_issue_in_tx(&mut tx, company, id, &issue, new.by, None).await?;
        sqlx::query("UPDATE issues SET status = 'todo' WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        let link = link_on(&mut tx, company, new.responsibility, WorkKind::Task, id).await?;
        if new.takes_over {
            sqlx::query(
                "UPDATE responsibilities SET run_by_agent_id = ?, updated_at = ? \
                 WHERE id = ? AND COALESCE(run_by_agent_id, '') <> ?",
            )
            .bind(new.agent.to_string())
            .bind(fmt_time(now()))
            .bind(responsibility)
            .bind(new.agent.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok((self.get_issue(id).await?, link.0))
    }

    /// The newest runs on the tasks under a responsibility, and on those that
    /// its routines made. Only for tasks that `scope` may read.
    pub async fn responsibility_runs(
        &self,
        company: Uuid,
        responsibility: Uuid,
        scope: &ReadScope,
        limit: i64,
    ) -> StoreResult<Vec<Value>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "WITH member_routines (id) AS ({MEMBER_ROUTINES}), \
             member_tasks (id) AS ({MEMBER_TASKS} \
               UNION SELECT rr.linked_issue_id FROM member_routines m \
                 CROSS JOIN routine_runs rr \
                 WHERE rr.routine_id = m.id AND rr.company_id = ? \
                   AND rr.linked_issue_id IS NOT NULL) \
             SELECT n.*, \
               (SELECT rr.routine_id FROM routine_runs rr \
                  WHERE rr.linked_issue_id = n.issue_id AND rr.company_id || '' = ? \
                    AND rr.routine_id IN (SELECT id FROM member_routines) \
                  ORDER BY rr.triggered_at DESC, rr.id DESC LIMIT 1) AS routine_id \
             FROM (SELECT r.id, r.agent_id, r.status, r.created_at, r.started_at, \
                 r.finished_at, i.id AS issue_id, i.identifier, i.title \
               FROM member_tasks t CROSS JOIN issues i CROSS JOIN heartbeat_runs r \
               WHERE i.id = t.id AND i.company_id = ? AND r.issue_id = i.id \
                 AND r.company_id = i.company_id AND i.hidden_at IS NULL AND {} \
               ORDER BY r.created_at DESC, r.id DESC LIMIT ?) n \
             ORDER BY n.created_at DESC, n.id DESC",
            readable.sql
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for _ in 0..4 {
            query = query.bind(responsibility.to_string());
        }
        for _ in 0..3 {
            query = query.bind(company.to_string());
        }
        for value in readable.binds {
            query = query.bind(value);
        }
        let rows = query.bind(limit).fetch_all(self.pool()).await?;
        let run = |row: &AnyRow| {
            Ok(json!({
                "id": text(row, "id")?,
                "agentId": text(row, "agent_id")?,
                "status": text(row, "status")?,
                "createdAt": text(row, "created_at")?,
                "startedAt": opt_text(row, "started_at")?,
                "finishedAt": opt_text(row, "finished_at")?,
                "issue": {
                    "id": text(row, "issue_id")?,
                    "identifier": opt_text(row, "identifier")?,
                    "title": text(row, "title")?,
                },
                "routineId": opt_text(row, "routine_id")?,
            }))
        };
        rows.iter().map(run).collect()
    }
}

/// File work under a responsibility, and with `from` take it out there.
/// Nothing changes when `scope` may not read one of the things.
pub(crate) async fn file_on(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: Uuid,
    work: &[(WorkKind, Uuid)],
    from: MoveFrom,
    scope: &ReadScope,
) -> StoreResult<Filed> {
    let mut done = Filed::default();
    for (kind, id) in work {
        assert_readable_on(conn, company, *kind, *id, scope).await?;
        let link = link_on(conn, company, responsibility, *kind, *id).await?;
        done.filed.push(link);
    }
    let sources = match from {
        MoveFrom::Nowhere => Vec::new(),
        MoveFrom::One(id) => vec![id.to_string()],
        MoveFrom::All => {
            sqlx::query_scalar(
                "SELECT o.id FROM responsibilities r JOIN responsibilities o \
                   ON o.company_id = r.company_id AND o.owner_user_id = r.owner_user_id \
                 WHERE r.id = ? AND r.company_id = ? AND o.id <> r.id \
                   AND o.status IN ('proposed', 'active') ORDER BY o.id",
            )
            .bind(responsibility.to_string())
            .bind(company.to_string())
            .fetch_all(&mut *conn)
            .await?
        }
    };
    let own = responsibility.to_string();
    for source in sources.iter().filter(|id| **id != own) {
        let gone = unfile_on(conn, company, source, work).await?;
        done.unfiled.extend(gone);
    }
    Ok(done)
}

/// Take work out of a responsibility. What is not filed there is skipped.
pub(crate) async fn unfile_on(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: &str,
    work: &[(WorkKind, Uuid)],
) -> StoreResult<Vec<Value>> {
    let mut unfiled = Vec::new();
    for (kind, id) in work {
        unfiled.extend(unlink_on(conn, company, responsibility, *kind, *id).await?);
    }
    Ok(unfiled)
}

pub(crate) async fn assert_readable_on(
    conn: &mut AnyConnection,
    company: Uuid,
    kind: WorkKind,
    id: Uuid,
    scope: &ReadScope,
) -> StoreResult<()> {
    let readable = match kind {
        WorkKind::Project => project_read_condition("x", scope),
        WorkKind::Task => {
            let readable = issue_read_condition("x", scope);
            let sql = format!("x.hidden_at IS NULL AND {}", readable.sql);
            let binds = readable.binds;
            ReadCondition { sql, binds }
        }
        // Everybody in the company sees its routines. Who sees a skill is for
        // the caller to say.
        WorkKind::Routine | WorkKind::Skill => ReadCondition {
            sql: "TRUE".to_owned(),
            binds: Vec::new(),
        },
    };
    let sql = format!(
        "SELECT x.id FROM {} x WHERE x.id = ? AND x.company_id = ? AND {}",
        kind.table(),
        readable.sql
    );
    let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
        .bind(id.to_string())
        .bind(company.to_string());
    for value in readable.binds {
        query = query.bind(value);
    }
    match query.fetch_optional(&mut *conn).await? {
        Some(_) => Ok(()),
        None => Err(kind.missing()),
    }
}

/// The link, and whether it is new.
pub(crate) async fn link_on(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: Uuid,
    kind: WorkKind,
    id: Uuid,
) -> StoreResult<(Value, bool)> {
    let column = kind.column();
    let insert = format!(
        "INSERT INTO responsibility_links (id, company_id, responsibility_id, {column}, \
         created_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT DO NOTHING"
    );
    let done = sqlx::query(sqlx::AssertSqlSafe(insert))
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(responsibility.to_string())
        .bind(id.to_string())
        .bind(fmt_time(now()))
        .execute(&mut *conn)
        .await?;
    let select = format!(
        "SELECT {LINK} FROM responsibility_links WHERE responsibility_id = ? AND {column} = ?"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(select))
        .bind(responsibility.to_string())
        .bind(id.to_string())
        .fetch_one(&mut *conn)
        .await?;
    Ok((responsibility_link_from(&row)?, done.rows_affected() > 0))
}

async fn unlink_on(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: &str,
    kind: WorkKind,
    id: Uuid,
) -> StoreResult<Option<Value>> {
    let sql = format!(
        "DELETE FROM responsibility_links WHERE responsibility_id = ? AND {} = ? \
         AND company_id = ? RETURNING {LINK}",
        kind.column()
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(responsibility.to_owned())
        .bind(id.to_string())
        .bind(company.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(responsibility_link_from).transpose()
}
