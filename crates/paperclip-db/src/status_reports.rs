//! How a responsibility stands, in the words of the agent with the best view
//! of it or of its person (W4-27, W4-09; TS
//! `services/responsibility-status-reports.ts`,
//! `services/responsibility-status-reporter.ts`). Plan:
//! `docs/plans/parity/w4-27-status-reports.md`.

use std::collections::{HashMap, HashSet};

use paperclip_domain::{Issue, IssuePriority};
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::dashboard_talks::reader_of;
use super::resource_visibility::{
    ReadCondition, ReadScope, issue_read_condition, project_read_condition,
};
use super::responsibility_work::{MEMBER_ROUTINES, MEMBER_TASKS};
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, fmt_time, int, new_id, now, opt_text,
    parse_uuid, text,
};

/// So many reports are shown.
pub const HISTORY: i64 = 10;
/// So much of the work is told to who writes a report.
const MOST_OPEN: i64 = 8;
const MOST_DONE: i64 = 5;

const REPORT: &str = "s.status, s.message, s.detail, s.agent_id, s.user_id, s.created_at";

/// A request that no report has answered. Of one responsibility, `r`.
const IS_ASKED: &str = "EXISTS (SELECT 1 FROM issues q WHERE q.company_id = r.company_id \
       AND q.origin_kind = 'responsibility_status_update' AND q.origin_id = r.id \
       AND q.status NOT IN ('done', 'cancelled') \
       AND NOT EXISTS (SELECT 1 FROM responsibility_status_reports a \
         WHERE a.responsibility_id = r.id AND a.created_at >= q.created_at))";

#[derive(Debug, Clone)]
pub struct Report {
    pub status: String,
    pub message: String,
    pub detail: Option<String>,
    /// Who wrote it: one of the two, or neither when the agent is gone.
    pub agent: Option<String>,
    pub user: Option<String>,
    pub at: String,
}

fn report_from(row: &AnyRow) -> StoreResult<Report> {
    Ok(Report {
        status: text(row, "status")?,
        message: text(row, "message")?,
        detail: opt_text(row, "detail")?,
        agent: opt_text(row, "agent_id")?,
        user: opt_text(row, "user_id")?,
        at: text(row, "created_at")?,
    })
}

#[derive(Debug)]
pub struct NewReport<'a> {
    pub status: &'a str,
    pub message: &'a str,
    pub detail: Option<&'a str>,
    pub agent: Option<Uuid>,
    /// Who wrote it when no agent did.
    pub user: Option<&'a str>,
}

/// Why an agent reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// It does the most there.
    WorksUnder,
    /// Nobody works there, and it is at the top of the organization.
    TopAgent,
    /// Nobody is at the top either.
    FirstAgent,
}

impl Basis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorksUnder => "works_under",
            Self::TopAgent => "top_agent",
            Self::FirstAgent => "first_agent",
        }
    }
}

/// How one responsibility stands.
#[derive(Debug, Clone)]
pub struct Standing {
    pub id: String,
    pub reporter: Option<(String, Basis)>,
    pub latest: Option<Report>,
    /// An update was asked for, and no report was written since.
    pub is_asked: bool,
}

/// Which responsibilities of a person.
#[derive(Debug, Clone, Copy)]
pub enum Which {
    Active,
    One(Uuid),
}

/// An agent that takes work, the oldest first.
#[derive(Debug, Clone)]
struct Worker {
    id: String,
    is_ceo: bool,
    has_manager: bool,
}

/// What an agent does under a responsibility.
#[derive(Debug, Clone, Default)]
struct Share {
    agent: String,
    /// Open tasks, routines, and projects that it leads.
    items: i64,
    runs_it: bool,
    last: Option<String>,
}

impl Share {
    fn score(&self) -> i64 {
        self.items + i64::from(self.runs_it)
    }
}

/// Who writes how a responsibility stands: of those that take work, the agent
/// that does the most there, then the one whose work changed last, then the
/// one that runs it, then the oldest. Without one, who is at the top.
fn reporter(shares: &[Share], workers: &[Worker]) -> Option<(String, Basis)> {
    let age = |share: &Share| workers.iter().position(|one| one.id == share.agent);
    let working = shares
        .iter()
        .filter(|share| share.score() > 0)
        .filter_map(|share| Some((share, age(share)?)));
    let most = working.min_by(|(one, first), (other, second)| {
        let by = |share: &Share| (share.score(), share.last.clone(), share.runs_it);
        by(other).cmp(&by(one)).then(first.cmp(second))
    });
    if let Some((share, _)) = most {
        return Some((share.agent.clone(), Basis::WorksUnder));
    }
    let top = workers.iter().find(|one| one.is_ceo && !one.has_manager);
    let top = top.or_else(|| workers.iter().find(|one| !one.has_manager));
    match top {
        Some(top) => Some((top.id.clone(), Basis::TopAgent)),
        None => Some((workers.first()?.id.clone(), Basis::FirstAgent)),
    }
}

/// An agent as the organization has it.
struct Placed {
    id: String,
    status: String,
    is_ceo: bool,
    manager: Option<String>,
}

/// Those that take work: not paused, gone or waiting to be hired, and with no
/// manager who is gone, missing, or below them (TS `getAgentWorkEligibility`).
fn workers_of(agents: &[Placed]) -> Vec<Worker> {
    let by_id: HashMap<&str, &Placed> = agents.iter().map(|one| (one.id.as_str(), one)).collect();
    let is_placed = |agent: &Placed| {
        let mut seen = HashSet::from([agent.id.as_str()]);
        let mut next = agent.manager.as_deref();
        while let Some(id) = next {
            let Some(manager) = by_id.get(id) else {
                return false;
            };
            if manager.status == "terminated" || !seen.insert(id) {
                return false;
            }
            next = manager.manager.as_deref();
        }
        true
    };
    let working = agents.iter().filter(|agent| {
        let is_working = matches!(
            agent.status.as_str(),
            "active" | "idle" | "running" | "error"
        );
        is_working && is_placed(agent)
    });
    let worker = |agent: &Placed| Worker {
        id: agent.id.clone(),
        is_ceo: agent.is_ceo,
        has_manager: agent.manager.is_some(),
    };
    working.map(worker).collect()
}

#[derive(Debug)]
pub struct TaskFact {
    pub identifier: Option<String>,
    pub title: String,
    pub status: String,
    pub assignee: Option<String>,
    /// When it changed last, or was done.
    pub at: String,
}

#[derive(Debug)]
pub struct ProjectFact {
    pub name: String,
    pub status: String,
    pub target: Option<String>,
}

#[derive(Debug)]
pub struct RoutineFact {
    pub title: String,
    pub status: String,
    pub assignee: Option<String>,
}

/// The work under a responsibility, as far as its reporter may read it.
#[derive(Debug, Default)]
pub struct Facts {
    pub open: Vec<TaskFact>,
    pub open_in_all: i64,
    pub done: Vec<TaskFact>,
    pub projects: Vec<ProjectFact>,
    pub routines: Vec<RoutineFact>,
}

/// What a task is about, for what its agent is told.
#[derive(Debug)]
pub struct Purpose {
    pub origin: String,
    pub origin_id: Option<String>,
    pub personal_to: Option<String>,
    pub is_standard: bool,
    pub is_private: bool,
}

/// What came of asking for an update.
#[derive(Debug)]
pub enum Asked {
    /// One is asked for already.
    Already,
    /// It is not active any more.
    NotActive,
    New(Box<Issue>),
}

fn bound<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments>,
    values: impl IntoIterator<Item = String>,
) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments> {
    for value in values {
        query = query.bind(value);
    }
    query
}

impl Store {
    /// The agents of a company that take work, the oldest first.
    pub async fn working_agents(&self, company: Uuid) -> StoreResult<Vec<Uuid>> {
        let workers = self.workers(company).await?;
        let ids = workers.iter().map(|worker| parse_uuid("id", &worker.id));
        ids.collect()
    }

    async fn workers(&self, company: Uuid) -> StoreResult<Vec<Worker>> {
        let rows = sqlx::query(
            "SELECT id, status, role, reports_to FROM agents WHERE company_id = ? \
             ORDER BY created_at, id",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        let placed = |row: &AnyRow| {
            Ok(Placed {
                id: text(row, "id")?,
                status: text(row, "status")?,
                is_ceo: opt_text(row, "role")?.as_deref() == Some("ceo"),
                manager: opt_text(row, "reports_to")?,
            })
        };
        let placed: Vec<Placed> = rows.iter().map(placed).collect::<StoreResult<_>>()?;
        Ok(workers_of(&placed))
    }

    /// The agent that a new conversation about a dashboard is with: the one at
    /// the top, else the oldest. `None` when none takes work.
    pub async fn dashboard_talk_agent(&self, company: Uuid) -> StoreResult<Option<Uuid>> {
        let agent = reporter(&[], &self.workers(company).await?);
        agent.map(|(id, _)| parse_uuid("id", &id)).transpose()
    }

    /// The agents that a new conversation about a responsibility may be with,
    /// the best one first: who runs it, then the one that a conversation about
    /// a dashboard is with, then the others by their age. All take work.
    pub async fn bar_talk_agents(
        &self,
        company: Uuid,
        runs_it: Option<Uuid>,
    ) -> StoreResult<Vec<Uuid>> {
        let mut workers = self.workers(company).await?;
        let runs_it = runs_it.map(|id| id.to_string());
        let usual = reporter(&[], &workers).map(|(id, _)| id);
        // The order of those that are alike stays.
        workers.sort_by_key(|worker| {
            let is = |id: &Option<String>| id.as_ref() == Some(&worker.id);
            (!is(&runs_it), !is(&usual))
        });
        let ids = workers.iter().map(|worker| parse_uuid("id", &worker.id));
        ids.collect()
    }

    /// How responsibilities of a person stand, in their order.
    pub async fn standings(
        &self,
        company: Uuid,
        owner: &str,
        which: Which,
    ) -> StoreResult<Vec<Standing>> {
        let (chosen, last) = match which {
            Which::Active => ("r.status = ?", "active".to_owned()),
            Which::One(id) => ("r.id = ?", id.to_string()),
        };
        let chosen = format!("r.company_id = ? AND r.owner_user_id = ? AND {chosen}");
        let binds = [company.to_string(), owner.to_owned(), last];
        let sql = format!(
            "SELECT r.id, r.run_by_agent_id, \
               CAST(CASE WHEN {IS_ASKED} THEN 1 ELSE 0 END AS BIGINT) AS is_asked, \
               s.id AS report, {REPORT} \
             FROM responsibilities r LEFT JOIN responsibility_status_reports s ON s.id = ( \
               SELECT n.id FROM responsibility_status_reports n WHERE n.responsibility_id = r.id \
               ORDER BY n.created_at DESC, n.id DESC LIMIT 1) \
             WHERE {chosen} ORDER BY r.sort_order, r.created_at, r.id"
        );
        let rows = bound(sqlx::query(sqlx::AssertSqlSafe(sql)), binds.clone())
            .fetch_all(self.pool())
            .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut shares = self.shares(&chosen, &binds).await?;
        let workers = self.workers(company).await?;
        let mut standings = Vec::with_capacity(rows.len());
        for row in &rows {
            let id = text(row, "id")?;
            let mut its = shares.remove(&id).unwrap_or_default();
            if let Some(agent) = opt_text(row, "run_by_agent_id")? {
                match its.iter_mut().find(|share| share.agent == agent) {
                    Some(share) => share.runs_it = true,
                    None => its.push(Share {
                        agent,
                        runs_it: true,
                        ..Share::default()
                    }),
                }
            }
            let latest = opt_text(row, "report")?.map(|_| report_from(row));
            standings.push(Standing {
                id,
                reporter: reporter(&its, &workers),
                latest: latest.transpose()?,
                is_asked: int(row, "is_asked")? > 0,
            });
        }
        Ok(standings)
    }

    /// Each agent's work under the chosen responsibilities. The same task can
    /// be there by itself and by its project, and counts once.
    async fn shares(
        &self,
        chosen: &str,
        binds: &[String; 3],
    ) -> StoreResult<HashMap<String, Vec<Share>>> {
        let under = "FROM chosen c JOIN responsibility_links l ON l.responsibility_id = c.id";
        let open = "t.hidden_at IS NULL AND t.status NOT IN ('done', 'cancelled')";
        let sql = format!(
            "WITH chosen (id) AS (SELECT r.id FROM responsibilities r WHERE {chosen}), \
             work (duty, agent, item, changed) AS ( \
               SELECT c.id, t.assignee_agent_id, t.id, t.updated_at {under} \
                 JOIN issues t ON t.id = l.issue_id AND t.company_id = l.company_id WHERE {open} \
               UNION SELECT c.id, t.assignee_agent_id, t.id, t.updated_at {under} \
                 JOIN issues t ON t.project_id = l.project_id AND t.company_id = l.company_id \
                 WHERE {open} \
               UNION SELECT c.id, ro.assignee_agent_id, ro.id, ro.updated_at {under} \
                 JOIN routines ro ON ro.id = l.routine_id AND ro.company_id = l.company_id \
                 WHERE ro.status <> 'archived' \
               UNION SELECT c.id, ro.assignee_agent_id, ro.id, ro.updated_at {under} \
                 JOIN routines ro ON ro.project_id = l.project_id \
                   AND ro.company_id = l.company_id WHERE ro.status <> 'archived' \
               UNION SELECT c.id, p.lead_agent_id, p.id, p.updated_at {under} \
                 JOIN projects p ON p.id = l.project_id AND p.company_id = l.company_id \
                 WHERE p.status NOT IN ('completed', 'cancelled') AND p.archived_at IS NULL) \
             SELECT duty, agent, CAST(COUNT(*) AS BIGINT) AS items, MAX(changed) AS changed \
             FROM work WHERE agent IS NOT NULL GROUP BY duty, agent"
        );
        let rows = bound(sqlx::query(sqlx::AssertSqlSafe(sql)), binds.clone())
            .fetch_all(self.pool())
            .await?;
        let mut shares: HashMap<String, Vec<Share>> = HashMap::new();
        for row in &rows {
            shares.entry(text(row, "duty")?).or_default().push(Share {
                agent: text(row, "agent")?,
                items: int(row, "items")?,
                runs_it: false,
                last: opt_text(row, "changed")?,
            });
        }
        Ok(shares)
    }

    /// The reports of a responsibility, the newest first.
    pub async fn status_reports(&self, duty: Uuid, most: i64) -> StoreResult<Vec<Report>> {
        let sql = format!(
            "SELECT {REPORT} FROM responsibility_status_reports s WHERE s.responsibility_id = ? \
             ORDER BY s.created_at DESC, s.id DESC LIMIT ?"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(duty.to_string())
            .bind(most)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(report_from).collect()
    }

    /// Whether an agent has work under a responsibility: a task that was not
    /// called off, a routine that is not archived, or a project it leads.
    pub async fn agent_has_work_under(&self, duty: Uuid, agent: Uuid) -> StoreResult<bool> {
        let sql = format!(
            "SELECT CAST(COUNT(*) AS BIGINT) FROM ( \
               SELECT t.id FROM issues t WHERE t.id IN ({MEMBER_TASKS}) \
                 AND t.assignee_agent_id = ? AND t.status <> 'cancelled' AND t.hidden_at IS NULL \
               UNION ALL SELECT ro.id FROM routines ro WHERE ro.id IN ({MEMBER_ROUTINES}) \
                 AND ro.assignee_agent_id = ? AND ro.status <> 'archived' \
               UNION ALL SELECT p.id FROM responsibility_links l \
                 JOIN projects p ON p.id = l.project_id AND p.company_id = l.company_id \
                 WHERE l.responsibility_id = ? AND p.lead_agent_id = ?) work"
        );
        let (duty, agent) = (duty.to_string(), agent.to_string());
        let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
        for value in [&duty, &duty, &agent, &duty, &duty, &agent, &duty, &agent] {
            query = query.bind(value.clone());
        }
        Ok(query.fetch_one(self.pool()).await? > 0)
    }

    /// `None` when the responsibility is not active.
    pub async fn write_status_report(
        &self,
        company: Uuid,
        duty: Uuid,
        new: &NewReport<'_>,
    ) -> StoreResult<Option<(Uuid, Report)>> {
        let (id, at) = (new_id(), fmt_time(now()));
        let done = sqlx::query(
            "INSERT INTO responsibility_status_reports (id, company_id, responsibility_id, \
             agent_id, user_id, status, message, detail, created_at) \
             SELECT ?, r.company_id, r.id, ?, ?, ?, ?, ?, ? FROM responsibilities r \
             WHERE r.id = ? AND r.company_id = ? AND r.status = 'active'",
        )
        .bind(id.to_string())
        .bind(new.agent.map(|id| id.to_string()))
        .bind(new.user.map(str::to_owned))
        .bind(new.status.to_owned())
        .bind(new.message.to_owned())
        .bind(new.detail.map(str::to_owned))
        .bind(at.clone())
        .bind(duty.to_string())
        .bind(company.to_string())
        .execute(self.pool())
        .await?;
        let report = Report {
            status: new.status.to_owned(),
            message: new.message.to_owned(),
            detail: new.detail.map(str::to_owned),
            agent: new.agent.map(|id| id.to_string()),
            user: new.user.map(str::to_owned),
            at,
        };
        Ok((done.rows_affected() > 0).then_some((id, report)))
    }

    /// Ask an agent how a responsibility stands, with a task that only its
    /// person and that agent read. One is waited for at a time.
    pub async fn ask_for_status(
        &self,
        company: Uuid,
        owner: &str,
        duty: Uuid,
        (agent, title, description): (Uuid, &str, &str),
        by: &IssueCreator,
    ) -> StoreResult<Asked> {
        let id = new_id();
        let issue = NewIssue {
            project_id: None,
            goal_id: None,
            parent_id: None,
            title: title.to_owned(),
            description: Some(description.to_owned()),
            priority: IssuePriority::Low,
            assignee_agent_id: Some(agent),
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let by = IssueCreator {
            private: true,
            ..by.clone()
        };
        let mut tx = self.begin_tree_write(company).await?;
        self.lock_dashboard(&mut tx, company, owner).await?;
        let sql = format!(
            "SELECT r.status, CAST(CASE WHEN {IS_ASKED} THEN 1 ELSE 0 END AS BIGINT) AS is_asked \
             FROM responsibilities r WHERE r.id = ? AND r.company_id = ? AND r.owner_user_id = ?"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(duty.to_string())
            .bind(company.to_string())
            .bind(owner.to_owned())
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Ok(Asked::NotActive);
        };
        if text(&row, "status")? != "active" {
            return Ok(Asked::NotActive);
        }
        if int(&row, "is_asked")? > 0 {
            return Ok(Asked::Already);
        }
        Self::create_issue_in_tx(&mut tx, company, id, &issue, &by, None).await?;
        // The one before can be running still when it is answered, and of the
        // same origin only one task runs, so each is an origin of its own.
        sqlx::query(
            "UPDATE issues SET status = 'todo', origin_kind = 'responsibility_status_update', \
             origin_id = ?, origin_fingerprint = ?, personal_to = ? WHERE id = ?",
        )
        .bind(duty.to_string())
        .bind(id.to_string())
        .bind(reader_of(owner))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Asked::New(Box::new(self.get_issue(id).await?)))
    }

    /// What a task is about.
    pub async fn task_purpose(&self, issue: Uuid) -> StoreResult<Option<Purpose>> {
        let row = sqlx::query(
            "SELECT origin_kind, origin_id, personal_to, work_mode, conversation_agent_id, \
             visibility, privacy_root_issue_id FROM issues WHERE id = ?",
        )
        .bind(issue.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.map(|row| {
            Ok(Purpose {
                origin: opt_text(&row, "origin_kind")?.unwrap_or_default(),
                origin_id: opt_text(&row, "origin_id")?,
                personal_to: opt_text(&row, "personal_to")?,
                is_standard: opt_text(&row, "conversation_agent_id")?.is_none()
                    && opt_text(&row, "work_mode")?.is_none_or(|mode| mode == "standard"),
                is_private: text(&row, "visibility")? == "private"
                    || opt_text(&row, "privacy_root_issue_id")?.is_some(),
            })
        })
        .transpose()
    }

    /// The active responsibilities of a person that a task is under, itself or
    /// by its project: their ids and titles.
    pub async fn duties_over(
        &self,
        company: Uuid,
        issue: Uuid,
        owner: &str,
    ) -> StoreResult<Vec<(String, String)>> {
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT r.id, r.title FROM responsibilities r WHERE r.company_id = ? \
             AND r.owner_user_id = ? AND r.status = 'active' AND r.id IN ( \
               SELECT l.responsibility_id FROM responsibility_links l WHERE l.issue_id = ? \
               UNION SELECT l.responsibility_id FROM issues i JOIN responsibility_links l \
                 ON l.project_id = i.project_id AND l.company_id = i.company_id WHERE i.id = ?) \
             ORDER BY r.sort_order, r.created_at, r.id",
        )
        .bind(company.to_string())
        .bind(owner.to_owned())
        .bind(issue.to_string())
        .bind(issue.to_string())
        .fetch_all(self.pool())
        .await?;
        Ok(rows)
    }

    /// The work under a responsibility that `scope` may read. What was done
    /// counts from `since`.
    pub async fn status_facts(
        &self,
        company: Uuid,
        duty: Uuid,
        scope: &ReadScope,
        since: &str,
    ) -> StoreResult<Facts> {
        let duty = duty.to_string();
        let company = company.to_string();
        let task = issue_read_condition("i", scope);
        let project = project_read_condition("p", scope);
        let twice = || [duty.clone(), duty.clone(), company.clone()].into_iter();
        let tasks = |when: &str, order: &str| {
            format!(
                "SELECT i.identifier, i.title, i.status, a.name AS assignee, \
                   COALESCE(i.completed_at, i.updated_at) AS at, \
                   CAST(COUNT(*) OVER () AS BIGINT) AS in_all \
                 FROM issues i LEFT JOIN agents a ON a.id = i.assignee_agent_id \
                 WHERE i.id IN ({MEMBER_TASKS}) AND i.company_id = ? AND i.hidden_at IS NULL \
                   AND {} AND {when} ORDER BY {order}, i.id LIMIT ?",
                task.sql
            )
        };
        let open = tasks(
            "i.status NOT IN ('done', 'cancelled')",
            "CASE WHEN i.status = 'blocked' THEN 0 ELSE 1 END, i.updated_at DESC",
        );
        let open = bound(
            sqlx::query(sqlx::AssertSqlSafe(open)),
            twice().chain(task.binds.clone()),
        );
        let open = open.bind(MOST_OPEN).fetch_all(self.pool()).await?;
        let done = tasks(
            "i.status = 'done' AND COALESCE(i.completed_at, i.updated_at) >= ?",
            "COALESCE(i.completed_at, i.updated_at) DESC",
        );
        let done = bound(
            sqlx::query(sqlx::AssertSqlSafe(done)),
            twice().chain(task.binds.clone()).chain([since.to_owned()]),
        );
        let done = done.bind(MOST_DONE).fetch_all(self.pool()).await?;
        let ReadCondition { sql, binds } = project;
        let projects = format!(
            "SELECT p.name, p.status, p.target_date FROM responsibility_links l \
             JOIN projects p ON p.id = l.project_id AND p.company_id = l.company_id \
             WHERE l.responsibility_id = ? AND l.company_id = ? AND p.archived_at IS NULL \
               AND p.status NOT IN ('completed', 'cancelled') AND {sql} ORDER BY p.name, p.id"
        );
        let projects = bound(
            sqlx::query(sqlx::AssertSqlSafe(projects)),
            [duty.clone(), company.clone()]
                .into_iter()
                .chain(binds.clone()),
        );
        let projects = projects.fetch_all(self.pool()).await?;
        let routines = format!(
            "SELECT ro.title, ro.status, a.name AS assignee FROM routines ro \
             LEFT JOIN agents a ON a.id = ro.assignee_agent_id \
             WHERE ro.id IN ({MEMBER_ROUTINES}) AND ro.company_id = ? AND ro.status <> 'archived' \
               AND (ro.project_id IS NULL OR EXISTS (SELECT 1 FROM projects p \
                 WHERE p.id = ro.project_id AND {sql})) ORDER BY ro.title, ro.id"
        );
        let routines = bound(
            sqlx::query(sqlx::AssertSqlSafe(routines)),
            twice().chain(binds),
        );
        let routines = routines.fetch_all(self.pool()).await?;
        let fact = |row: &AnyRow| {
            Ok(TaskFact {
                identifier: opt_text(row, "identifier")?,
                title: text(row, "title")?,
                status: text(row, "status")?,
                assignee: opt_text(row, "assignee")?,
                at: text(row, "at")?,
            })
        };
        let place = |row: &AnyRow| {
            Ok(ProjectFact {
                name: text(row, "name")?,
                status: text(row, "status")?,
                target: opt_text(row, "target_date")?,
            })
        };
        let routine = |row: &AnyRow| {
            Ok(RoutineFact {
                title: text(row, "title")?,
                status: text(row, "status")?,
                assignee: opt_text(row, "assignee")?,
            })
        };
        Ok(Facts {
            open_in_all: open.first().map_or(Ok(0), |row| int(row, "in_all"))?,
            open: open.iter().map(fact).collect::<StoreResult<_>>()?,
            done: done.iter().map(fact).collect::<StoreResult<_>>()?,
            projects: projects.iter().map(place).collect::<StoreResult<_>>()?,
            routines: routines.iter().map(routine).collect::<StoreResult<_>>()?,
        })
    }

    /// The name of an agent, also of one that is gone.
    pub async fn agent_name(&self, agent: &str) -> StoreResult<Option<String>> {
        let name = sqlx::query_scalar("SELECT name FROM agents WHERE id = ?")
            .bind(agent.to_owned())
            .fetch_optional(self.pool())
            .await?;
        Ok(name)
    }

    /// Whom a run works for, as it is written there.
    pub async fn run_works_for(&self, run: Uuid) -> StoreResult<Option<String>> {
        let person: Option<Option<String>> =
            sqlx::query_scalar("SELECT responsible_user_id FROM heartbeat_runs WHERE id = ?")
                .bind(run.to_string())
                .fetch_optional(self.pool())
                .await
                .map_err(StoreError::Database)?;
        Ok(person.flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(id: &str, status: &str, is_ceo: bool, manager: Option<&str>) -> Placed {
        Placed {
            id: id.to_owned(),
            status: status.to_owned(),
            is_ceo,
            manager: manager.map(str::to_owned),
        }
    }

    fn share(agent: &str, items: i64, runs_it: bool, last: &str) -> Share {
        Share {
            agent: agent.to_owned(),
            items,
            runs_it,
            last: Some(last.to_owned()),
        }
    }

    #[test]
    fn who_does_the_most_reports() {
        let workers = workers_of(&[
            placed("a", "idle", false, None),
            placed("b", "active", true, None),
            placed("c", "error", false, Some("b")),
        ]);
        let chosen = |shares: &[Share]| reporter(shares, &workers).unwrap();
        let works = |id: &str| (id.to_owned(), Basis::WorksUnder);
        let (early, late) = ("2026-01-01", "2026-01-02");
        let most = [share("a", 1, false, late), share("c", 2, false, early)];
        assert_eq!(chosen(&most), works("c"));
        let last = [share("a", 1, true, early), share("c", 2, false, late)];
        assert_eq!(chosen(&last), works("c"));
        let runs = [share("c", 2, false, late), share("b", 1, true, late)];
        assert_eq!(chosen(&runs), works("b"));
        let oldest = [share("c", 1, false, late), share("a", 1, false, late)];
        assert_eq!(chosen(&oldest), works("a"));
        // Who does not take work does not report, and without work the one at
        // the top does.
        let gone = [share("gone", 5, true, late), share("a", 0, false, late)];
        assert_eq!(chosen(&gone), ("b".to_owned(), Basis::TopAgent));
        assert_eq!(reporter(&most, &[]), None);
    }

    #[test]
    fn who_takes_work_has_managers_who_are_there() {
        let agents = [
            placed("gone", "terminated", true, None),
            placed("orphan", "idle", false, Some("gone")),
            placed("lost", "idle", false, Some("nobody")),
            placed("one", "idle", false, Some("two")),
            placed("two", "idle", false, Some("one")),
            placed("rests", "paused", false, None),
            placed("new", "pending_approval", false, None),
            placed("under", "running", false, Some("rests")),
        ];
        let workers = workers_of(&agents);
        assert_eq!(workers.len(), 1);
        let first = ("under".to_owned(), Basis::FirstAgent);
        assert_eq!(reporter(&[], &workers), Some(first));
    }
}
