//! The workspaces of a project (P12 S1): where its files are. As long as
//! there is any, exactly one is the primary one. Mirrors TS
//! `projectService.createWorkspace`, `updateWorkspace`, `removeWorkspace`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::project_repositories::{CHOSEN, plain};
use super::{
    Store, StoreError, StoreResult, fmt_time, new_id, now, opt_json, opt_json_value, opt_text,
    project_skill_repository, text, workspace_runtime_service_value,
};

/// What TS stored as the folder of a workspace that has none.
const NO_FOLDER: &str = "/__paperclip_repo_only__";
const RUN_CONFIG: &str = "runtimeConfig";

/// What a package brings along about a workspace. It can set services up,
/// but which of them run is for the people here to say.
pub(super) fn imported_metadata(sent: Option<&Value>) -> Option<String> {
    let mut metadata = match sent? {
        Value::String(text) => serde_json::from_str(text).unwrap_or_default(),
        other => other.clone(),
    };
    let config = metadata
        .as_object_mut()
        .and_then(|metadata| metadata.get_mut(RUN_CONFIG));
    if let Some(config) = config.and_then(Value::as_object_mut) {
        config.remove("desiredState");
        config.remove("serviceStates");
    }
    if let Some(metadata) = metadata.as_object_mut() {
        metadata.retain(|key, _| !CHOSEN.contains(&key.as_str()));
    }
    metadata.is_object().then(|| metadata.to_string())
}

/// A workspace a task may be worked on in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFolder {
    pub workspace_id: Uuid,
    pub project_id: Uuid,
    pub cwd: Option<String>,
    pub repo_url: Option<String>,
    /// The id GitHub gave the repository, when it was chosen from a list.
    pub repository_id: Option<String>,
    /// What work there starts from.
    pub repo_ref: Option<String>,
    /// Somebody who may name commands said that.
    pub refs_confirmed: bool,
    /// The same of the base and the names of branches in the settings of the
    /// project.
    pub policy_confirmed: bool,
    /// The task asks for this one, or its project for tasks that do not say.
    pub named: bool,
}

/// The refs as somebody said them, also as they are.
#[derive(Debug, Clone, Default)]
pub struct RefsSaid {
    /// They may name commands.
    pub may: bool,
    pub repo_ref: Option<Option<String>>,
    pub default_ref: Option<Option<String>>,
}

/// New values. What is `None` stays; `Some(None)` clears.
#[derive(Debug, Default, Clone)]
pub struct WorkspaceChange {
    pub name: Option<String>,
    pub source_type: Option<String>,
    pub cwd: Option<Option<String>>,
    pub repo_url: Option<Option<String>>,
    pub repo_ref: Option<Option<String>>,
    pub default_ref: Option<Option<String>>,
    pub refs_said: Option<RefsSaid>,
    pub visibility: Option<String>,
    pub setup_command: Option<Option<String>>,
    pub cleanup_command: Option<Option<String>>,
    pub remote_provider: Option<Option<String>>,
    pub remote_workspace_ref: Option<Option<String>>,
    pub shared_workspace_key: Option<Option<String>>,
    /// Settles the run configuration when its services are set up anew: from
    /// the one before and the new one, what it is to be.
    pub settle_services: Option<fn(&Value, Value) -> Value>,
    /// Without the run configuration, which has its own field. What it says of
    /// a chosen repository counts only with `chosen`.
    pub metadata: Option<Option<Map<String, Value>>>,
    /// Its parts that are named replace those saved.
    pub runtime_config: Option<Option<Map<String, Value>>>,
    pub is_primary: Option<bool>,
    /// The repository was chosen from a list of what somebody reaches.
    pub chosen: bool,
}

/// Which project, and what the caller may do with its workspaces.
#[derive(Debug, Clone, Copy)]
pub struct WorkspacePlace {
    pub company_id: Uuid,
    pub project_id: Uuid,
    /// Whether they may name a folder of this machine.
    pub may_name_folder: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("Only an administrator of this installation can choose a folder of it for a workspace")]
    Folder,
    #[error(
        "Only somebody who may set up agents can change what the commands of this project run on"
    )]
    Steers,
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for WorkspaceError {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

/// A workspace as saved.
#[derive(Debug, Default, Clone, PartialEq)]
struct Saved {
    name: String,
    source_type: String,
    cwd: Option<String>,
    repo_url: Option<String>,
    repo_ref: Option<String>,
    default_ref: Option<String>,
    visibility: String,
    setup_command: Option<String>,
    cleanup_command: Option<String>,
    /// Somebody here said it, and it did not come with a package.
    cleanup_confirmed: bool,
    refs_unconfirmed: bool,
    remote_provider: Option<String>,
    remote_workspace_ref: Option<String>,
    shared_workspace_key: Option<String>,
    metadata: Option<Value>,
}

const COLUMNS: &str = "id, company_id, project_id, name, source_type, cwd, repo_url, repo_ref, \
     default_ref, visibility, setup_command, cleanup_command, cleanup_command_confirmed, \
     refs_unconfirmed, remote_provider, remote_workspace_ref, shared_workspace_key, metadata, is_primary, created_at, updated_at";

fn filled(value: Option<String>) -> Option<String> {
    let value = value.map(|value| value.trim().to_owned());
    value.filter(|value| !value.is_empty())
}

pub(super) pub(super) fn folder(value: Option<String>) -> Option<String> {
    filled(value).filter(|cwd| cwd != NO_FOLDER)
}

fn saved_from(row: &sqlx::any::AnyRow) -> StoreResult<Saved> {
    Ok(Saved {
        name: text(row, "name")?,
        source_type: text(row, "source_type")?,
        cwd: folder(opt_text(row, "cwd")?),
        repo_url: opt_text(row, "repo_url")?,
        repo_ref: opt_text(row, "repo_ref")?,
        default_ref: opt_text(row, "default_ref")?,
        visibility: text(row, "visibility")?,
        setup_command: opt_text(row, "setup_command")?,
        cleanup_command: opt_text(row, "cleanup_command")?,
        cleanup_confirmed: row.try_get::<i64, _>("cleanup_command_confirmed")? != 0,
        refs_unconfirmed: row.try_get::<i64, _>("refs_unconfirmed")? != 0,
        remote_provider: opt_text(row, "remote_provider")?,
        remote_workspace_ref: opt_text(row, "remote_workspace_ref")?,
        shared_workspace_key: opt_text(row, "shared_workspace_key")?,
        // An import may have saved a text that is no JSON.
        metadata: opt_json_value(row, "metadata")?,
    })
}

/// The run configuration in its full form, or none (TS
/// `readProjectWorkspaceRuntimeConfig`).
fn run_config(metadata: Option<&Value>) -> Value {
    let raw = metadata.map_or(&Value::Null, |metadata| &metadata[RUN_CONFIG]);
    let state = |value: &Value| {
        let known = matches!(value.as_str(), Some("running" | "stopped" | "manual"));
        if known { value.clone() } else { Value::Null }
    };
    let services = raw["serviceStates"].as_object().into_iter().flatten();
    let services: Map<String, Value> = services
        .map(|(name, value)| (name.clone(), state(value)))
        .filter(|(_, value)| !value.is_null())
        .collect();
    let runtime = Some(&raw["workspaceRuntime"]).filter(|value| value.is_object());
    let config = json!({
        "workspaceRuntime": runtime,
        "desiredState": state(&raw["desiredState"]),
        "serviceStates": (!services.is_empty()).then_some(services),
    });
    let empty = config
        .as_object()
        .into_iter()
        .flatten()
        .all(|(_, value)| value.is_null());
    if empty { Value::Null } else { config }
}

fn shown(row: &sqlx::any::AnyRow, services: Vec<Value>) -> StoreResult<Value> {
    let saved = saved_from(row)?;
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "projectId": text(row, "project_id")?,
        "name": saved.name,
        "sourceType": saved.source_type,
        "cwd": saved.cwd,
        "repoUrl": saved.repo_url,
        "repoRef": saved.repo_ref,
        "defaultRef": saved.default_ref.or(saved.repo_ref),
        "visibility": saved.visibility,
        "setupCommand": saved.setup_command,
        "refsConfirmed": !saved.refs_unconfirmed,
        "cleanupCommandConfirmed": saved.cleanup_command.is_some() && saved.cleanup_confirmed,
        "cleanupCommand": saved.cleanup_command,
        "remoteProvider": saved.remote_provider,
        "remoteWorkspaceRef": saved.remote_workspace_ref,
        "sharedWorkspaceKey": saved.shared_workspace_key,
        "runtimeConfig": run_config(saved.metadata.as_ref()),
        "metadata": saved.metadata,
        "isPrimary": row.try_get::<i64, _>("is_primary")? != 0,
        "runtimeServices": services,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

/// A name from the last part of the folder or address.
fn derived_name(cwd: Option<&str>, repo_url: Option<&str>) -> String {
    let last = |path: &str| {
        let mut parts = path.split(['/', '\\']).filter(|part| !part.is_empty());
        parts.next_back().map(str::to_owned)
    };
    if let Some(cwd) = cwd {
        return last(cwd).unwrap_or_else(|| "Local folder".to_owned());
    }
    let Some(url) = repo_url else {
        return "Workspace".to_owned();
    };
    let path = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let name = path.split_once('/').and_then(|(_, path)| last(path));
    let name = name.map(|name| name.strip_suffix(".git").unwrap_or(&name).to_owned());
    // The host alone, as an old address may hold a login.
    let host = path.split('/').next().unwrap_or(path);
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = if host.is_empty() { "Workspace" } else { host };
    name.filter(|name| !name.is_empty())
        .unwrap_or_else(|| host.to_owned())
}

impl Saved {
    /// What work starts from.
    fn used_ref(&self) -> Option<&String> {
        self.repo_ref.as_ref().or(self.default_ref.as_ref())
    }

    /// Bring a change in. What a workspace is made of has to be there.
    fn apply(
        &mut self,
        change: &WorkspaceChange,
        may_name_folder: bool,
    ) -> Result<(), WorkspaceError> {
        let set = |field: &mut Option<String>, new: &Option<Option<String>>| {
            if let Some(new) = new {
                *field = filled(new.clone());
            }
        };
        if let Some(cwd) = &change.cwd {
            let cwd = folder(cwd.clone());
            if cwd.is_some() && cwd != self.cwd && !may_name_folder {
                return Err(WorkspaceError::Folder);
            }
            self.cwd = cwd;
        }
        let address = self.repo_url.clone().unwrap_or_default();
        set(&mut self.repo_url, &change.repo_url);
        if plain(&address) != plain(self.repo_url.as_deref().unwrap_or_default())
            && let Some(Value::Object(metadata)) = &mut self.metadata
        {
            // It is another one than was chosen.
            metadata.retain(|key, _| !CHOSEN.contains(&key.as_str()));
        }
        let before = self.used_ref().cloned();
        set(&mut self.repo_ref, &change.repo_ref);
        set(&mut self.default_ref, &change.default_ref);
        if self.used_ref() != before.as_ref() {
            self.refs_unconfirmed = true;
        }
        if let Some(said) = change.refs_said.as_ref().filter(|said| said.may) {
            // The one that work starts from, as it is saved now, and not only
            // the other.
            let word = if self.repo_ref.is_some() {
                &said.repo_ref
            } else {
                &said.default_ref
            };
            if let Some(word) = word
                && filled(word.clone()).as_ref() == self.used_ref()
            {
                self.refs_unconfirmed = false;
            }
        }
        set(&mut self.setup_command, &change.setup_command);
        set(&mut self.cleanup_command, &change.cleanup_command);
        self.cleanup_confirmed |= change.cleanup_command.is_some();
        set(&mut self.remote_provider, &change.remote_provider);
        set(&mut self.remote_workspace_ref, &change.remote_workspace_ref);
        set(&mut self.shared_workspace_key, &change.shared_workspace_key);
        if let Some(kind) = &change.source_type {
            self.source_type.clone_from(kind);
        }
        if let Some(visibility) = &change.visibility {
            self.visibility.clone_from(visibility);
        }
        if self.source_type == "remote_managed" {
            if self.remote_workspace_ref.is_none() && self.repo_url.is_none() {
                return Err(WorkspaceError::Invalid(
                    "Remote-managed workspace requires remoteWorkspaceRef or repoUrl.",
                ));
            }
        } else if self.cwd.is_none() && self.repo_url.is_none() {
            return Err(WorkspaceError::Invalid(
                "Workspace requires at least one of cwd or repoUrl.",
            ));
        }
        let named = filled(change.name.clone());
        if change.name.is_some() || change.cwd.is_some() || change.repo_url.is_some() {
            let derived = || derived_name(self.cwd.as_deref(), self.repo_url.as_deref());
            self.name = named.unwrap_or_else(derived);
        }
        self.apply_metadata(change);
        Ok(())
    }

    fn apply_metadata(&mut self, change: &WorkspaceChange) {
        let before = run_config(self.metadata.as_ref());
        let known = self.metadata.as_ref().and_then(Value::as_object);
        let mut metadata = match &change.metadata {
            Some(metadata) => metadata.clone().unwrap_or_default(),
            None => known.cloned().unwrap_or_default(),
        };
        metadata.remove(RUN_CONFIG);
        if !change.chosen {
            for key in CHOSEN {
                metadata.remove(key);
                if let Some(value) = known.and_then(|known| known.get(key)) {
                    metadata.insert(key.to_owned(), value.clone());
                }
            }
        }
        let config = match &change.runtime_config {
            None => before,
            Some(None) => Value::Null,
            Some(Some(parts)) => {
                let mut whole = before.as_object().cloned().unwrap_or_default();
                whole.extend(parts.clone());
                let whole = run_config(Some(&json!({ RUN_CONFIG: whole })));
                match change.settle_services {
                    Some(settle) if parts.contains_key("workspaceRuntime") => {
                        settle(&before, whole)
                    }
                    _ => whole,
                }
            }
        };
        if !config.is_null() {
            metadata.insert(RUN_CONFIG.to_owned(), config);
        }
        self.metadata = (!metadata.is_empty()).then_some(Value::Object(metadata));
    }

    fn repository(&self) -> Option<(String, String)> {
        project_skill_repository(
            self.repo_url.as_deref(),
            self.default_ref.as_deref(),
            self.repo_ref.as_deref(),
        )
    }
}

/// Make this the primary one, and no other.
async fn make_primary_on(
    conn: &mut AnyConnection,
    project_id: Uuid,
    workspace_id: &str,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE project_workspaces SET is_primary = CASE WHEN id = ? THEN 1 ELSE 0 END, \
         updated_at = ? WHERE project_id = ? AND is_primary <> CASE WHEN id = ? THEN 1 ELSE 0 END",
    )
    .bind(workspace_id.to_owned())
    .bind(fmt_time(now()))
    .bind(project_id.to_string())
    .bind(workspace_id.to_owned())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Put a project right that has no primary workspace, or several.
pub(super) async fn settle_primary_on(
    conn: &mut AnyConnection,
    project_id: &str,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE project_workspaces SET is_primary = CASE WHEN id = \
           (SELECT id FROM project_workspaces WHERE project_id = ? \
            ORDER BY is_primary DESC, created_at, id LIMIT 1) THEN 1 ELSE 0 END \
         WHERE project_id = ? AND (SELECT COUNT(*) FROM project_workspaces \
           WHERE project_id = ? AND is_primary <> 0) <> 1",
    )
    .bind(project_id.to_owned())
    .bind(project_id.to_owned())
    .bind(project_id.to_owned())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Skills taken from a repository the workspace no longer has are not
/// brought up to date any more.
async fn drop_skill_sources_on(
    conn: &mut AnyConnection,
    place: WorkspacePlace,
    workspace_id: Uuid,
    keep: Option<(String, String)>,
) -> StoreResult<()> {
    let (url, tracking) = keep.unzip();
    sqlx::query(
        "UPDATE project_skill_sources SET active = 0, last_error = NULL \
         WHERE company_id = ? AND workspace_id = ? \
           AND (repository_url IS NOT ? OR tracking_ref IS NOT ?)",
    )
    .bind(place.company_id.to_string())
    .bind(workspace_id.to_string())
    .bind(url)
    .bind(tracking)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn one_on(
    conn: &mut AnyConnection,
    place: WorkspacePlace,
    id: Uuid,
) -> StoreResult<Option<sqlx::any::AnyRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM project_workspaces \
         WHERE id = ? AND project_id = ? AND company_id = ?"
    );
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id.to_string())
        .bind(place.project_id.to_string())
        .bind(place.company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?)
}

/// Rows of the same kind are the same program, started again.
pub(super) fn kind_of(service: &Value) -> String {
    let kind = match service["reuseKey"].as_str() {
        Some(key) if !key.is_empty() => json!(key),
        _ => json!([
            service["scopeType"],
            service["scopeId"],
            service["executionWorkspaceId"],
            service["serviceName"],
            service["command"],
            service["cwd"],
        ]),
    };
    kind.to_string()
}

/// The programs of each workspace, the newest of each kind.
async fn services_on(
    conn: &mut AnyConnection,
    place: WorkspacePlace,
) -> StoreResult<HashMap<String, Vec<Value>>> {
    let rows = sqlx::query(
        "SELECT s.* FROM workspace_runtime_services s \
         JOIN project_workspaces w ON w.id = s.project_workspace_id \
         WHERE s.company_id = ? AND w.project_id = ? AND s.scope_type = 'project_workspace' \
         ORDER BY s.updated_at DESC, s.created_at DESC, s.id DESC",
    )
    .bind(place.company_id.to_string())
    .bind(place.project_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let mut seen = HashSet::new();
    let mut services: HashMap<String, Vec<Value>> = HashMap::new();
    for row in &rows {
        let mut service = workspace_runtime_service_value(row)?;
        let workspace = text(row, "project_workspace_id")?;
        if !seen.insert((workspace.clone(), kind_of(&service))) {
            continue;
        }
        let policy = opt_json(row, "stop_policy_json")?;
        if let Some(service) = service.as_object_mut() {
            service.remove("exposure");
            service.remove("configIndex");
            service.insert("stopPolicy".to_owned(), json!(policy));
        }
        services.entry(workspace).or_default().push(service);
    }
    Ok(services)
}

async fn shown_on(conn: &mut AnyConnection, place: WorkspacePlace, id: Uuid) -> StoreResult<Value> {
    let row = one_on(conn, place, id).await?;
    let row = row.ok_or_else(|| StoreError::NotFound("Project workspace not found".to_owned()))?;
    let mut services = services_on(conn, place).await?;
    shown(&row, services.remove(&id.to_string()).unwrap_or_default())
}

pub(super) async fn create_on(
    conn: &mut AnyConnection,
    place: WorkspacePlace,
    new: &WorkspaceChange,
) -> Result<Value, WorkspaceError> {
    let mut new = new.clone();
    if new.source_type.is_none() {
        let there = |value: &Option<Option<String>>| filled(value.clone().flatten()).is_some();
        let kind = if there(&new.repo_url) {
            "git_repo"
        } else if there(&new.cwd) {
            "local_path"
        } else {
            "remote_managed"
        };
        new.source_type = Some(kind.to_owned());
    }
    let mut saved = Saved {
        visibility: "default".to_owned(),
        refs_unconfirmed: true,
        ..Saved::default()
    };
    saved.apply(&new, place.may_name_folder)?;
    if saved.name.is_empty() {
        saved.name = derived_name(None, None);
    }
    if saved.default_ref.is_none() {
        saved.default_ref.clone_from(&saved.repo_ref);
    }
    let id = new_id();
    let stamp = fmt_time(now());
    // Of a project that is there, and of this company.
    let made = sqlx::query(
        "INSERT INTO project_workspaces (id, company_id, project_id, name, source_type, cwd, \
         repo_url, repo_ref, default_ref, visibility, setup_command, cleanup_command, \
         cleanup_command_confirmed, refs_unconfirmed, remote_provider, remote_workspace_ref, \
         shared_workspace_key, metadata, is_primary, created_at, updated_at) \
         SELECT ?, company_id, id, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ? \
         FROM projects WHERE id = ? AND company_id = ?",
    )
    .bind(id.to_string())
    .bind(saved.name.clone())
    .bind(saved.source_type.clone())
    .bind(saved.cwd.clone())
    .bind(saved.repo_url.clone())
    .bind(saved.repo_ref.clone())
    .bind(saved.default_ref.clone())
    .bind(saved.visibility.clone())
    .bind(saved.setup_command.clone())
    .bind(saved.cleanup_command.clone())
    .bind(i64::from(saved.cleanup_confirmed))
    .bind(i64::from(saved.refs_unconfirmed))
    .bind(saved.remote_provider.clone())
    .bind(saved.remote_workspace_ref.clone())
    .bind(saved.shared_workspace_key.clone())
    .bind(saved.metadata.as_ref().map(Value::to_string))
    .bind(&stamp)
    .bind(&stamp)
    .bind(place.project_id.to_string())
    .bind(place.company_id.to_string())
    .execute(&mut *conn)
    .await?;
    if made.rows_affected() == 0 {
        return Err(StoreError::NotFound("Project not found".to_owned()).into());
    }
    if new.is_primary == Some(true) {
        make_primary_on(conn, place.project_id, &id.to_string()).await?;
    }
    settle_primary_on(conn, &place.project_id.to_string()).await?;
    let made = shown_on(conn, place, id).await?;
    Ok(made)
}

pub(super) async fn update_on(
    conn: &mut AnyConnection,
    place: WorkspacePlace,
    id: Uuid,
    change: &WorkspaceChange,
) -> Result<Option<Value>, WorkspaceError> {
    let Some(row) = one_on(conn, place, id).await? else {
        return Ok(None);
    };
    let before = saved_from(&row)?;
    let mut saved = before.clone();
    saved.apply(change, place.may_name_folder)?;
    sqlx::query(
        "UPDATE project_workspaces SET name = ?, source_type = ?, cwd = ?, repo_url = ?, \
         repo_ref = ?, default_ref = ?, visibility = ?, setup_command = ?, \
         cleanup_command = ?, cleanup_command_confirmed = ?, refs_unconfirmed = ?, remote_provider = ?, remote_workspace_ref = ?, \
         shared_workspace_key = ?, metadata = ?, updated_at = ? WHERE id = ?",
    )
    .bind(saved.name.clone())
    .bind(saved.source_type.clone())
    .bind(saved.cwd.clone())
    .bind(saved.repo_url.clone())
    .bind(saved.repo_ref.clone())
    .bind(saved.default_ref.clone())
    .bind(saved.visibility.clone())
    .bind(saved.setup_command.clone())
    .bind(saved.cleanup_command.clone())
    .bind(i64::from(saved.cleanup_confirmed))
    .bind(i64::from(saved.refs_unconfirmed))
    .bind(saved.remote_provider.clone())
    .bind(saved.remote_workspace_ref.clone())
    .bind(saved.shared_workspace_key.clone())
    .bind(saved.metadata.as_ref().map(Value::to_string))
    .bind(fmt_time(now()))
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    if saved.repository() != before.repository() {
        drop_skill_sources_on(conn, place, id, saved.repository()).await?;
    }
    let was_primary = row
        .try_get::<i64, _>("is_primary")
        .map_err(StoreError::from)?
        != 0;
    match change.is_primary {
        Some(true) => make_primary_on(conn, place.project_id, &id.to_string()).await?,
        // Another takes over, if there is one.
        Some(false) if was_primary => {
            if let Some(next) = oldest_on(conn, place, id).await? {
                make_primary_on(conn, place.project_id, &next).await?;
            }
        }
        _ => {}
    }
    settle_primary_on(conn, &place.project_id.to_string()).await?;
    let changed = shown_on(conn, place, id).await?;
    Ok(Some(changed))
}

pub(super) async fn delete_on(
    conn: &mut AnyConnection,
    place: WorkspacePlace,
    id: Uuid,
) -> StoreResult<Option<Value>> {
    if one_on(conn, place, id).await?.is_none() {
        return Ok(None);
    }
    let of_project = super::workspace_operations::Of::Project;
    if super::workspace_operations::runs_on(conn, of_project, id).await? {
        return Err(StoreError::Conflict(
            "A job is still running in this workspace.".to_owned(),
        ));
    }
    if super::workspace_services::any_live_on(conn, id).await? {
        return Err(StoreError::Conflict(
            "Stop the services of this workspace first.".to_owned(),
        ));
    }
    let gone = shown_on(conn, place, id).await?;
    drop_skill_sources_on(conn, place, id, None).await?;
    sqlx::query("DELETE FROM project_workspaces WHERE id = ?")
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
    settle_primary_on(conn, &place.project_id.to_string()).await?;
    Ok(Some(gone))
}

/// The primary one first, then the oldest.
pub(super) async fn all_on(
    conn: &mut AnyConnection,
    place: WorkspacePlace,
) -> StoreResult<Vec<Value>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM project_workspaces WHERE project_id = ? AND company_id = ? \
         ORDER BY is_primary DESC, created_at, id"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(place.project_id.to_string())
        .bind(place.company_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
    let mut services = services_on(conn, place).await?;
    rows.iter()
        .map(|row| {
            let id = text(row, "id")?;
            shown(row, services.remove(&id).unwrap_or_default())
        })
        .collect()
}

impl Store {
    /// The primary one first, then the oldest.
    pub async fn project_workspaces(&self, place: WorkspacePlace) -> StoreResult<Vec<Value>> {
        let mut conn = self.pool().acquire().await?;
        all_on(&mut conn, place).await
    }

    pub async fn create_project_workspace(
        &self,
        place: WorkspacePlace,
        new: &WorkspaceChange,
    ) -> Result<Value, WorkspaceError> {
        let mut tx = self.begin_write().await?;
        let made = create_on(&mut tx, place, new).await?;
        tx.commit().await?;
        Ok(made)
    }

    /// `None` when the project has no such workspace.
    pub async fn update_project_workspace(
        &self,
        place: WorkspacePlace,
        id: Uuid,
        change: &WorkspaceChange,
    ) -> Result<Option<Value>, WorkspaceError> {
        let mut tx = self.begin_write().await?;
        let changed = update_on(&mut tx, place, id, change).await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// The workspaces with a folder or repository that the project of a task
    /// has, or the one whose workspace was chosen for it: the one the task
    /// names, also when it has neither, the primary one, then the oldest.
    pub async fn folders_of_task(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<Vec<TaskFolder>> {
        let rows = sqlx::query(
            "SELECT w.id, w.project_id, w.cwd, w.repo_url, w.metadata, COALESCE(w.repo_ref, w.default_ref) AS repo_ref, \
               w.refs_unconfirmed, p.workspace_refs_unconfirmed, \
               CASE WHEN w.id = COALESCE(i.project_workspace_id, \
                 CASE WHEN json_valid(p.execution_workspace_policy) THEN lower(json_extract( \
                   p.execution_workspace_policy, '$.defaultProjectWorkspaceId')) END) \
               THEN 1 ELSE 0 END AS named FROM project_workspaces w \
             JOIN issues i ON i.company_id = w.company_id AND w.project_id = COALESCE(( \
               SELECT s.project_id FROM project_workspaces s \
               WHERE s.id = i.project_workspace_id AND s.company_id = i.company_id \
                 AND s.id = CASE WHEN json_valid(i.workspace_selection) THEN json_extract( \
                   i.workspace_selection, '$.selection.projectWorkspaceId') END), i.project_id) \
             JOIN projects p ON p.id = w.project_id \
             WHERE i.id = ? AND i.company_id = ? \
             ORDER BY named DESC, w.is_primary DESC, w.created_at, w.id",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_all(self.pool())
        .await?;
        let mut folders = Vec::new();
        for row in &rows {
            let metadata = opt_text(row, "metadata")?.unwrap_or_default();
            let metadata: Value = serde_json::from_str(&metadata).unwrap_or_default();
            let found = TaskFolder {
                workspace_id: super::parse_uuid("id", &text(row, "id")?)?,
                project_id: super::parse_uuid("project_id", &text(row, "project_id")?)?,
                cwd: folder(opt_text(row, "cwd")?),
                repo_url: opt_text(row, "repo_url")?,
                repository_id: metadata[super::project_repositories::ID]
                    .as_str()
                    .map(str::to_owned),
                repo_ref: opt_text(row, "repo_ref")?,
                refs_confirmed: row.try_get::<i64, _>("refs_unconfirmed")? == 0,
                policy_confirmed: row.try_get::<i64, _>("workspace_refs_unconfirmed")? == 0,
                named: row.try_get::<i64, _>("named")? != 0,
            };
            if found.named || found.cwd.is_some() || found.repo_url.is_some() {
                folders.push(found);
            }
        }
        Ok(folders)
    }

    /// Take a workspace off the project. Its files stay where they are.
    pub async fn delete_project_workspace(
        &self,
        place: WorkspacePlace,
        id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let mut tx = self.begin_write().await?;
        let gone = delete_on(&mut tx, place, id).await?;
        tx.commit().await?;
        Ok(gone)
    }
}

/// The oldest workspace of the project but this one.
async fn oldest_on(
    conn: &mut AnyConnection,
    place: WorkspacePlace,
    but: Uuid,
) -> StoreResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM project_workspaces WHERE project_id = ? AND id <> ? \
         ORDER BY created_at, id LIMIT 1",
    )
    .bind(place.project_id.to_string())
    .bind(but.to_string())
    .fetch_optional(&mut *conn)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_ref_that_is_used_is_agreed_to() {
        let text = |text: &str| Some(Some(text.to_owned()));
        let say = |saved: &mut Saved, may: bool, repo: Option<&str>, usual: Option<&str>| {
            let (repo_ref, default_ref) = (repo.and_then(text), usual.and_then(text));
            let change = WorkspaceChange {
                repo_url: text("https://host.test/a"),
                repo_ref: repo_ref.clone(),
                default_ref: default_ref.clone(),
                refs_said: Some(RefsSaid {
                    may,
                    repo_ref,
                    default_ref,
                }),
                ..WorkspaceChange::default()
            };
            saved.apply(&change, false).unwrap();
            !saved.refs_unconfirmed
        };
        let mut saved = Saved {
            visibility: "default".to_owned(),
            refs_unconfirmed: true,
            ..Saved::default()
        };
        assert!(!say(&mut saved, false, Some("theirs"), None));
        assert!(!say(&mut saved, true, None, Some("main")));
        assert!(!say(&mut saved, false, Some("theirs"), None));
        assert!(say(&mut saved, true, Some("theirs"), None));
        // The other one is not used, so it changes nothing.
        assert!(say(&mut saved, false, None, Some("other")));
        // It is used once the first is taken back.
        let back = WorkspaceChange {
            repo_ref: Some(None),
            refs_said: Some(RefsSaid {
                may: true,
                repo_ref: Some(None),
                default_ref: None,
            }),
            ..WorkspaceChange::default()
        };
        saved.apply(&back, false).unwrap();
        assert!(saved.refs_unconfirmed);
        assert!(say(&mut saved, true, None, Some("other")));
    }

    #[test]
    fn a_package_does_not_say_what_runs() {
        let sent = json!({ "note": "x", "githubRepositoryId": "1", "runtimeConfig": {
            "workspaceRuntime": { "services": [] },
            "desiredState": "running", "serviceStates": { "0": "running" },
        } });
        let kept =
            json!({ "note": "x", "runtimeConfig": { "workspaceRuntime": { "services": [] } } });
        for sent in [json!(sent.to_string()), sent] {
            let saved = imported_metadata(Some(&sent)).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), kept);
        }
        assert_eq!(imported_metadata(Some(&Value::Null)), None);
        assert_eq!(imported_metadata(Some(&json!("odd"))), None);
        assert_eq!(imported_metadata(None), None);
    }

    #[test]
    fn a_workspace_is_named_after_what_it_holds() {
        for (cwd, url, name) in [
            (Some("/srv/site/"), None, "site"),
            (Some("/"), None, "Local folder"),
            (None, Some("https://host.test/team/app.git"), "app"),
            (None, Some("https://host.test/team/app/?x=1"), "app"),
            (None, Some("https://me:word@host.test"), "host.test"),
            (None, None, "Workspace"),
        ] {
            assert_eq!(derived_name(cwd, url), name);
        }
    }

    #[test]
    fn metadata_and_the_run_configuration_are_kept_apart() {
        let map = |value: Value| value.as_object().cloned();
        let mut saved = Saved::default();
        let config = json!({ "desiredState": "running", "serviceStates": { "web": "odd" } });
        saved.apply_metadata(&WorkspaceChange {
            metadata: Some(map(
                json!({ "a": 1, "runtimeConfig": { "desiredState": "manual" } }),
            )),
            runtime_config: Some(map(config)),
            ..WorkspaceChange::default()
        });
        let config = json!({
            "workspaceRuntime": null, "desiredState": "running", "serviceStates": null,
        });
        assert_eq!(
            saved.metadata,
            Some(json!({ "a": 1, "runtimeConfig": config }))
        );
        // Metadata alone leaves the configuration, and says nothing of it.
        saved.apply_metadata(&WorkspaceChange {
            metadata: Some(None),
            ..WorkspaceChange::default()
        });
        assert_eq!(saved.metadata, Some(json!({ "runtimeConfig": config })));
        saved.apply_metadata(&WorkspaceChange {
            runtime_config: Some(None),
            ..WorkspaceChange::default()
        });
        assert_eq!(saved.metadata, None);
    }
}
