//! Where the files of a task and of projects are, for looking at them
//! (W2-10; TS `services/workspace-file-resources.ts`, `listCandidates`).

use std::collections::BTreeSet;

use paperclip_domain::Issue;
use sqlx::Row;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::project_workspaces::folder;
use super::resource_visibility::{ReadScope, project_read_condition};
use super::{Store, StoreResult, opt_json, opt_text, parse_uuid, text};

pub const OF_TASK: &str = "execution_workspace";
pub const OF_PROJECT: &str = "project_workspace";
/// Kinds of workspaces of a project whose folder is on this host.
const LOCAL: [&str; 4] = ["local_path", "non_git_path", "git_repo", "git_worktree"];
/// Whoever may see the task may look into its folder, but the name of the
/// workspace says more than that.
const LABEL: &str = "Task workspace";

/// A folder whose files can be looked at.
#[derive(Debug, Clone)]
pub struct FilePlace {
    /// [`OF_TASK`] or [`OF_PROJECT`].
    pub kind: &'static str,
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    /// Only where it was asked for by its project, or found in another.
    pub project_name: Option<String>,
    pub provider: String,
    pub label: String,
    /// None when it is not on this host, or not there any more.
    pub root: Option<String>,
    /// Whoever reads the task may look into it. That of a project, or of the
    /// parent, is for fewer.
    pub is_for_all: bool,
}

/// Which folders of a task are wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Wanted {
    Any,
    Task,
    Project,
}

fn project_place(row: &AnyRow, is_named: bool) -> StoreResult<FilePlace> {
    let kind = text(row, "source_type")?;
    let root = folder(opt_text(row, "cwd")?).filter(|_| LOCAL.contains(&kind.as_str()));
    let provider = match kind.as_str() {
        "local_path" => "local_fs".to_owned(),
        _ => kind,
    };
    let name = if is_named {
        Some(text(row, "project_name")?)
    } else {
        None
    };
    Ok(FilePlace {
        kind: OF_PROJECT,
        id: parse_uuid("id", &text(row, "id")?)?,
        project_id: Some(parse_uuid("project_id", &text(row, "project_id")?)?),
        project_name: name,
        provider,
        label: text(row, "name")?,
        root,
        is_for_all: false,
    })
}

impl Store {
    /// The folder the task is worked on in, those made for it or its parent
    /// and still in use, then that of its project.
    pub async fn task_file_places(
        &self,
        task: &Issue,
        scope: &ReadScope,
        wanted: Wanted,
    ) -> StoreResult<Vec<FilePlace>> {
        let mut places = Vec::new();
        if wanted != Wanted::Project {
            places = self.folders_made_for(task, scope).await?;
        }
        if wanted != Wanted::Task {
            let condition = project_read_condition("p", scope);
            let sql = format!(
                "SELECT w.id, w.project_id, w.name, w.source_type, w.cwd, \
                   CASE WHEN w.id = i.project_workspace_id THEN 1 ELSE 0 END AS named \
                 FROM issues i JOIN project_workspaces w ON w.company_id = i.company_id \
                   AND (w.id = i.project_workspace_id \
                     OR (w.project_id = i.project_id AND w.is_primary = 1)) \
                 JOIN projects p ON p.id = w.project_id AND p.company_id = w.company_id \
                 WHERE i.id = ? AND i.company_id = ? AND {} ORDER BY named DESC, w.id",
                condition.sql
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(task.id.to_string())
                .bind(task.company_id.to_string());
            for value in condition.binds {
                query = query.bind(value);
            }
            for row in &query.fetch_all(self.pool()).await? {
                places.push(project_place(row, false)?);
            }
        }
        Ok(places)
    }

    async fn folders_made_for(
        &self,
        task: &Issue,
        scope: &ReadScope,
    ) -> StoreResult<Vec<FilePlace>> {
        let rows = sqlx::query(
            "SELECT w.id, w.status, w.closed_at, w.cwd, w.provider_ref, w.provider_type, \
               w.strategy_type, w.metadata_json, w.source_issue_id, \
               CASE WHEN w.id = i.execution_workspace_id THEN 1 ELSE 0 END AS chosen \
             FROM issues i JOIN execution_workspaces w ON w.company_id = i.company_id \
               AND (w.id = i.execution_workspace_id \
                 OR (w.status = 'active' AND w.closed_at IS NULL \
                   AND (w.source_issue_id = i.id OR w.source_issue_id = i.parent_id))) \
             WHERE i.id = ? AND i.company_id = ? \
             ORDER BY chosen DESC, COALESCE(w.last_used_at, '') DESC, w.id",
        )
        .bind(task.id.to_string())
        .bind(task.company_id.to_string())
        .fetch_all(self.pool())
        .await?;
        // What was made for the parent is only for who may read that.
        let parent: BTreeSet<Uuid> = task.parent_id.into_iter().collect();
        let readable = self
            .readable_issue_ids(task.company_id, scope, &parent)
            .await?;
        let mut places = Vec::new();
        for row in &rows {
            let source = opt_text(row, "source_issue_id")?;
            let is_own =
                row.try_get::<i64, _>("chosen")? != 0 || source == Some(task.id.to_string());
            let mut readable = readable.iter();
            if !is_own && !readable.any(|parent| source == Some(parent.to_string())) {
                continue;
            }
            let provider = text(row, "provider_type")?;
            let provider = match provider.is_empty() {
                true => text(row, "strategy_type")?,
                false => provider,
            };
            let metadata = opt_json(row, "metadata_json")?.unwrap_or_default();
            let elsewhere = &metadata["remoteWorkspace"];
            let is_here = (elsewhere.is_null() || *elsewhere == false)
                && ["local_fs", "git_worktree"].contains(&provider.as_str())
                && text(row, "status")? == "active"
                && opt_text(row, "closed_at")?.is_none();
            let root = opt_text(row, "cwd")?.filter(|cwd| !cwd.is_empty());
            let root = root.or(opt_text(row, "provider_ref")?);
            places.push(FilePlace {
                kind: OF_TASK,
                id: parse_uuid("id", &text(row, "id")?)?,
                project_id: None,
                project_name: None,
                provider,
                label: LABEL.to_owned(),
                root: root.filter(|root| is_here && !root.is_empty()),
                is_for_all: is_own,
            });
        }
        Ok(places)
    }

    /// The workspaces of the projects of a company that `scope` may read, or
    /// the one with this id.
    pub async fn project_file_places(
        &self,
        company: Uuid,
        scope: &ReadScope,
        id: Option<Uuid>,
    ) -> StoreResult<Vec<FilePlace>> {
        let condition = project_read_condition("p", scope);
        let one = if id.is_some() { "AND w.id = ?" } else { "" };
        let sql = format!(
            "SELECT w.id, w.project_id, w.name, w.source_type, w.cwd, p.name AS project_name \
             FROM project_workspaces w JOIN projects p \
               ON p.id = w.project_id AND p.company_id = w.company_id \
             WHERE w.company_id = ? {one} AND {} \
             ORDER BY w.is_primary DESC, w.updated_at DESC, w.id",
            condition.sql
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
        if let Some(id) = id {
            query = query.bind(id.to_string());
        }
        for value in condition.binds {
            query = query.bind(value);
        }
        let rows = query.fetch_all(self.pool()).await?;
        rows.iter().map(|row| project_place(row, true)).collect()
    }
}
