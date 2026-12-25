//! Where somebody wants a task to be worked on (W2-40 E2b).

use std::collections::HashMap;

use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::workspace_choice::Selection;
use super::{Store, StoreError, StoreResult, fmt_time, now, opt_json, opt_text};

/// What is saved with a task.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskWorkspace {
    pub project_workspace_id: Option<Uuid>,
    pub preference: Option<String>,
    pub settings: Option<Value>,
    /// Somebody without the right to name commands said what branch it is,
    /// and nobody with that right agreed since.
    pub refs_unconfirmed: bool,
    /// Its workspace is one of another project than it is in.
    pub elsewhere: bool,
    /// What it is tied to on this host.
    pub bound: Option<Uuid>,
    /// Counts each change of these.
    pub revision: i64,
    /// What somebody chose, as it is told.
    pub selection: Option<Value>,
    /// What the next run takes over.
    pub pending: Option<Value>,
}

/// What the settings of a task say about its branch.
pub fn named_refs(settings: Option<&Value>) -> [Option<&Value>; 2] {
    ["baseRef", "branchTemplate"].map(|key| {
        let named = settings.map(|settings| &settings["workspaceStrategy"][key]);
        named.filter(|named| !named.is_null())
    })
}

/// New values. What is `None` stays; `Some(None)` clears.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskWorkspaceChange {
    pub project_workspace_id: Option<Option<Uuid>>,
    pub preference: Option<Option<String>>,
    pub settings: Option<Option<Value>>,
    pub refs_unconfirmed: Option<bool>,
}

/// What a package brings along about a project. It names no command that runs
/// here and no folder of this host. A package knows its workspaces by keys, which
/// have these ids here.
pub(super) fn settle_imported_policy(policy: &mut Value, workspaces: &HashMap<String, String>) {
    let Some(parts) = policy.as_object_mut() else {
        return;
    };
    parts.remove("defaultProjectWorkspaceId");
    let usual = parts.remove("defaultProjectWorkspaceKey");
    let usual = usual.as_ref().and_then(Value::as_str);
    if let Some(id) = usual.and_then(|key| workspaces.get(key)) {
        parts.insert("defaultProjectWorkspaceId".to_owned(), json!(id));
    }
    parts.remove("workspaceRuntime");
    let strategy = parts.get_mut("workspaceStrategy");
    if let Some(strategy) = strategy.and_then(Value::as_object_mut) {
        for key in [
            "provisionCommand",
            "runtimeProvisionCommand",
            "teardownCommand",
            "worktreeParentDir",
        ] {
            strategy.remove(key);
        }
    }
}

/// The workspace has to be one of the project of the task.
pub(super) async fn save_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    change: &TaskWorkspaceChange,
) -> StoreResult<()> {
    if *change == TaskWorkspaceChange::default() {
        return Ok(());
    }
    let mut sets = vec!["updated_at = ?"];
    let mut binds = vec![Some(fmt_time(now()))];
    if let Some(workspace) = &change.project_workspace_id {
        if let Some(workspace) = workspace {
            let found: Option<String> = sqlx::query_scalar(
                "SELECT w.id FROM project_workspaces w JOIN issues i \
                   ON i.project_id = w.project_id AND i.company_id = w.company_id \
                 WHERE w.id = ? AND i.id = ? AND i.company_id = ?",
            )
            .bind(workspace.to_string())
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            if found.is_none() {
                return Err(StoreError::Conflict(
                    "Project workspace must belong to the selected project".to_owned(),
                ));
            }
        }
        sets.push("project_workspace_id = ?");
        binds.push(workspace.map(|id| id.to_string()));
    }
    if let Some(preference) = &change.preference {
        sets.push("execution_workspace_preference = ?");
        binds.push(preference.clone());
    }
    if let Some(settings) = &change.settings {
        sets.push("execution_workspace_settings = ?");
        binds.push(settings.as_ref().map(Value::to_string));
    }
    if let Some(unconfirmed) = change.refs_unconfirmed {
        sets.push(if unconfirmed {
            "workspace_refs_unconfirmed = 1"
        } else {
            "workspace_refs_unconfirmed = 0"
        });
    }
    let sql = format!(
        "UPDATE issues SET {} WHERE id = ? AND company_id = ?",
        sets.join(", ")
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for value in binds {
        query = query.bind(value);
    }
    let saved = query
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *conn)
        .await?;
    if saved.rows_affected() == 0 {
        return Err(StoreError::NotFound(format!("issue {issue_id}")));
    }
    Ok(())
}

/// What a new task takes over from the one it is placed under, in the same
/// project: how work is set up, never where (TS
/// `buildIndependentTaskWorkspaceSettings`). A branch somebody named is the
/// other task's own.
pub fn inherited(parent: &TaskWorkspace) -> TaskWorkspace {
    // Nor does a choice of another project's workspace go along.
    if parent.project_workspace_id.is_none() || parent.elsewhere {
        return TaskWorkspace::default();
    }
    let mut settings = parent.settings.clone().unwrap_or_default();
    if let Some(settings) = settings.as_object_mut() {
        let mode = settings.get("mode").and_then(Value::as_str);
        if matches!(mode, Some("inherit" | "operator_branch" | "reuse_existing")) {
            settings.remove("mode");
        }
        settings.retain(|_, value| !value.is_null());
    }
    let some = settings.as_object().is_some_and(|parts| !parts.is_empty());
    let settings = some.then_some(settings);
    let named = named_refs(settings.as_ref()).iter().any(Option::is_some);
    TaskWorkspace {
        project_workspace_id: parent.project_workspace_id,
        preference: None,
        refs_unconfirmed: parent.refs_unconfirmed && named,
        settings,
        ..TaskWorkspace::default()
    }
}

impl TaskWorkspaceChange {
    /// The fields that differ from what is saved, by their names.
    pub fn changed(&self, saved: &TaskWorkspace) -> Vec<&'static str> {
        let differs = [
            (
                "projectWorkspaceId",
                self.project_workspace_id
                    .is_some_and(|new| new != saved.project_workspace_id),
            ),
            (
                "executionWorkspacePreference",
                self.preference
                    .as_ref()
                    .is_some_and(|new| *new != saved.preference),
            ),
            (
                "executionWorkspaceSettings",
                self.settings
                    .as_ref()
                    .is_some_and(|new| *new != saved.settings),
            ),
        ];
        let differs = differs.into_iter().filter(|(_, differs)| *differs);
        differs.map(|(name, _)| name).collect()
    }
}

pub(super) async fn read_on(
    conn: &mut AnyConnection,
    issue_id: Uuid,
) -> StoreResult<TaskWorkspace> {
    let row = sqlx::query(
        "SELECT project_workspace_id, execution_workspace_preference, \
         execution_workspace_settings, workspace_refs_unconfirmed, execution_workspace_id, \
         workspace_binding_revision, workspace_selection, workspace_pending_selection, \
         (SELECT COUNT(*) FROM project_workspaces w WHERE w.id = issues.project_workspace_id \
           AND w.project_id IS NOT issues.project_id) AS elsewhere \
         FROM issues WHERE id = ?",
    )
    .bind(issue_id.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| StoreError::NotFound(format!("issue {issue_id}")))?;
    let workspace = opt_text(&row, "project_workspace_id")?;
    let workspace = workspace.map(|id| super::parse_uuid("project_workspace_id", &id));
    let bound = opt_text(&row, "execution_workspace_id")?;
    let bound = bound.map(|id| super::parse_uuid("execution_workspace_id", &id));
    Ok(TaskWorkspace {
        project_workspace_id: workspace.transpose()?,
        preference: opt_text(&row, "execution_workspace_preference")?,
        settings: opt_json(&row, "execution_workspace_settings")?,
        refs_unconfirmed: row.try_get::<i64, _>("workspace_refs_unconfirmed")? != 0,
        elsewhere: row.try_get::<i64, _>("elsewhere")? != 0,
        bound: bound.transpose()?,
        revision: row.try_get("workspace_binding_revision")?,
        selection: opt_json(&row, "workspace_selection")?,
        pending: opt_json(&row, "workspace_pending_selection")?,
    })
}

/// What a new task gets when whoever makes it says nothing of it.
pub(super) async fn taken_over_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    parent_id: Option<Uuid>,
    project_id: Option<Uuid>,
) -> StoreResult<TaskWorkspaceChange> {
    let (Some(parent), Some(project)) = (parent_id, project_id) else {
        return Ok(TaskWorkspaceChange::default());
    };
    let same: Option<String> = sqlx::query_scalar(
        "SELECT id FROM issues WHERE id = ? AND project_id = ? AND company_id = ?",
    )
    .bind(parent.to_string())
    .bind(project.to_string())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    if same.is_none() {
        return Ok(TaskWorkspaceChange::default());
    }
    let taken = inherited(&read_on(conn, parent).await?);
    Ok(TaskWorkspaceChange {
        project_workspace_id: taken.project_workspace_id.map(Some),
        preference: None,
        refs_unconfirmed: taken.refs_unconfirmed.then_some(true),
        settings: taken.settings.map(Some),
    })
}

pub(super) fn changed_meanwhile() -> StoreError {
    StoreError::Conflict(
        "Somebody else changed this meanwhile. Read it again, then change it.".to_owned(),
    )
}

impl Store {
    /// The policy of a project, in place of the one that was looked at.
    pub async fn replace_project_policy(
        &self,
        company_id: Uuid,
        project_id: Uuid,
        saved: &Value,
        policy: &Value,
        refs_confirmed: Option<bool>,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT execution_workspace_policy FROM projects WHERE id = ? AND company_id = ?",
        )
        .bind(project_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("project {project_id}")))?;
        let now_saved = opt_json(&row, "execution_workspace_policy")?.unwrap_or_default();
        if now_saved != *saved {
            return Err(changed_meanwhile());
        }
        sqlx::query(
            "UPDATE projects SET execution_workspace_policy = ?, updated_at = ?, \
             workspace_refs_unconfirmed = COALESCE(?, workspace_refs_unconfirmed) WHERE id = ?",
        )
        .bind((!policy.is_null()).then(|| policy.to_string()))
        .bind(fmt_time(now()))
        .bind(refs_confirmed.map(|confirmed| i64::from(!confirmed)))
        .bind(project_id.to_string())
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
    }

    pub async fn task_workspace(&self, issue_id: Uuid) -> StoreResult<TaskWorkspace> {
        let mut conn = self.pool().acquire().await?;
        read_on(&mut conn, issue_id).await
    }

    /// In place of what was looked at. It takes the place of what somebody
    /// chose, also of what still waits.
    pub async fn change_task_workspace(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        saved: &TaskWorkspace,
        change: &TaskWorkspaceChange,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        // Not that a run was tied to its worktree meanwhile.
        let found = TaskWorkspace {
            bound: saved.bound,
            revision: saved.revision,
            ..read_on(&mut tx, issue_id).await?
        };
        let waits = |task: &TaskWorkspace| task.pending.as_ref().map(|all| all["intent"].clone());
        let found_waits = waits(&found);
        let found = TaskWorkspace {
            pending: saved.pending.clone(),
            ..found
        };
        if found != *saved || found_waits != waits(saved) {
            return Err(changed_meanwhile());
        }
        // Without the choice it works in its own project, and not in the
        // working copy of another task.
        let chosen = saved.chosen().ok().flatten();
        let unties = saved.elsewhere || matches!(chosen, Some(Selection::Existing { .. }));
        let mut change = change.clone();
        if !change.changed(saved).is_empty() {
            if saved.elsewhere && change.project_workspace_id.is_none() {
                change.project_workspace_id = Some(None);
            }
            sqlx::query(
                "UPDATE issues SET workspace_binding_revision = workspace_binding_revision + 1, \
                 workspace_selection = NULL, workspace_pending_selection = NULL, \
                 execution_workspace_id = CASE WHEN ? = 1 THEN NULL \
                   ELSE execution_workspace_id END WHERE id = ?",
            )
            .bind(i64::from(unties))
            .bind(issue_id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        save_on(&mut tx, company_id, issue_id, &change).await?;
        Ok(tx.commit().await?)
    }

    pub async fn project_has_workspace(
        &self,
        company_id: Uuid,
        project_id: Uuid,
        workspace_id: Uuid,
    ) -> StoreResult<bool> {
        let found: Option<String> = sqlx::query_scalar(
            "SELECT id FROM project_workspaces WHERE id = ? AND project_id = ? AND company_id = ?",
        )
        .bind(workspace_id.to_string())
        .bind(project_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(self.pool())
        .await?;
        Ok(found.is_some())
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn a_package_names_no_command() {
        let ids = HashMap::from([("main".to_owned(), "its id".to_owned())]);
        let mut policy = json!({
            "enabled": true, "defaultProjectWorkspaceKey": "main",
            "workspaceRuntime": { "services": [{ "command": "x" }] },
            "workspaceStrategy": {
                "type": "git_worktree", "baseRef": "main", "worktreeParentDir": "/x",
                "provisionCommand": "x", "runtimeProvisionCommand": "x", "teardownCommand": "x",
            },
        });
        settle_imported_policy(&mut policy, &ids);
        let left = json!({
            "enabled": true, "defaultProjectWorkspaceId": "its id",
            "workspaceStrategy": { "type": "git_worktree", "baseRef": "main" },
        });
        assert_eq!(policy, left);
        // The ids of another company say nothing here.
        let mut other = json!({ "defaultProjectWorkspaceId": "x", "enabled": true });
        settle_imported_policy(&mut other, &ids);
        assert_eq!(other, json!({ "enabled": true }));
        let mut odd = json!("x");
        settle_imported_policy(&mut odd, &ids);
        assert_eq!(odd, json!("x"));
    }
}
