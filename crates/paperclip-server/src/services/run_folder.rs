//! Which folder a run works in (W2-40 E2a; TS
//! `resolveAnchorWorkspaceForRun` in `services/heartbeat/workspaces.ts`).

use std::path::{Path, PathBuf};

use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFolder {
    pub cwd: PathBuf,
    /// The workspace of a project it belongs to.
    pub workspace_id: Option<Uuid>,
    /// `project_primary`, `task_session` or `agent_home`.
    pub source: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub enum RunFolderError {
    /// Told without its path, as whoever reads of the run may not know it.
    #[error(
        "The folder of this task's project is not there. Put right the workspaces of the project, \
         then try again."
    )]
    Missing,
    #[error("The folder for this run could not be made: {0}")]
    Own(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The folder set for an agent, if there is one.
fn configured(config: &Value) -> Option<PathBuf> {
    let cwd = config["cwd"].as_str().filter(|cwd| !cwd.is_empty());
    cwd.map(PathBuf::from)
}

/// For the server's user alone.
async fn make_private(folder: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(folder).await
}

/// The folder of the task's project first, then the one of the agent, then
/// one of its own below `home`.
pub async fn folder_of_run(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    issue: Option<&Issue>,
    home: Option<&Path>,
) -> Result<RunFolder, RunFolderError> {
    if let Some(issue) = issue {
        let folders = store.folders_of_task(run.company_id, issue.id).await?;
        for (workspace_id, cwd) in &folders {
            let found = tokio::fs::metadata(cwd).await;
            if found.is_ok_and(|found| found.is_dir()) {
                return Ok(RunFolder {
                    cwd: PathBuf::from(cwd),
                    workspace_id: Some(*workspace_id),
                    source: "project_primary",
                });
            }
            tracing::warn!(run_id = %run.id, %workspace_id, "the folder of a workspace is not there");
        }
        if !folders.is_empty() {
            return Err(RunFolderError::Missing);
        }
    }
    let source = if issue.is_some() {
        "task_session"
    } else {
        "agent_home"
    };
    let cwd = match (configured(&agent.adapter_config), home) {
        (Some(cwd), _) => cwd,
        (None, Some(home)) => {
            let own = home.join("run-folders");
            let own = match issue {
                Some(issue) => own.join("tasks").join(issue.id.to_string()),
                None => own.join("agents").join(agent.id.to_string()),
            };
            make_private(&own).await?;
            own
        }
        (None, None) => PathBuf::from("."),
    };
    Ok(RunFolder {
        cwd,
        workspace_id: None,
        source,
    })
}
