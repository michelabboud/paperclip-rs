//! The workspace somebody chose for a task (W2-41 T1; TS
//! `selectTaskWorkspace` and `applyPendingTaskWorkspaceSelection` in
//! `services/execution-workspaces.ts`). A choice waits until the next run of
//! the task begins.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::resource_visibility::{WORKSPACE_TASKS, private_project};
use super::task_workspace::{TaskWorkspace, changed_meanwhile, read_on};
use super::task_worktrees::{CORRECTING, MAKING, OWN};
use super::workspace_operations::still_runs_on;
use super::{Store, StoreError, StoreResult, fmt_time, now, opt_json, opt_text};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    /// In the folder of the source itself.
    Shared,
    /// In a working copy the task has for itself.
    ManagedIsolated,
}

impl SourceMode {
    /// As the settings of a task say it.
    pub fn setting(self) -> &'static str {
        match self {
            Self::Shared => "shared_workspace",
            Self::ManagedIsolated => "isolated_workspace",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Selection {
    /// A folder of its own, without files of a project.
    TaskDirectory {},
    /// The working copy of another task.
    #[serde(rename_all = "camelCase")]
    Existing { workspace_id: Uuid },
    /// A workspace of a project, also of another one than the task is in.
    #[serde(rename_all = "camelCase")]
    ConfiguredSource {
        project_workspace_id: Uuid,
        mode: SourceMode,
    },
}

/// What somebody asks for. The same key asks for the same thing again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedSelection {
    pub selection: Selection,
    pub key: String,
    /// What they looked at.
    pub revision: i64,
}

/// What became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnsweredSelection {
    /// It waits for the next run.
    Scheduled(i64),
    /// A run took it over.
    Applied(i64),
}

/// A workspace of a project, as a choice needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSource {
    pub project_id: Uuid,
    pub has_folder: bool,
    pub repo_url: Option<String>,
    /// Commands, jobs or services are set up for it.
    pub has_commands: bool,
}

/// The working copy of a task, as another one needs to know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedWorktree {
    pub project_id: Option<Uuid>,
    pub project_workspace_id: Option<Uuid>,
    /// The task it was made for.
    pub source: Uuid,
    /// Commands or services are set up for it.
    pub has_commands: bool,
    /// People who see it now would not any more, as the task that joins is
    /// hidden from them.
    pub hides: bool,
}

/// Whether a run may begin in a worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entered {
    /// It is the one that works there.
    Yes,
    /// Another run works there, or its branch is put right.
    NotYet,
    /// It is closed, or being closed.
    Closed,
}

/// The run `h` works, or its processes have not ended yet.
const BUSY: &str = "(h.status = 'running' OR h.tree_executor_boot_id IS NOT NULL)";
/// A run works in `w`, whatever its task is tied to by now.
pub(super) const WORKED_IN: &str = "EXISTS (SELECT 1 FROM heartbeat_runs h \
     WHERE h.id = w.working_run_id \
       AND (h.status = 'running' OR h.tree_executor_boot_id IS NOT NULL))";

/// How many workspaces that the run of this task would work in hold another
/// run. Both are SQL of ours.
pub(super) fn held_by_others(run: &str, task: &str) -> String {
    format!(
        "SELECT COUNT(*) FROM execution_workspaces w JOIN heartbeat_runs h \
           ON h.id = w.working_run_id AND h.id <> {run} AND {BUSY} \
         WHERE w.closed_at IS NULL AND w.id IN ( \
           SELECT CASE WHEN workspace_pending_selection IS NULL THEN execution_workspace_id END \
             FROM issues WHERE id = {task} \
           UNION SELECT id FROM execution_workspaces WHERE source_issue_id = {task} \
           UNION SELECT CASE WHEN json_valid(workspace_pending_selection) THEN json_extract( \
             workspace_pending_selection, '$.intent.selection.workspaceId') END \
             FROM issues WHERE id = {task})"
    )
}

/// Whether another run works where this one would, so that it stays queued.
pub(super) async fn held_on(
    conn: &mut AnyConnection,
    issue_id: Uuid,
    run_id: Uuid,
) -> StoreResult<bool> {
    let issue = issue_id.to_string();
    let held: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(held_by_others("?", "?")))
        .bind(run_id.to_string())
        .bind(&issue)
        .bind(&issue)
        .bind(&issue)
        .fetch_one(&mut *conn)
        .await?;
    Ok(held > 0)
}

/// Keep the worktree a run that begins will work in for it.
pub(super) async fn reserve_on(
    conn: &mut AnyConnection,
    issue_id: Uuid,
    run_id: Uuid,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE execution_workspaces SET working_run_id = ? \
         WHERE closed_at IS NULL AND status <> 'archived' AND id = ( \
           SELECT CASE WHEN workspace_pending_selection IS NULL THEN execution_workspace_id \
             WHEN json_valid(workspace_pending_selection) THEN json_extract( \
               workspace_pending_selection, '$.intent.selection.workspaceId') END \
           FROM issues WHERE id = ?)",
    )
    .bind(run_id.to_string())
    .bind(issue_id.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Let go of what was kept for a run that works elsewhere, or in `but` alone.
pub(super) async fn let_go_on(
    conn: &mut AnyConnection,
    run_id: Uuid,
    but: Option<Uuid>,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE execution_workspaces SET working_run_id = NULL \
         WHERE working_run_id = ? AND id IS NOT ?",
    )
    .bind(run_id.to_string())
    .bind(but.map(|id| id.to_string()))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Let go of a task that is deleted, where others work too: once it is gone,
/// nobody can be asked whether they may read it. One that not all of them saw
/// goes on hiding what it did there.
pub(super) async fn leave_on(conn: &mut AnyConnection, issue_id: Uuid) -> StoreResult<()> {
    let sql = format!(
        "UPDATE execution_workspaces SET metadata_json = json_remove(metadata_json, \
           '$.{WORKSPACE_TASKS}.\"' || ?1 || '\"') \
         WHERE source_issue_id <> ?1 AND CASE WHEN json_valid(metadata_json) THEN json_type( \
             metadata_json, '$.{WORKSPACE_TASKS}.\"' || ?1 || '\"') END IS NOT NULL \
           AND EXISTS (SELECT 1 FROM issues i LEFT JOIN projects p ON p.id = i.project_id \
             WHERE i.id = ?1 AND i.company_id = execution_workspaces.company_id \
               AND i.visibility = 'open' AND i.privacy_parent_issue_id IS NULL \
               AND (p.id IS NULL OR p.visibility = 'open' \
                 OR p.id = execution_workspaces.project_id))"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(issue_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Not for the tasks of others while it is made, or closed.
const SHARED: &str = "w.provider_type = 'git_worktree' \
     AND w.status IN ('active', 'idle', 'in_review') \
     AND w.closed_at IS NULL AND w.opened_at IS NOT NULL AND w.provider_ref IS NOT NULL";

fn selection_in(intent: &Value) -> StoreResult<Selection> {
    let selection = intent["selection"].clone();
    serde_json::from_value(selection)
        .map_err(|err| StoreError::InvalidData("workspace selection".to_owned(), err.to_string()))
}

impl TaskWorkspace {
    /// What is chosen for the task now.
    pub fn chosen(&self) -> StoreResult<Option<Selection>> {
        self.selection.as_ref().map(selection_in).transpose()
    }

    /// What its next run takes over.
    pub fn waiting(&self) -> StoreResult<Option<Selection>> {
        let intent = self.pending.as_ref().map(|pending| &pending["intent"]);
        intent.map(selection_in).transpose()
    }

    /// The answer to what was asked for before. `None` when it is new.
    pub fn answered(&self, asked: &AskedSelection) -> StoreResult<Option<AnsweredSelection>> {
        let intents = [
            (self.selection.as_ref(), true),
            (self.pending.as_ref().map(|all| &all["intent"]), false),
        ];
        for (intent, applied) in intents {
            let Some(intent) = intent.filter(|one| one["request"]["key"] == *asked.key) else {
                continue;
            };
            let same = intent["request"]["expectedBindingRevision"] == asked.revision
                && selection_in(intent)? == asked.selection;
            if !same {
                return Err(StoreError::Conflict(
                    "This request key was already used to choose something else".to_owned(),
                ));
            }
            return Ok(Some(if applied {
                AnsweredSelection::Applied(self.revision)
            } else {
                AnsweredSelection::Scheduled(self.revision)
            }));
        }
        if self.revision != asked.revision {
            return Err(StoreError::Conflict(
                "The workspace of this task changed meanwhile. Look at it again, then choose."
                    .to_owned(),
            ));
        }
        Ok(None)
    }
}

impl Store {
    pub async fn workspace_source(
        &self,
        company_id: Uuid,
        id: Uuid,
    ) -> StoreResult<Option<WorkspaceSource>> {
        let row = sqlx::query(
            "SELECT project_id, cwd, repo_url, setup_command, cleanup_command, metadata \
             FROM project_workspaces WHERE id = ? AND company_id = ?",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let filled = |column| -> StoreResult<bool> {
            Ok(opt_text(&row, column)?.is_some_and(|text| !text.trim().is_empty()))
        };
        let metadata = super::opt_json_value(&row, "metadata")?.unwrap_or_default();
        let runtime = metadata["runtimeConfig"]["workspaceRuntime"].as_object();
        Ok(Some(WorkspaceSource {
            project_id: super::parse_uuid("project_id", &super::text(&row, "project_id")?)?,
            has_folder: filled("cwd")?,
            repo_url: opt_text(&row, "repo_url")?,
            has_commands: filled("setup_command")?
                || filled("cleanup_command")?
                || runtime.is_some_and(|runtime| !runtime.is_empty()),
        }))
    }

    /// Have the next run of a task take this over, in place of what was
    /// looked at.
    pub async fn select_task_workspace(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        saved: &TaskWorkspace,
        asked: &AskedSelection,
    ) -> StoreResult<AnsweredSelection> {
        let mut tx = self.begin_write().await?;
        let found = read_on(&mut tx, issue_id).await?;
        if let Some(answer) = found.answered(asked)? {
            return Ok(answer);
        }
        if found != *saved {
            return Err(changed_meanwhile());
        }
        let next = found.revision + 1;
        let pending = json!({
            "version": 1,
            "requestKey": asked.key,
            "expectedBindingRevision": next,
            "intent": {
                "version": 1,
                "request": { "key": asked.key, "expectedBindingRevision": asked.revision },
                "selection": asked.selection,
                "source": "explicit",
            },
        });
        let done = sqlx::query(
            "UPDATE issues SET workspace_pending_selection = ?, workspace_binding_revision = ?, \
             updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(pending.to_string())
        .bind(next)
        .bind(fmt_time(now()))
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("issue {issue_id}")));
        }
        tx.commit().await?;
        Ok(AnsweredSelection::Scheduled(next))
    }

    /// Take over what waits, for a run that begins and may use it. What was
    /// looked at is `saved`. The worktree it had stays the task's.
    pub async fn take_over_selection(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        run_id: Uuid,
        saved: &TaskWorkspace,
    ) -> StoreResult<()> {
        let Some(waiting) = saved.waiting()? else {
            return Ok(());
        };
        let mut tx = self.begin_write().await?;
        if read_on(&mut tx, issue_id).await? != *saved {
            return Err(changed_meanwhile());
        }
        let others: i64 = sqlx::query(
            "SELECT COUNT(*) AS others FROM heartbeat_runs \
             WHERE issue_id = ? AND id <> ? AND status = 'running'",
        )
        .bind(issue_id.to_string())
        .bind(run_id.to_string())
        .fetch_one(&mut *tx)
        .await?
        .try_get("others")?;
        if others > 0 {
            return Err(StoreError::Conflict(
                "Another run of this task has not ended, so its workspace is not changed yet. \
                 Try again."
                    .to_owned(),
            ));
        }
        let stamp = fmt_time(now());
        let (source, mode, tied) = match waiting {
            Selection::TaskDirectory {} => (None, SourceMode::Shared, None),
            Selection::ConfiguredSource {
                project_workspace_id,
                mode,
            } => (Some(project_workspace_id.to_string()), mode, None),
            Selection::Existing { workspace_id } => {
                // From here on it is not closed while the task is open.
                let sql = format!(
                    "SELECT w.project_workspace_id, w.metadata_json FROM execution_workspaces w \
                     WHERE w.id = ? AND w.company_id = ? AND {SHARED}"
                );
                let row = sqlx::query(sqlx::AssertSqlSafe(sql))
                    .bind(workspace_id.to_string())
                    .bind(company_id.to_string())
                    .fetch_optional(&mut *tx)
                    .await?;
                let row = row.ok_or_else(|| {
                    StoreError::Conflict(
                        "The workspace chosen for this task was closed. Choose another one."
                            .to_owned(),
                    )
                })?;
                let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
                let mut metadata = metadata.unwrap_or(json!({}));
                if !metadata[WORKSPACE_TASKS].is_object() {
                    metadata[WORKSPACE_TASKS] = json!({});
                }
                metadata[WORKSPACE_TASKS][issue_id.to_string()] = json!(true);
                sqlx::query(
                    "UPDATE execution_workspaces SET metadata_json = ?, updated_at = ? \
                     WHERE id = ?",
                )
                .bind(metadata.to_string())
                .bind(&stamp)
                .bind(workspace_id.to_string())
                .execute(&mut *tx)
                .await?;
                let source = opt_text(&row, "project_workspace_id")?;
                let tied = Some(workspace_id.to_string());
                (source, SourceMode::ManagedIsolated, tied)
            }
        };
        let intent = saved.pending.as_ref().map(|all| all["intent"].to_string());
        // Whether its branch was agreed to stays: work may have begun there.
        sqlx::query(
            "UPDATE issues SET workspace_selection = ?, workspace_pending_selection = NULL, \
             workspace_binding_revision = workspace_binding_revision + 1, \
             execution_workspace_id = ?, project_workspace_id = ?, \
             execution_workspace_preference = NULL, execution_workspace_settings = ?, \
             updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(intent)
        .bind(tied)
        .bind(source)
        .bind(json!({ "mode": mode.setting() }).to_string())
        .bind(stamp)
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
    }

    /// One that can be shared with `issue_id`, while it is in use.
    pub async fn shared_worktree(
        &self,
        company_id: Uuid,
        id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<Option<SharedWorktree>> {
        // As far up as reading a task goes.
        let private_above = private_project("b");
        let sql = format!(
            "SELECT w.project_id, w.project_workspace_id, w.source_issue_id, w.metadata_json, \
               (WITH RECURSIVE above (id) AS (SELECT ? UNION \
                  SELECT a.privacy_parent_issue_id FROM issues a JOIN above ON above.id = a.id \
                  JOIN issues b ON b.id = a.privacy_parent_issue_id \
                    AND (b.visibility <> 'open' OR {private_above})) \
                SELECT COUNT(*) FROM issues g LEFT JOIN projects p ON p.id = g.project_id \
                WHERE g.id = ? AND (((g.visibility <> 'open' \
                    OR g.privacy_parent_issue_id IS NOT NULL) \
                    AND h.id NOT IN (SELECT id FROM above)) \
                  OR (p.visibility <> 'open' AND g.project_id IS NOT w.project_id))) AS hides \
             FROM execution_workspaces w JOIN issues h \
               ON h.id = w.source_issue_id AND h.company_id = w.company_id \
             WHERE w.id = ? AND w.company_id = ? AND {SHARED}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(issue_id.to_string())
            .bind(issue_id.to_string())
            .bind(id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(self.pool())
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let metadata = opt_json(&row, "metadata_json")?.unwrap_or_default();
        if metadata[MAKING] == true {
            return Ok(None);
        }
        let filled = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
        let config = &metadata["config"];
        let commands = [
            "provisionCommand",
            "runtimeProvisionCommand",
            "teardownCommand",
        ];
        let services = config["workspaceRuntime"].as_object();
        let uuid = |name: &'static str| -> StoreResult<Option<Uuid>> {
            let id = opt_text(&row, name)?;
            id.map(|id| super::parse_uuid(name, &id)).transpose()
        };
        let source = super::text(&row, "source_issue_id")?;
        Ok(Some(SharedWorktree {
            project_id: uuid("project_id")?,
            project_workspace_id: uuid("project_workspace_id")?,
            source: super::parse_uuid("source_issue_id", &source)?,
            has_commands: commands.iter().any(|name| filled(&config[*name]))
                || filled(&metadata[OWN]["cleanupCommand"])
                || services.is_some_and(|services| !services.is_empty()),
            hides: row.try_get::<i64, _>("hides")? != 0,
        }))
    }

    /// The run works in this worktree, or in none, whatever was kept for it.
    pub async fn settle_in_worktree(&self, run_id: Uuid, id: Option<Uuid>) -> StoreResult<()> {
        let mut conn = self.pool().acquire().await?;
        let_go_on(&mut conn, run_id, id).await
    }

    /// Have this run be the one that works in a worktree, until it ends.
    pub async fn enter_worktree(
        &self,
        company_id: Uuid,
        id: Uuid,
        run_id: Uuid,
    ) -> StoreResult<Entered> {
        let mut tx = self.begin_write().await?;
        let sql = format!(
            "SELECT w.metadata_json, (SELECT COUNT(*) FROM heartbeat_runs h \
               WHERE h.id = w.working_run_id AND h.id <> ? AND {BUSY}) AS others \
             FROM execution_workspaces w WHERE w.id = ? AND w.company_id = ? \
               AND w.closed_at IS NULL AND w.status <> 'archived'"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(run_id.to_string())
            .bind(id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Ok(Entered::Closed);
        };
        if row.try_get::<i64, _>("others")? > 0 {
            return Ok(Entered::NotYet);
        }
        let metadata = opt_json(&row, "metadata_json")?.unwrap_or_default();
        if let Some(command) = metadata[CORRECTING].as_str()
            && still_runs_on(&mut tx, command).await?
        {
            return Ok(Entered::NotYet);
        }
        sqlx::query(
            "UPDATE execution_workspaces SET working_run_id = ?, last_used_at = ? WHERE id = ?",
        )
        .bind(run_id.to_string())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Entered::Yes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_is_read_as_the_original_sends_it() {
        let id = Uuid::from_u128(7);
        for (sent, expected) in [
            (
                json!({ "kind": "task_directory" }),
                Some(Selection::TaskDirectory {}),
            ),
            (
                json!({ "kind": "existing", "workspaceId": id }),
                Some(Selection::Existing { workspace_id: id }),
            ),
            (
                json!({ "kind": "configured_source", "projectWorkspaceId": id,
                    "mode": "managed_isolated" }),
                Some(Selection::ConfiguredSource {
                    project_workspace_id: id,
                    mode: SourceMode::ManagedIsolated,
                }),
            ),
            (json!({ "kind": "task_directory", "cwd": "/" }), None),
            (
                json!({ "kind": "configured_source", "projectWorkspaceId": id }),
                None,
            ),
            (json!({ "kind": "elsewhere" }), None),
        ] {
            let found = serde_json::from_value::<Selection>(sent.clone()).ok();
            assert_eq!(found, expected, "{sent}");
            if let Some(found) = found {
                assert_eq!(json!(found), sent);
            }
        }
    }

    #[test]
    fn the_same_key_asks_for_the_same() {
        let asked = AskedSelection {
            selection: Selection::TaskDirectory {},
            key: "a".to_owned(),
            revision: 3,
        };
        let intent = json!({ "selection": { "kind": "task_directory" },
            "request": { "key": "a", "expectedBindingRevision": 3 } });
        let waits = TaskWorkspace {
            revision: 4,
            pending: Some(json!({ "intent": intent })),
            ..TaskWorkspace::default()
        };
        let taken = TaskWorkspace {
            revision: 6,
            selection: Some(intent),
            ..TaskWorkspace::default()
        };
        let found = [&waits, &taken].map(|task| task.answered(&asked).unwrap());
        let expected = [
            AnsweredSelection::Scheduled(4),
            AnsweredSelection::Applied(6),
        ];
        assert_eq!(found, expected.map(Some));
        let others = [
            AskedSelection {
                revision: 4,
                ..asked.clone()
            },
            AskedSelection {
                selection: Selection::Existing {
                    workspace_id: Uuid::nil(),
                },
                ..asked.clone()
            },
        ];
        for other in &others {
            assert!(waits.answered(other).is_err());
        }
        let new = AskedSelection {
            key: "b".to_owned(),
            ..asked
        };
        assert!(waits.answered(&new).is_err());
        let new = AskedSelection { revision: 4, ..new };
        assert_eq!(waits.answered(&new).unwrap(), None);
    }
}
