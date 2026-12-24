//! The workspace somebody chose for a task (W2-41 T1; TS
//! `selectTaskWorkspace` and `applyPendingTaskWorkspaceSelection` in
//! `services/execution-workspaces.ts`). A choice waits until the next run of
//! the task begins.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

use super::task_workspace::{TaskWorkspace, changed_meanwhile, read_on};
use super::{Store, StoreError, StoreResult, fmt_time, now, opt_text};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceSource {
    pub project_id: Uuid,
    pub has_folder: bool,
    /// Commands, jobs or services are set up for it.
    pub has_commands: bool,
}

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
            "SELECT project_id, cwd, setup_command, cleanup_command, metadata \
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
        let (source, mode) = match waiting {
            Selection::TaskDirectory {} => (None, SourceMode::Shared),
            Selection::ConfiguredSource {
                project_workspace_id,
                mode,
            } => (Some(project_workspace_id.to_string()), mode),
            Selection::Existing { .. } => {
                return Err(StoreError::Conflict(
                    "Working in the workspace of another task is not supported yet".to_owned(),
                ));
            }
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
        let intent = saved.pending.as_ref().map(|all| all["intent"].to_string());
        // Whether its branch was agreed to stays: work may have begun there.
        sqlx::query(
            "UPDATE issues SET workspace_selection = ?, workspace_pending_selection = NULL, \
             workspace_binding_revision = workspace_binding_revision + 1, \
             execution_workspace_id = NULL, project_workspace_id = ?, \
             execution_workspace_preference = NULL, execution_workspace_settings = ?, \
             updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(intent)
        .bind(source)
        .bind(json!({ "mode": mode.setting() }).to_string())
        .bind(fmt_time(now()))
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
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
