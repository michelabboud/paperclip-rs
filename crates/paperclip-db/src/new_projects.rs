//! New projects, made with all that belongs to them and only once for a key,
//! and short descriptions of those there are (P112, plan
//! `docs/plans/parity/p112-project-tools.md`; TS `routes/projects.ts`).

use paperclip_domain::{Project, ProjectStatus, new_id, now};
use serde_json::{Value, json};
use uuid::Uuid;

use super::project_repositories::{ChosenRepository, add_first_on};
use super::project_workspaces::{WorkspaceError, WorkspacePlace, all_on};
use super::resource_visibility::{ReadScope, project_read_condition};
use super::{
    IssueCreator, Store, StoreResult, constraint_conflict, fmt_time, identity_stampable, int,
    issue_privacy, opt_text, parse_uuid, project_from, text,
};

const LONGEST_NAME: i64 = 500;
const LONGEST_DESCRIPTION: i64 = 1_000;
/// How a task is worked on when more can come of it than an answer or a plan.
pub const MAKES_THINGS: [&str; 2] = ["standard", "skill_test"];

#[derive(Debug, Default)]
pub struct NewProject {
    pub goal: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub status: Option<ProjectStatus>,
    pub lead: Option<Uuid>,
    /// Those that were chosen, and addresses somebody wrote.
    pub repositories: Option<(Vec<ChosenRepository>, Vec<String>)>,
    /// Where its tasks are worked on, and whether what that names was agreed to.
    pub policy: Option<(Value, Option<bool>)>,
    /// The task from which an agent makes it.
    pub task: Option<Uuid>,
    /// A key, and the hash of what was asked for with it.
    pub once: Option<(String, String)>,
}

#[derive(Debug)]
pub enum ProjectMade {
    /// With its workspaces.
    New(Project, Vec<Value>),
    Before(Project, Vec<Value>),
    KeyIsUsed,
    /// The task it is made from is only to be answered or planned by now.
    TaskMakesNothing,
}

/// Which projects are asked for.
#[derive(Debug, Clone, Copy)]
pub struct ProjectPage {
    pub after: Option<Uuid>,
    pub limit: i64,
    pub with_archived: bool,
}

impl Store {
    /// The person who makes a project, or whom its agent acts for, owns
    /// its privacy.
    pub async fn make_project(
        &self,
        company: Uuid,
        new: &NewProject,
        by: &IssueCreator,
    ) -> Result<ProjectMade, WorkspaceError> {
        let place = |project_id| WorkspacePlace {
            company_id: company,
            project_id,
            may_name_folder: false,
        };
        let mut tx = self.begin_tree_write(company).await?;
        if let Some(task) = new.task {
            let mode: Option<String> =
                sqlx::query_scalar("SELECT work_mode FROM issues WHERE id = ?")
                    .bind(task.to_string())
                    .fetch_optional(&mut *tx)
                    .await?;
            if mode.is_some_and(|mode| !MAKES_THINGS.contains(&mode.as_str())) {
                return Ok(ProjectMade::TaskMakesNothing);
            }
        }
        if let Some((key, asked)) = &new.once {
            let before: Option<(String, String)> = sqlx::query_as(
                "SELECT project_id, asked_sha256 FROM project_creation_keys \
                 WHERE company_id = ? AND key = ?",
            )
            .bind(company.to_string())
            .bind(key.clone())
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((id, its_asked)) = before {
                if its_asked != *asked {
                    return Ok(ProjectMade::KeyIsUsed);
                }
                let id = parse_uuid("project_id", &id)?;
                let project = Self::project_on(&mut tx, id).await?;
                let workspaces = all_on(&mut tx, place(id)).await?;
                return Ok(ProjectMade::Before(project, workspaces));
            }
        }
        for (table, name, id) in [("goals", "goal", new.goal), ("agents", "agent", new.lead)] {
            Self::validate_same_company_ref_tx(&mut tx, table, name, id, company).await?;
        }
        let owner = by.user_id.as_ref().or(by.responsible_user_id.as_ref());
        let owner = owner.filter(|id| identity_stampable(id)).cloned();
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO projects (id, company_id, goal_id, name, description, status, \
               lead_agent_id, privacy_owner_user_id, visibility, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'open', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company.to_string())
        .bind(new.goal.map(|id| id.to_string()))
        .bind(new.name.clone())
        .bind(new.description.clone())
        .bind(new.status.unwrap_or(ProjectStatus::Backlog).as_str())
        .bind(new.lead.map(|id| id.to_string()))
        .bind(owner)
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await
        .map_err(|err| {
            constraint_conflict(
                err,
                "referenced goal or agent belongs to another company or does not exist".to_owned(),
            )
        })?;
        if by.private {
            issue_privacy::set_project_privacy_on(&mut tx, company, id, true, by).await?;
        }
        if let Some((policy, agreed)) = &new.policy {
            sqlx::query(
                "UPDATE projects SET execution_workspace_policy = ?, \
                 workspace_refs_unconfirmed = COALESCE(?, workspace_refs_unconfirmed) \
                 WHERE id = ?",
            )
            .bind((!policy.is_null()).then(|| policy.to_string()))
            .bind(agreed.map(|agreed| i64::from(!agreed)))
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        let workspaces = match &new.repositories {
            Some((chosen, written)) => add_first_on(&mut tx, place(id), chosen, written).await?,
            None => Vec::new(),
        };
        if let Some((key, asked)) = &new.once {
            sqlx::query(
                "INSERT INTO project_creation_keys (company_id, key, project_id, asked_sha256, \
                   created_at) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(company.to_string())
            .bind(key.clone())
            .bind(id.to_string())
            .bind(asked.clone())
            .bind(stamp)
            .execute(&mut *tx)
            .await?;
        }
        let project = Self::project_on(&mut tx, id).await?;
        tx.commit().await?;
        Ok(ProjectMade::New(project, workspaces))
    }

    async fn project_on(conn: &mut sqlx::AnyConnection, id: Uuid) -> StoreResult<Project> {
        let row = sqlx::query(
            "SELECT id, company_id, goal_id, name, description, visibility, status, \
               lead_agent_id, created_at, updated_at FROM projects WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_one(conn)
        .await?;
        project_from(&row)
    }

    /// The projects that one may read, in short, and the id after which the next
    /// ones come.
    pub async fn project_summaries(
        &self,
        company: Uuid,
        scope: &ReadScope,
        page: ProjectPage,
    ) -> StoreResult<(Vec<Value>, Option<String>)> {
        let readable = project_read_condition("projects", scope);
        let archived = if page.with_archived {
            ""
        } else {
            " AND archived_at IS NULL"
        };
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT id, SUBSTR(name, 1, {LONGEST_NAME}) AS name, status, \
               SUBSTR(description, 1, {LONGEST_DESCRIPTION}) AS description, \
               CASE WHEN LENGTH(description) > {LONGEST_DESCRIPTION} THEN 1 ELSE 0 END AS is_cut \
             FROM projects WHERE company_id = ? AND id > ?{archived} AND {} \
             ORDER BY id LIMIT {}",
            readable.sql,
            page.limit + 1
        )))
        .bind(company.to_string())
        .bind(page.after.map(|id| id.to_string()).unwrap_or_default());
        for value in readable.binds {
            query = query.bind(value);
        }
        let rows = query.fetch_all(self.pool()).await?;
        let limit = usize::try_from(page.limit).unwrap_or_default();
        let mut all = Vec::new();
        for row in rows.iter().take(limit) {
            all.push(json!({
                "id": text(row, "id")?,
                "name": text(row, "name")?,
                "status": text(row, "status")?,
                "description": opt_text(row, "description")?,
                "descriptionTruncated": int(row, "is_cut")? != 0,
            }));
        }
        let next = match rows.len() > limit {
            true => all.last().and_then(|last| last["id"].as_str()),
            false => None,
        };
        let next = next.map(str::to_owned);
        Ok((all, next))
    }
}
