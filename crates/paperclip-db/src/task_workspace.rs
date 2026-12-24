//! Where somebody wants a task to be worked on (W2-40 E2b).

use serde_json::Value;
use sqlx::AnyConnection;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, now, opt_json, opt_text};

/// What is saved with a task.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskWorkspace {
    pub project_workspace_id: Option<Uuid>,
    pub preference: Option<String>,
    pub settings: Option<Value>,
}

/// New values. What is `None` stays; `Some(None)` clears.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskWorkspaceChange {
    pub project_workspace_id: Option<Option<Uuid>>,
    pub preference: Option<Option<String>>,
    pub settings: Option<Option<Value>>,
}

/// What a package brings along about a project. It names no command that runs
/// here and no folder of this host.
pub(super) fn settle_imported_policy(policy: &mut Value) {
    let Some(parts) = policy.as_object_mut() else {
        return;
    };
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

impl Store {
    pub async fn task_workspace(&self, issue_id: Uuid) -> StoreResult<TaskWorkspace> {
        let row = sqlx::query(
            "SELECT project_workspace_id, execution_workspace_preference, \
             execution_workspace_settings FROM issues WHERE id = ?",
        )
        .bind(issue_id.to_string())
        .fetch_optional(self.pool())
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("issue {issue_id}")))?;
        let workspace = opt_text(&row, "project_workspace_id")?;
        let workspace = workspace.map(|id| super::parse_uuid("project_workspace_id", &id));
        Ok(TaskWorkspace {
            project_workspace_id: workspace.transpose()?,
            preference: opt_text(&row, "execution_workspace_preference")?,
            settings: opt_json(&row, "execution_workspace_settings")?,
        })
    }

    pub async fn change_task_workspace(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        change: &TaskWorkspaceChange,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        save_on(&mut tx, company_id, issue_id, change).await?;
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
    use serde_json::json;

    use super::*;

    #[test]
    fn a_package_names_no_command() {
        let mut policy = json!({
            "enabled": true,
            "workspaceRuntime": { "services": [{ "command": "x" }] },
            "workspaceStrategy": {
                "type": "git_worktree", "baseRef": "main", "worktreeParentDir": "/x",
                "provisionCommand": "x", "runtimeProvisionCommand": "x", "teardownCommand": "x",
            },
        });
        settle_imported_policy(&mut policy);
        let left = json!({
            "enabled": true,
            "workspaceStrategy": { "type": "git_worktree", "baseRef": "main" },
        });
        assert_eq!(policy, left);
        let mut odd = json!("x");
        settle_imported_policy(&mut odd);
        assert_eq!(odd, json!("x"));
    }
}
