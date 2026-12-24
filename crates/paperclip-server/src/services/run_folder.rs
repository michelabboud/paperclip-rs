//! Which folder a run works in (W2-40 E2a; TS
//! `resolveAnchorWorkspaceForRun` in `services/heartbeat/workspaces.ts`).

use std::path::{Path, PathBuf};

use paperclip_db::project_workspaces::TaskFolder;
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFolder {
    pub cwd: PathBuf,
    /// The workspace of a project it belongs to.
    pub workspace_id: Option<Uuid>,
    /// `project_primary`, `task_session` or `agent_home`.
    pub source: &'static str,
    /// Another one than is set for the agent, or than it had before there
    /// were others. A session of its settings did not begin there.
    pub moved: bool,
}

/// Which session of its program an agent goes on with. It belongs to the
/// folder it began in.
const SESSION_SETTINGS: [&str; 4] = [
    "sessionId",
    "newSessionId",
    "continueSession",
    "forkSession",
];

impl RunFolder {
    /// Fit the settings of the agent to this folder. Whether a session was
    /// left out of them.
    pub fn settle_in(&self, config: &mut Value) -> bool {
        let Some(config) = config.as_object_mut() else {
            return false;
        };
        // Adapters go by the folder set for the agent before any other.
        if let Some(cwd) = config.get_mut("cwd") {
            *cwd = json!(self.cwd.to_string_lossy());
        }
        let before = config.len();
        if self.moved {
            config.retain(|key, _| !SESSION_SETTINGS.contains(&key.as_str()));
        }
        config.len() < before
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunFolderError {
    /// Told without its path, as whoever reads of the run may not know it.
    #[error(
        "The folder of this task's project is not there. Put right the workspaces of the project, \
         then try again."
    )]
    Missing,
    #[error(
        "The workspace this task names has no folder on this host. Set one, or choose another \
         workspace for the task."
    )]
    NoFolder,
    #[error("The folder for this run could not be made: {0}")]
    Own(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The folder set for an agent, if there is one.
fn configured(config: &Value) -> Option<PathBuf> {
    let cwd = config["cwd"].as_str().map(str::trim);
    cwd.filter(|cwd| !cwd.is_empty()).map(PathBuf::from)
}

/// For the server's user alone.
async fn make_private(all: &Path, folder: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(folder).await?;
    // One that was there before may be open to others.
    #[cfg(unix)]
    {
        let private: std::fs::Permissions = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        tokio::fs::set_permissions(all, private).await?;
    }
    Ok(())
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
    let set = configured(&agent.adapter_config).map(std::path::absolute);
    let set = set.transpose()?;
    if let Some(issue) = issue {
        let folders = store.folders_of_task(run.company_id, issue.id).await?;
        for TaskFolder {
            workspace_id, cwd, ..
        } in &folders
        {
            // The others are left out by the store.
            let Some(cwd) = cwd else {
                return Err(RunFolderError::NoFolder);
            };
            let found = tokio::fs::metadata(cwd).await;
            if found.is_ok_and(|found| found.is_dir()) {
                let cwd = std::path::absolute(cwd)?;
                return Ok(RunFolder {
                    moved: set.as_ref() != Some(&cwd),
                    cwd,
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
    let (cwd, moved) = match (set, home) {
        (Some(cwd), _) => (cwd, false),
        (None, Some(home)) => {
            let all = std::path::absolute(home.join("run-folders"))?;
            let own = match issue {
                Some(issue) => all.join("tasks").join(issue.id.to_string()),
                None => all.join("agents").join(agent.id.to_string()),
            };
            make_private(&all, &own).await?;
            (own, true)
        }
        (None, None) => (std::path::absolute(".")?, false),
    };
    Ok(RunFolder {
        cwd,
        workspace_id: None,
        source,
        moved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_read_without_the_spaces_around_it() {
        for (cwd, found) in [
            (json!(" /srv/x "), Some("/srv/x")),
            (json!("  "), None),
            (Value::Null, None),
        ] {
            let found = found.map(PathBuf::from);
            assert_eq!(configured(&json!({ "cwd": cwd })), found);
        }
    }

    #[test]
    fn a_session_stays_in_its_folder() {
        let set = json!({ "cwd": "x", "sessionId": "s", "forkSession": true, "model": "m" });
        for (moved, left) in [
            (
                false,
                json!({ "cwd": "/srv/x", "sessionId": "s", "forkSession": true, "model": "m" }),
            ),
            (true, json!({ "cwd": "/srv/x", "model": "m" })),
        ] {
            let folder = RunFolder {
                cwd: PathBuf::from("/srv/x"),
                workspace_id: None,
                source: "task_session",
                moved,
            };
            let mut config = set.clone();
            assert_eq!(folder.settle_in(&mut config), moved);
            assert_eq!(config, left);
        }
        // One without a folder of its own does not get one.
        let folder = RunFolder {
            cwd: PathBuf::from("/srv/x"),
            workspace_id: None,
            source: "agent_home",
            moved: true,
        };
        let mut config = json!({ "model": "m" });
        assert!(!folder.settle_in(&mut config));
        assert_eq!(config, json!({ "model": "m" }));
    }
}
