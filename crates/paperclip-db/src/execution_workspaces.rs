//! The working copies of tasks, in lists (W2-40 E1; TS
//! `services/execution-workspaces.ts`).

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use sqlx::Row;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::project_workspaces::kind_of;
use super::resource_visibility::{ReadCondition, ReadScope, workspace_read_condition};
use super::{
    Store, StoreResult, execution_workspace_value, opt_json, opt_text, text,
    workspace_runtime_service_value,
};

/// The tasks the overview names for each workspace.
const OVERVIEW_TASKS: i64 = 4;

/// Which workspaces a list is about.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceFilter {
    pub ids: Option<Vec<Uuid>>,
    pub project_id: Option<String>,
    pub project_workspace_id: Option<String>,
    /// The task it was made for.
    pub issue_id: Option<String>,
    pub statuses: Vec<String>,
    pub not_archived: bool,
    pub reuse_eligible: bool,
    pub selectable_for_task: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Page {
    pub limit: i64,
    pub offset: i64,
}

/// One entry of the overview.
#[derive(Debug, Clone)]
pub struct WorkspaceOverviewRow {
    pub workspace: Value,
    pub project_name: Option<String>,
    pub task_count: i64,
    /// The newest ones.
    pub tasks: Vec<Value>,
}

fn marks(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// The text of a condition and its values, for the workspaces as `w`.
fn conditions(company_id: Uuid, scope: &ReadScope, filter: &WorkspaceFilter) -> ReadCondition {
    let read = workspace_read_condition(scope);
    let mut sql = format!("w.company_id = ? AND {}", read.sql);
    let mut binds = vec![company_id.to_string()];
    binds.extend(read.binds);
    if let Some(ids) = &filter.ids {
        // None of them is none, not all.
        sql.push_str(&format!(" AND w.id IN ({})", marks(ids.len())));
        binds.extend(ids.iter().map(Uuid::to_string));
    }
    for (column, value) in [
        ("project_id", &filter.project_id),
        ("project_workspace_id", &filter.project_workspace_id),
        ("source_issue_id", &filter.issue_id),
    ] {
        if let Some(value) = value {
            sql.push_str(&format!(" AND w.{column} = ?"));
            binds.push(value.clone());
        }
    }
    if !filter.statuses.is_empty() {
        let marks = marks(filter.statuses.len());
        sql.push_str(&format!(" AND w.status IN ({marks})"));
        binds.extend(filter.statuses.iter().cloned());
    }
    if filter.not_archived {
        sql.push_str(" AND w.status <> 'archived'");
    }
    if filter.selectable_for_task {
        sql.push_str(" AND w.status IN ('active', 'idle') AND w.closed_at IS NULL");
    }
    if filter.reuse_eligible {
        sql.push_str(
            " AND w.status IN ('active', 'idle', 'in_review') AND w.closed_at IS NULL \
             AND w.mode IN ('isolated_workspace', 'operator_branch', 'adapter_managed', \
               'cloud_sandbox')",
        );
    }
    ReadCondition { sql, binds }
}

impl Store {
    async fn rows_where(&self, sql: String, binds: Vec<String>) -> StoreResult<Vec<AnyRow>> {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for value in binds {
            query = query.bind(value);
        }
        Ok(query.fetch_all(self.pool()).await?)
    }

    /// The workspaces this reader may see, those used last first; with
    /// their services if asked for.
    pub async fn execution_workspaces(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        filter: &WorkspaceFilter,
        services: bool,
    ) -> StoreResult<Vec<Value>> {
        let found = conditions(company_id, scope, filter);
        let sql = format!(
            "SELECT w.* FROM execution_workspaces w WHERE {} \
             ORDER BY COALESCE(w.last_used_at, w.created_at) DESC, w.created_at DESC, w.id",
            found.sql
        );
        let rows = self.rows_where(sql, found.binds).await?;
        if services {
            return self.all_with_services(company_id, &rows).await;
        }
        let shown = rows.iter().map(|row| execution_workspace_value(row, None));
        shown.collect()
    }

    /// The same without their services, by id and from `after` on.
    pub async fn execution_workspace_page(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        filter: &WorkspaceFilter,
        after: Option<Uuid>,
        limit: i64,
    ) -> StoreResult<Vec<Value>> {
        let mut found = conditions(company_id, scope, filter);
        if let Some(after) = after {
            found.sql.push_str(" AND w.id > ?");
            found.binds.push(after.to_string());
        }
        let sql = format!(
            "SELECT w.* FROM execution_workspaces w WHERE {} ORDER BY w.id LIMIT {limit}",
            found.sql
        );
        let rows = self.rows_where(sql, found.binds).await?;
        let shown = rows.iter().map(|row| execution_workspace_value(row, None));
        shown.collect()
    }

    /// How many there are, and a page of them with their tasks.
    pub async fn execution_workspace_overview(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        filter: &WorkspaceFilter,
        page: Page,
    ) -> StoreResult<(i64, Vec<WorkspaceOverviewRow>)> {
        let found = conditions(company_id, scope, filter);
        let mut count = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM execution_workspaces w WHERE {}",
            found.sql
        )));
        for value in &found.binds {
            count = count.bind(value.clone());
        }
        let total = count.fetch_one(self.pool()).await?;
        let sql = format!(
            "SELECT w.*, p.name AS project_name \
             FROM execution_workspaces w \
             LEFT JOIN projects p ON p.id = w.project_id AND p.company_id = w.company_id \
             WHERE {} ORDER BY COALESCE(w.last_used_at, w.created_at) DESC, w.updated_at DESC, \
               w.id LIMIT {} OFFSET {}",
            found.sql, page.limit, page.offset
        );
        let rows = self.rows_where(sql, found.binds).await?;
        if rows.is_empty() {
            return Ok((total, Vec::new()));
        }
        let ids = rows.iter().map(|row| text(row, "id"));
        let ids = ids.collect::<StoreResult<Vec<_>>>()?;
        // Whoever sees a workspace may read every task in it.
        let sql = format!(
            "SELECT * FROM (SELECT i.execution_workspace_id, i.id, i.identifier, i.title, \
               i.status, i.priority, i.updated_at, \
               COUNT(*) OVER (PARTITION BY i.execution_workspace_id) AS task_count, \
               ROW_NUMBER() OVER (PARTITION BY i.execution_workspace_id \
                 ORDER BY i.updated_at DESC, i.id) AS place \
             FROM issues i WHERE i.company_id = ? AND i.hidden_at IS NULL \
               AND i.harness_kind IS NULL \
               AND i.execution_workspace_id IN ({})) t \
             WHERE t.place <= {OVERVIEW_TASKS} ORDER BY t.execution_workspace_id, t.place",
            marks(ids.len())
        );
        let binds = std::iter::once(company_id.to_string()).chain(ids).collect();
        let mut tasks: HashMap<String, (i64, Vec<Value>)> = HashMap::new();
        for row in &self.rows_where(sql, binds).await? {
            let of = tasks.entry(text(row, "execution_workspace_id")?);
            let (count, listed) = of.or_default();
            *count = row.try_get("task_count")?;
            listed.push(json!({
                "id": text(row, "id")?,
                "identifier": opt_text(row, "identifier")?,
                "title": text(row, "title")?,
                "status": text(row, "status")?,
                "priority": text(row, "priority")?,
                "updatedAt": text(row, "updated_at")?,
            }));
        }
        let shown = self.all_with_services(company_id, &rows).await?;
        let entries = rows.iter().zip(shown).map(|(row, workspace)| {
            let (task_count, tasks) = tasks.remove(&text(row, "id")?).unwrap_or_default();
            Ok(WorkspaceOverviewRow {
                workspace,
                project_name: opt_text(row, "project_name")?,
                task_count,
                tasks,
            })
        });
        Ok((total, entries.collect::<StoreResult<_>>()?))
    }

    /// One with its services, as [`Self::all_with_services`] has them.
    pub(super) async fn with_services(&self, row: &AnyRow) -> StoreResult<Value> {
        let company_id = super::parse_uuid("company_id", &text(row, "company_id")?)?;
        let rows = std::slice::from_ref(row);
        let mut shown = self.all_with_services(company_id, rows).await?;
        Ok(shown.pop().unwrap_or_default())
    }

    /// Each with its own services, the newest of each kind first. One that
    /// shares the folder of its project, and says nothing of its own, has in
    /// `folder` what is set up to run there and what does. A service has the
    /// `commandId` it is set up under. Which of them count is for the reader
    /// of the settings to say.
    async fn all_with_services(
        &self,
        company_id: Uuid,
        rows: &[AnyRow],
    ) -> StoreResult<Vec<Value>> {
        let mut ids = Vec::new();
        let mut folders = Vec::new();
        for row in rows {
            ids.push(text(row, "id")?);
            let metadata = opt_json(row, "metadata_json")?.unwrap_or_default();
            let own = metadata["config"]["workspaceRuntime"].as_object();
            let shares = text(row, "mode")? == "shared_workspace"
                && own.is_none_or(serde_json::Map::is_empty);
            let folder = opt_text(row, "project_workspace_id")?;
            folders.push(folder.filter(|_| shares));
        }
        let shared: HashSet<&String> = folders.iter().flatten().collect();
        let (some, of_folders) = (json!(ids).to_string(), json!(shared).to_string());
        let company = company_id.to_string();
        let sql = "SELECT id, metadata FROM project_workspaces WHERE company_id = ? \
             AND id IN (SELECT value FROM json_each(?))";
        let mut set_up = HashMap::new();
        for row in &self
            .rows_where(sql.to_owned(), vec![company.clone(), of_folders.clone()])
            .await?
        {
            let metadata = opt_json(row, "metadata")?.unwrap_or_default();
            let runtime = metadata["runtimeConfig"]["workspaceRuntime"].clone();
            set_up.insert(text(row, "id")?, runtime);
        }
        let sql = "SELECT * FROM workspace_runtime_services WHERE company_id = ? \
             AND (execution_workspace_id IN (SELECT value FROM json_each(?)) \
               OR (scope_type = 'project_workspace' AND execution_workspace_id IS NULL \
                 AND project_workspace_id IN (SELECT value FROM json_each(?)))) \
             ORDER BY updated_at DESC, created_at DESC, id DESC";
        let mut seen = HashSet::new();
        let mut services: HashMap<String, Vec<Value>> = HashMap::new();
        for row in &self
            .rows_where(sql.to_owned(), vec![company, some, of_folders])
            .await?
        {
            let mut service = workspace_runtime_service_value(row)?;
            let place = opt_text(row, "execution_workspace_id")?;
            let Some(place) = place.or(opt_text(row, "project_workspace_id")?) else {
                continue;
            };
            if seen.insert((place.clone(), kind_of(&service))) {
                service["commandId"] = json!(opt_text(row, "command_id")?);
                services.entry(place).or_default().push(service);
            }
        }
        let of = |place: &String| services.get(place).cloned().unwrap_or_default();
        let shown = rows.iter().zip(ids.iter().zip(&folders));
        let shown = shown.map(|(row, (id, folder))| {
            let mut workspace = execution_workspace_value(row, Some(of(id)))?;
            if let Some(folder) = folder {
                workspace["folder"] = json!({
                    "workspaceRuntime": set_up.get(folder),
                    "services": of(folder),
                });
            }
            Ok(workspace)
        });
        shown.collect()
    }
}
