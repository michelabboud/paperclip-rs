//! What the work under the responsibilities of a person adds up to, and what
//! is under none (W4-32; TS `computeRollups`, `looseWork` and `detail` of
//! `services/responsibilities.ts`). Plan:
//! `docs/plans/parity/w4-32-responsibility-summaries.md`.

use std::collections::HashMap;

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::automation::ask;
use super::resource_visibility::{ReadScope, issue_read_condition, project_read_condition};
use super::{Store, StoreResult, int, opt_text, text};

/// So many loose tasks are named, the last changed first.
const LOOSE_TASKS: i64 = 50;
/// So many loose projects and routines are named.
const LOOSE_LIST: i64 = 100;

/// The tasks under the responsibilities in `duties`, once for each.
const TASKS: &str = "tasks (duty, id) AS ( \
       SELECT l.responsibility_id, l.issue_id FROM duties d \
         JOIN responsibility_links l ON l.responsibility_id = d.id \
         WHERE l.issue_id IS NOT NULL \
       UNION SELECT l.responsibility_id, t.id FROM duties d \
         JOIN responsibility_links l ON l.responsibility_id = d.id \
         JOIN issues t ON t.project_id = l.project_id AND t.company_id = l.company_id)";

/// What is filed under a responsibility of a person that is proposed or
/// active. Takes the company and the person.
const LIVE: &str = "live (project_id, issue_id, routine_id) AS ( \
       SELECT l.project_id, l.issue_id, l.routine_id FROM responsibility_links l \
         JOIN responsibilities r ON r.id = l.responsibility_id \
         WHERE r.company_id = ? AND r.owner_user_id = ? \
           AND r.status IN ('proposed', 'active'))";

const IS_OPEN: &str = "i.status NOT IN ('done', 'cancelled')";
const IS_UNFINISHED: &str = "p.status NOT IN ('completed', 'cancelled') AND p.archived_at IS NULL";

#[derive(Debug, Clone, Default)]
pub struct TaskCounts {
    pub open: i64,
    pub blocked: i64,
    /// Of the open ones.
    pub with_agents: i64,
    /// Of the open ones, also those that nobody has.
    pub with_people: i64,
    pub done: i64,
    /// Done since the time that was asked for.
    pub done_lately: i64,
}

/// Who has open tasks. Neither an agent nor a person for those that nobody
/// has.
#[derive(Debug, Clone)]
pub struct Assignee {
    pub agent: Option<String>,
    pub person: Option<String>,
    pub name: Option<String>,
    pub count: i64,
}

#[derive(Debug, Clone)]
pub struct BlockedTask {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct ProjectUnder {
    pub link: String,
    pub id: String,
    pub name: String,
    pub status: String,
    /// The day, without a time.
    pub target: Option<String>,
    pub lead: Option<String>,
    pub archived_at: Option<String>,
}

/// How a run of a routine went, and when.
pub type Ran = (String, String);

#[derive(Debug, Clone)]
pub struct RoutineUnder {
    /// When it is filed there itself, not only its project.
    pub link: Option<String>,
    pub id: String,
    pub title: String,
    pub status: String,
    pub agent: Option<String>,
    pub project: Option<String>,
    /// By when it was fired.
    pub last: Option<Ran>,
    /// The last that was not skipped or joined to another, by when it ended.
    pub last_that_ran: Option<Ran>,
    pub next_at: Option<String>,
}

/// The work under one responsibility that a reader may see.
#[derive(Debug, Clone, Default)]
pub struct Under {
    pub counts: TaskCounts,
    pub assignees: Vec<Assignee>,
    /// The last changed first.
    pub blocked: Vec<BlockedTask>,
    pub projects: Vec<ProjectUnder>,
    /// By title, archived ones too.
    pub routines: Vec<RoutineUnder>,
}

/// What is under any of several, each thing once.
#[derive(Debug, Clone, Default)]
pub struct Totals {
    pub tasks: TaskCounts,
    /// Those that are not finished.
    pub projects: i64,
    pub late_projects: i64,
}

/// `duties` with these responsibilities. Takes the id of each.
fn duties(ids: &[Uuid]) -> String {
    let marks = vec!["?"; ids.len()].join(", ");
    format!("duties (id) AS (SELECT id FROM responsibilities WHERE id IN ({marks}))")
}

fn sums() -> String {
    let sum = |name: &str, what: &str| {
        format!("CAST(COALESCE(SUM(CASE WHEN {what} THEN 1 ELSE 0 END), 0) AS BIGINT) AS {name}")
    };
    [
        sum("open_tasks", IS_OPEN),
        sum("blocked", "i.status = 'blocked'"),
        sum(
            "with_agents",
            &format!("{IS_OPEN} AND i.assignee_agent_id IS NOT NULL"),
        ),
        sum(
            "with_people",
            &format!("{IS_OPEN} AND i.assignee_agent_id IS NULL"),
        ),
        sum("done", "i.status = 'done'"),
        sum("done_lately", "i.status = 'done' AND i.completed_at >= ?"),
    ]
    .join(", ")
}

fn counts_in(row: &AnyRow) -> StoreResult<TaskCounts> {
    Ok(TaskCounts {
        open: int(row, "open_tasks")?,
        blocked: int(row, "blocked")?,
        with_agents: int(row, "with_agents")?,
        with_people: int(row, "with_people")?,
        done: int(row, "done")?,
        done_lately: int(row, "done_lately")?,
    })
}

/// The day of a time.
fn day(time: String) -> String {
    time.get(..10).map(str::to_owned).unwrap_or(time)
}

impl Store {
    /// The work under each of these, in a fixed number of queries. Those with
    /// nothing are missing. `since` is from when on a task was done lately.
    pub async fn work_under(
        &self,
        company: Uuid,
        ids: &[Uuid],
        since: &str,
        scope: &ReadScope,
    ) -> StoreResult<HashMap<String, Under>> {
        let mut found: HashMap<String, Under> = HashMap::new();
        if ids.is_empty() {
            return Ok(found);
        }
        self.add_tasks(company, ids, since, scope, &mut found)
            .await?;
        self.add_projects(company, ids, scope, &mut found).await?;
        self.add_routines(company, ids, scope, &mut found).await?;
        Ok(found)
    }

    async fn add_tasks(
        &self,
        company: Uuid,
        ids: &[Uuid],
        since: &str,
        scope: &ReadScope,
        found: &mut HashMap<String, Under>,
    ) -> StoreResult<()> {
        let readable = issue_read_condition("i", scope);
        let with = format!("WITH {}, {TASKS}", duties(ids));
        let named = || ids.iter().map(Uuid::to_string);
        let seen = || {
            let company = std::iter::once(company.to_string());
            company.chain(readable.binds.iter().cloned())
        };
        let shown = format!(
            "i.company_id = ? AND i.hidden_at IS NULL AND {}",
            readable.sql
        );

        let sql = format!(
            "{with} SELECT m.duty, {} FROM tasks m JOIN issues i ON i.id = m.id \
             WHERE {shown} GROUP BY m.duty",
            sums()
        );
        let values = named().chain([since.to_owned()]).chain(seen());
        for row in &ask!(sql, values).fetch_all(self.pool()).await? {
            found.entry(text(row, "duty")?).or_default().counts = counts_in(row)?;
        }

        let person = "CASE WHEN i.assignee_agent_id IS NULL THEN i.assignee_user_id END";
        let sql = format!(
            "{with} SELECT m.duty, i.assignee_agent_id, {person} AS person, \
               a.name AS agent_name, u.name AS user_name, COUNT(*) AS tasks \
             FROM tasks m JOIN issues i ON i.id = m.id \
               LEFT JOIN agents a ON a.id = i.assignee_agent_id \
               LEFT JOIN \"user\" u ON u.id = {person} \
             WHERE {shown} AND {IS_OPEN} \
             GROUP BY m.duty, i.assignee_agent_id, {person}, a.name, u.name"
        );
        let values = named().chain(seen());
        for row in &ask!(sql, values).fetch_all(self.pool()).await? {
            let agent = opt_text(row, "assignee_agent_id")?;
            let name = if agent.is_some() {
                "agent_name"
            } else {
                "user_name"
            };
            let under = found.entry(text(row, "duty")?).or_default();
            under.assignees.push(Assignee {
                agent,
                person: opt_text(row, "person")?,
                name: opt_text(row, name)?,
                count: int(row, "tasks")?,
            });
        }

        let sql = format!(
            "{with} SELECT m.duty, i.id, i.title FROM tasks m JOIN issues i ON i.id = m.id \
             WHERE {shown} AND i.status = 'blocked' ORDER BY i.updated_at DESC, i.id"
        );
        let values = named().chain(seen());
        for row in &ask!(sql, values).fetch_all(self.pool()).await? {
            let under = found.entry(text(row, "duty")?).or_default();
            under.blocked.push(BlockedTask {
                id: text(row, "id")?,
                title: text(row, "title")?,
            });
        }
        Ok(())
    }

    async fn add_projects(
        &self,
        company: Uuid,
        ids: &[Uuid],
        scope: &ReadScope,
        found: &mut HashMap<String, Under>,
    ) -> StoreResult<()> {
        let readable = project_read_condition("p", scope);
        let sql = format!(
            "WITH {} SELECT l.responsibility_id, l.id AS link, p.id, p.name, p.status, \
               p.target_date, p.lead_agent_id, p.archived_at \
             FROM duties d JOIN responsibility_links l ON l.responsibility_id = d.id \
               JOIN projects p ON p.id = l.project_id AND p.company_id = l.company_id \
             WHERE p.company_id = ? AND {} ORDER BY p.name, p.id",
            duties(ids),
            readable.sql
        );
        let values = ids.iter().map(Uuid::to_string);
        let values = values.chain([company.to_string()]).chain(readable.binds);
        for row in &ask!(sql, values).fetch_all(self.pool()).await? {
            let under = found.entry(text(row, "responsibility_id")?).or_default();
            under.projects.push(ProjectUnder {
                link: text(row, "link")?,
                id: text(row, "id")?,
                name: text(row, "name")?,
                status: text(row, "status")?,
                target: opt_text(row, "target_date")?.map(day),
                lead: opt_text(row, "lead_agent_id")?,
                archived_at: opt_text(row, "archived_at")?,
            });
        }
        Ok(())
    }

    /// Those in a project that the reader cannot see are left out.
    async fn add_routines(
        &self,
        company: Uuid,
        ids: &[Uuid],
        scope: &ReadScope,
        found: &mut HashMap<String, Under>,
    ) -> StoreResult<()> {
        let readable = project_read_condition("p", scope);
        let last = |what: &str, which: &str| {
            format!(
                "(SELECT {what} FROM routine_runs rr \
                 WHERE rr.company_id = ro.company_id AND rr.routine_id = ro.id {which} \
                 ORDER BY rr.triggered_at DESC, rr.id DESC LIMIT 1)"
            )
        };
        let ran = "AND rr.status NOT IN ('skipped', 'coalesced')";
        let sql = format!(
            "WITH {}, members (duty, id) AS ( \
               SELECT l.responsibility_id, l.routine_id FROM duties d \
                 JOIN responsibility_links l ON l.responsibility_id = d.id \
                 WHERE l.routine_id IS NOT NULL \
               UNION SELECT l.responsibility_id, t.id FROM duties d \
                 JOIN responsibility_links l ON l.responsibility_id = d.id \
                 JOIN routines t ON t.project_id = l.project_id AND t.company_id = l.company_id) \
             SELECT m.duty, ro.id, ro.title, ro.status, ro.assignee_agent_id, ro.project_id, \
               (SELECT MIN(l.id) FROM responsibility_links l \
                 WHERE l.responsibility_id = m.duty AND l.routine_id = ro.id) AS link, \
               {} AS last_status, {} AS last_at, {} AS ran_status, {} AS ran_at, \
               (SELECT MIN(t.next_run_at) FROM routine_triggers t \
                 WHERE t.routine_id = ro.id AND t.enabled = 1 AND t.archived = 0) AS next_at \
             FROM members m JOIN routines ro ON ro.id = m.id \
             WHERE ro.company_id = ? AND (ro.project_id IS NULL OR EXISTS ( \
               SELECT 1 FROM projects p WHERE p.id = ro.project_id AND {})) \
             ORDER BY LOWER(ro.title), ro.id",
            duties(ids),
            last("rr.status", ""),
            last("rr.triggered_at", ""),
            last("rr.status", ran),
            last("COALESCE(rr.completed_at, rr.triggered_at)", ran),
            readable.sql
        );
        let values = ids.iter().map(Uuid::to_string);
        let values = values.chain([company.to_string()]).chain(readable.binds);
        for row in &ask!(sql, values).fetch_all(self.pool()).await? {
            let pair = |status: &str, at: &str| -> StoreResult<Option<Ran>> {
                Ok(opt_text(row, status)?.zip(opt_text(row, at)?))
            };
            let under = found.entry(text(row, "duty")?).or_default();
            under.routines.push(RoutineUnder {
                link: opt_text(row, "link")?,
                id: text(row, "id")?,
                title: text(row, "title")?,
                status: text(row, "status")?,
                agent: opt_text(row, "assignee_agent_id")?,
                project: opt_text(row, "project_id")?,
                last: pair("last_status", "last_at")?,
                last_that_ran: pair("ran_status", "ran_at")?,
                next_at: opt_text(row, "next_at")?,
            });
        }
        Ok(())
    }

    /// What is under any of these, each task and project once. A project is
    /// late when its day is before `today`.
    pub async fn totals_under(
        &self,
        company: Uuid,
        ids: &[Uuid],
        today: &str,
        scope: &ReadScope,
    ) -> StoreResult<Totals> {
        if ids.is_empty() {
            return Ok(Totals::default());
        }
        let named = || ids.iter().map(Uuid::to_string);
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "WITH {}, {TASKS} SELECT {} FROM issues i \
             WHERE i.id IN (SELECT id FROM tasks) AND i.company_id = ? \
               AND i.hidden_at IS NULL AND {}",
            duties(ids),
            sums(),
            readable.sql
        );
        // From when on a task was done lately plays no part here.
        let values = named().chain([today.to_owned(), company.to_string()]);
        let query = ask!(sql, values.chain(readable.binds));
        let tasks = counts_in(&query.fetch_one(self.pool()).await?)?;

        let readable = project_read_condition("p", scope);
        let sql = format!(
            "WITH {} SELECT COUNT(*) AS projects, CAST(COALESCE(SUM( \
               CASE WHEN p.target_date < ? THEN 1 ELSE 0 END), 0) AS BIGINT) AS late \
             FROM projects p WHERE p.id IN (SELECT l.project_id FROM duties d \
                 JOIN responsibility_links l ON l.responsibility_id = d.id \
                 WHERE l.project_id IS NOT NULL) \
               AND p.company_id = ? AND {IS_UNFINISHED} AND {}",
            duties(ids),
            readable.sql
        );
        let values = named().chain([today.to_owned(), company.to_string()]);
        let query = ask!(sql, values.chain(readable.binds));
        let row = query.fetch_one(self.pool()).await?;
        Ok(Totals {
            tasks,
            projects: int(&row, "projects")?,
            late_projects: int(&row, "late")?,
        })
    }

    /// Unfinished projects, open tasks and active routines of the company
    /// that are under no responsibility of this person.
    pub async fn loose_work(
        &self,
        company: Uuid,
        owner: &str,
        scope: &ReadScope,
    ) -> StoreResult<Value> {
        let start = || {
            let company = company.to_string();
            [company.clone(), owner.to_owned(), company]
        };
        let seen = project_read_condition("p", scope);
        let sql = format!(
            "WITH {LIVE} SELECT p.id, p.name, p.status, p.target_date, p.lead_agent_id, \
               COUNT(*) OVER () AS found FROM projects p \
             WHERE p.company_id = ? AND {IS_UNFINISHED} AND {} \
               AND NOT EXISTS (SELECT 1 FROM live v WHERE v.project_id = p.id) \
             ORDER BY CASE WHEN p.target_date IS NULL THEN 1 ELSE 0 END, p.target_date, \
               p.name, p.id LIMIT {LOOSE_LIST}",
            seen.sql
        );
        let values = start().into_iter().chain(seen.binds.clone());
        let projects = ask!(sql, values).fetch_all(self.pool()).await?;

        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "WITH {LIVE} SELECT i.id, i.identifier, i.title, i.status, i.assignee_agent_id, \
               i.assignee_user_id, i.project_id, i.updated_at, COUNT(*) OVER () AS found \
             FROM issues i WHERE i.company_id = ? AND {IS_OPEN} AND i.hidden_at IS NULL AND {} \
               AND NOT EXISTS (SELECT 1 FROM live v \
                 WHERE v.issue_id = i.id OR v.project_id = i.project_id) \
             ORDER BY i.updated_at DESC, i.id LIMIT {LOOSE_TASKS}",
            readable.sql
        );
        let values = start().into_iter().chain(readable.binds);
        let tasks = ask!(sql, values).fetch_all(self.pool()).await?;

        let sql = format!(
            "WITH {LIVE} SELECT ro.id, ro.title, ro.status, ro.assignee_agent_id, \
               ro.project_id, COUNT(*) OVER () AS found FROM routines ro \
             WHERE ro.company_id = ? AND ro.status = 'active' \
               AND (ro.project_id IS NULL OR EXISTS (SELECT 1 FROM projects p \
                 WHERE p.id = ro.project_id AND {})) \
               AND NOT EXISTS (SELECT 1 FROM live v \
                 WHERE v.routine_id = ro.id OR v.project_id = ro.project_id) \
             ORDER BY LOWER(ro.title), ro.id LIMIT {LOOSE_LIST}",
            seen.sql
        );
        let values = start().into_iter().chain(seen.binds);
        let routines = ask!(sql, values).fetch_all(self.pool()).await?;

        let count = |rows: &[AnyRow]| rows.first().map_or(Ok(0), |row| int(row, "found"));
        let project = |row: &AnyRow| {
            Ok(json!({
                "id": text(row, "id")?,
                "name": text(row, "name")?,
                "status": text(row, "status")?,
                "targetDate": opt_text(row, "target_date")?.map(day),
                "leadAgentId": opt_text(row, "lead_agent_id")?,
                "archivedAt": null,
            }))
        };
        let routine = |row: &AnyRow| {
            Ok(json!({
                "id": text(row, "id")?,
                "title": text(row, "title")?,
                "status": text(row, "status")?,
                "assigneeAgentId": opt_text(row, "assignee_agent_id")?,
                "projectId": opt_text(row, "project_id")?,
            }))
        };
        Ok(json!({
            "projectCount": count(&projects)?,
            "openTaskCount": count(&tasks)?,
            "routineCount": count(&routines)?,
            "projects": projects.iter().map(project).collect::<StoreResult<Vec<_>>>()?,
            "tasks": tasks.iter().map(task_json).collect::<StoreResult<Vec<_>>>()?,
            "routines": routines.iter().map(routine).collect::<StoreResult<Vec<_>>>()?,
        }))
    }

    /// The first tasks under a responsibility, open ones first, then the last
    /// changed. One that is filed there itself has its link.
    pub async fn tasks_under(
        &self,
        company: Uuid,
        id: Uuid,
        most: usize,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "WITH {}, {TASKS} SELECT i.id, i.identifier, i.title, i.status, \
               i.assignee_agent_id, i.assignee_user_id, i.project_id, i.updated_at, \
               (SELECT MIN(l.id) FROM responsibility_links l \
                 WHERE l.responsibility_id = m.duty AND l.issue_id = i.id) AS link \
             FROM tasks m JOIN issues i ON i.id = m.id \
             WHERE i.company_id = ? AND i.hidden_at IS NULL AND {} \
             ORDER BY CASE WHEN {IS_OPEN} THEN 0 ELSE 1 END, i.updated_at DESC, i.id LIMIT {}",
            duties(&[id]),
            readable.sql,
            i64::try_from(most).unwrap_or(i64::MAX)
        );
        let values = [id.to_string(), company.to_string()];
        let values = values.into_iter().chain(readable.binds);
        let rows = ask!(sql, values).fetch_all(self.pool()).await?;
        let task = |row: &AnyRow| {
            let (mut task, link) = (task_json(row)?, opt_text(row, "link")?);
            task["membership"] = json!(if link.is_some() { "direct" } else { "project" });
            task["linkId"] = json!(link);
            Ok(task)
        };
        rows.iter().map(task).collect()
    }

    /// The names of all agents of a company, by id.
    pub async fn names_of_agents(&self, company: Uuid) -> StoreResult<HashMap<String, String>> {
        let rows = sqlx::query("SELECT id, name FROM agents WHERE company_id = ?")
            .bind(company.to_string())
            .fetch_all(self.pool())
            .await?;
        let pair = |row: &AnyRow| Ok((text(row, "id")?, text(row, "name")?));
        rows.iter().map(pair).collect()
    }

    /// For each project of the tasks under a responsibility, how many of its
    /// tasks are done, and how many there are but for cancelled ones.
    pub async fn progress_under(
        &self,
        company: Uuid,
        id: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<HashMap<String, (i64, i64)>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "WITH {}, {TASKS} SELECT i.project_id, \
               CAST(SUM(CASE WHEN i.status = 'done' THEN 1 ELSE 0 END) AS BIGINT) AS done, \
               COUNT(*) AS tasks \
             FROM tasks m JOIN issues i ON i.id = m.id \
             WHERE i.company_id = ? AND i.hidden_at IS NULL AND i.project_id IS NOT NULL \
               AND i.status <> 'cancelled' AND {} GROUP BY i.project_id",
            duties(&[id]),
            readable.sql
        );
        let values = [id.to_string(), company.to_string()];
        let values = values.into_iter().chain(readable.binds);
        let rows = ask!(sql, values).fetch_all(self.pool()).await?;
        let progress = |row: &AnyRow| {
            let counts = (int(row, "done")?, int(row, "tasks")?);
            Ok((text(row, "project_id")?, counts))
        };
        rows.iter().map(progress).collect()
    }
}

fn task_json(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "identifier": opt_text(row, "identifier")?,
        "title": text(row, "title")?,
        "status": text(row, "status")?,
        "assigneeAgentId": opt_text(row, "assignee_agent_id")?,
        "assigneeUserId": opt_text(row, "assignee_user_id")?,
        "projectId": opt_text(row, "project_id")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}
