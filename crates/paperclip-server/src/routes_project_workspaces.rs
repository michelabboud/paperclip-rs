//! The workspaces of a project (P12 S1; TS `routes/projects.ts:684-786`
//! and `:1056-1085`): which folder or repository its work happens in.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch};
use paperclip_db::project_workspaces::{RefsSaid, WorkspaceChange, WorkspaceError, WorkspacePlace};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_core::{changed_keys, looks_like_credential_token};
use crate::routes_privacy::{note_change, readable_project};
use crate::routes_routines::{Patched, patched};
use crate::services::agent_config::{masked, unmasked};
use crate::services::trust_preset::agent_has_standard_trust;
use crate::services::workspace_policy::has_commands;
use crate::services::workspace_services::carried;

const MAX_TEXT: usize = 10_000;
const MAX_METADATA: usize = 64 * 1024;
const SOURCES: [&str; 4] = ["local_path", "git_repo", "remote_managed", "non_git_path"];
const STATES: [&str; 3] = ["running", "stopped", "manual"];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/projects/{id}/workspaces",
            get(list_workspaces).post(create_workspace),
        )
        .route(
            "/api/projects/{id}/workspaces/{workspaceId}",
            patch(patch_workspace).delete(delete_workspace),
        )
}

/// What is left out stays, or is not set.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceBody {
    name: Option<String>,
    source_type: Option<String>,
    #[serde(default, deserialize_with = "patched")]
    cwd: Patched<String>,
    #[serde(default, deserialize_with = "patched")]
    repo_url: Patched<String>,
    #[serde(default, deserialize_with = "patched")]
    repo_ref: Patched<String>,
    #[serde(default, deserialize_with = "patched")]
    default_ref: Patched<String>,
    visibility: Option<String>,
    #[serde(default, deserialize_with = "patched")]
    setup_command: Patched<String>,
    #[serde(default, deserialize_with = "patched")]
    cleanup_command: Patched<String>,
    #[serde(default, deserialize_with = "patched")]
    remote_provider: Patched<String>,
    #[serde(default, deserialize_with = "patched")]
    remote_workspace_ref: Patched<String>,
    #[serde(default, deserialize_with = "patched")]
    shared_workspace_key: Patched<String>,
    #[serde(default, deserialize_with = "patched")]
    metadata: Patched<Map<String, Value>>,
    #[serde(default, deserialize_with = "patched")]
    runtime_config: Patched<Map<String, Value>>,
    is_primary: Option<bool>,
}

fn one_of(value: Option<&str>, allowed: &[&str], field: &str) -> Result<(), ApiError> {
    match value {
        Some(value) if !allowed.contains(&value) => Err(ApiError::validation(format!(
            "{field} must be one of: {}",
            allowed.join(", ")
        ))),
        _ => Ok(()),
    }
}

/// A folder of this machine, said in full.
pub(crate) fn check_folder(cwd: &str) -> Result<(), ApiError> {
    let path = std::path::Path::new(cwd.trim());
    let up = |part| matches!(part, std::path::Component::ParentDir);
    if !path.is_absolute() || path.components().any(up) || cwd.contains('\0') {
        return Err(ApiError::validation(
            "cwd must be an absolute path without ..",
        ));
    }
    Ok(())
}

/// A name like `sk-learn-experiments` only looks like a token.
fn is_token(part: &str) -> bool {
    looks_like_credential_token(part) && part.contains(|c: char| c.is_ascii_digit())
}

/// Everyone who opens the project sees the address, so it holds no login.
fn check_address(address: &str) -> Result<(), ApiError> {
    let address = address.trim();
    let url = reqwest::Url::parse(address)
        .map_err(|_| ApiError::validation("repoUrl must be a web address"))?;
    if !matches!(url.scheme(), "https" | "http" | "ssh" | "git") || url.host_str().is_none() {
        return Err(ApiError::validation(
            "repoUrl must start with https, http, ssh or git",
        ));
    }
    let odd = |c: char| c.is_whitespace() || c.is_control() || c == '\\';
    if address.contains(odd) || address.split('/').any(|part| matches!(part, "." | "..")) {
        return Err(ApiError::validation("repoUrl is not a plain web address"));
    }
    let web = matches!(url.scheme(), "https" | "http");
    let telling = url.password().is_some()
        || (web && !url.username().is_empty())
        || is_token(url.username())
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path().split('/').any(is_token);
    if telling {
        return Err(ApiError::validation(
            "repoUrl must not hold a user name, password or token",
        ));
    }
    Ok(())
}

/// An address without what may be a login; older ones can have one.
pub(crate) fn shown_address(address: &str) -> String {
    let (scheme, rest) = address
        .split_once("://")
        .map_or(("", address), |(scheme, rest)| {
            (&address[..scheme.len() + 3], rest)
        });
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let host = rest.find('/').unwrap_or(rest.len());
    let login = rest[..host].rfind('@');
    let user = |at: usize| {
        let name = &rest[..at];
        name == "git" || (scheme == "ssh://" && !name.contains(':') && !is_token(name))
    };
    let from = login.filter(|&at| !user(at)).map_or(0, |at| at + 1);
    let rest = &rest[from..];
    // An odd one, such as `https:/me:word@host`: only what follows it.
    let odd = rest.rfind('@').filter(|&at| {
        let start = rest[..at].rfind('/').map_or(0, |slash| slash + 1);
        rest[start..at].contains(':')
    });
    match odd {
        Some(at) => rest[at + 1..].to_owned(),
        None => format!("{scheme}{rest}"),
    }
}

const MASKED: [&str; 4] = [
    "setupCommand",
    "cleanupCommand",
    "remoteWorkspaceRef",
    "sharedWorkspaceKey",
];

/// A workspace as people and agents see it: what can be a secret is
/// masked, like the settings of an agent.
pub(crate) fn shown(mut workspace: Value) -> Value {
    if let Some(address) = workspace["repoUrl"].as_str() {
        workspace["repoUrl"] = json!(shown_address(address));
    }
    for key in MASKED {
        workspace[key] = masked(&workspace[key]);
    }
    if let Some(metadata) = workspace["metadata"].as_object_mut() {
        metadata.remove("runtimeConfig");
        if metadata.is_empty() {
            workspace["metadata"] = Value::Null;
        } else {
            workspace["metadata"] = masked(&workspace["metadata"]);
        }
    } else {
        workspace["metadata"] = masked(&workspace["metadata"]);
    }
    mask_services(&mut workspace["runtimeServices"]);
    // Not the states: they go by the names of services.
    if !workspace["runtimeConfig"].is_null() {
        let runtime = masked(&workspace["runtimeConfig"]["workspaceRuntime"]);
        workspace["runtimeConfig"]["workspaceRuntime"] = runtime;
    }
    workspace
}

/// A service repeats the command and address it was started with.
pub(crate) fn mask_services(services: &mut Value) {
    for service in services.as_array_mut().into_iter().flatten() {
        for key in ["command", "url", "stopPolicy"] {
            service[key] = masked(&service[key]);
        }
        if let Some(exposure) = service.get_mut("exposure") {
            *exposure = masked(exposure);
        }
    }
}

fn check_run_config(config: &Map<String, Value>) -> Result<(), ApiError> {
    let invalid = |what: &str| ApiError::validation(format!("runtimeConfig.{what} is invalid"));
    let state = |value: &Value| value.as_str().is_some_and(|value| STATES.contains(&value));
    for (key, value) in config {
        let fine = match key.as_str() {
            _ if value.is_null() => true,
            "workspaceRuntime" => value.is_object(),
            "desiredState" => state(value),
            "serviceStates" => value
                .as_object()
                .is_some_and(|states| states.values().all(state)),
            _ => return Err(invalid(key)),
        };
        if !fine {
            return Err(invalid(key));
        }
    }
    Ok(())
}

fn check_size(field: &str, value: Option<&Map<String, Value>>) -> Result<(), ApiError> {
    let size = value.map_or(0, |value| json!(value).to_string().len());
    if size > MAX_METADATA {
        return Err(ApiError::validation(format!("{field} is too long")));
    }
    Ok(())
}

/// Handed to git later, which reads a leading dash as an option.
pub(crate) fn check_ref(name: &str) -> Result<(), ApiError> {
    let odd = |c: char| c.is_whitespace() || c.is_control();
    if name.trim().starts_with('-') || name.trim().contains(odd) {
        return Err(ApiError::validation("a ref is not a valid name"));
    }
    Ok(())
}

impl WorkspaceBody {
    /// What comes back as it was shown stands for what is saved. `saved` is
    /// null for a new workspace.
    fn restored(mut self, saved: &Value) -> Result<Self, ApiError> {
        if let (Some(Some(sent)), Some(known)) = (&self.repo_url, saved["repoUrl"].as_str())
            && (sent.trim() == known || sent.trim() == shown_address(known))
        {
            self.repo_url = None;
        }
        for (key, field) in [
            ("setupCommand", &mut self.setup_command),
            ("cleanupCommand", &mut self.cleanup_command),
            ("remoteWorkspaceRef", &mut self.remote_workspace_ref),
            ("sharedWorkspaceKey", &mut self.shared_workspace_key),
        ] {
            if let Some(Some(text)) = field {
                let whole = unmasked(&json!(text), &saved[key])?;
                *text = whole.as_str().unwrap_or_default().to_owned();
            }
        }
        if let Some(Some(metadata)) = &mut self.metadata {
            metadata.remove("runtimeConfig");
            let mut known = saved["metadata"].clone();
            if let Some(known) = known.as_object_mut() {
                known.remove("runtimeConfig");
            }
            let whole = unmasked(&json!(metadata), &known)?;
            *metadata = whole.as_object().cloned().unwrap_or_default();
        }
        if let Some(Some(config)) = &mut self.runtime_config
            && let Some(runtime) = config.get_mut("workspaceRuntime")
        {
            *runtime = unmasked(runtime, &saved["runtimeConfig"]["workspaceRuntime"])?;
        }
        Ok(self)
    }

    /// The checks that need nothing but the request.
    fn checked(self, actor: &Actor) -> Result<WorkspaceChange, ApiError> {
        let commands = self.setup_command.is_some()
            || self.cleanup_command.is_some()
            || self.runtime_config.is_some();
        // They run on this machine later, outside of the agent's own runs.
        if matches!(actor, Actor::Agent { .. }) && commands {
            return Err(ApiError::forbidden(
                "Agent keys cannot modify host-executed workspace commands",
            ));
        }
        // What is shared is kept from being stopped by an agent.
        if matches!(actor, Actor::Agent { .. }) && self.shared_workspace_key.is_some() {
            return Err(ApiError::forbidden(
                "Agent keys cannot change what a workspace is shared under",
            ));
        }
        one_of(self.source_type.as_deref(), &SOURCES, "sourceType")?;
        one_of(
            self.visibility.as_deref(),
            &["default", "advanced"],
            "visibility",
        )?;
        let texts = [
            &self.cwd,
            &self.repo_url,
            &self.repo_ref,
            &self.default_ref,
            &self.setup_command,
            &self.cleanup_command,
            &self.remote_provider,
            &self.remote_workspace_ref,
            &self.shared_workspace_key,
        ];
        let texts = texts.into_iter().flatten().flatten().chain(&self.name);
        let texts: Vec<&String> = texts.collect();
        if texts.iter().any(|text| text.len() > MAX_TEXT) {
            return Err(ApiError::validation("a text of the workspace is too long"));
        }
        let given = |value: &Patched<String>| {
            let value = value.clone().flatten();
            value.filter(|value| !value.trim().is_empty())
        };
        if let Some(cwd) = given(&self.cwd) {
            check_folder(&cwd)?;
        }
        if let Some(address) = given(&self.repo_url) {
            check_address(&address)?;
        }
        for name in [&self.repo_ref, &self.default_ref] {
            given(name).map_or(Ok(()), |name| check_ref(&name))?;
        }
        check_size("metadata", self.metadata.iter().flatten().next())?;
        let config = self.runtime_config.iter().flatten().next();
        check_size("runtimeConfig", config)?;
        config.map_or(Ok(()), check_run_config)?;
        Ok(WorkspaceChange {
            name: self.name,
            source_type: self.source_type,
            cwd: self.cwd,
            repo_url: self.repo_url,
            repo_ref: self.repo_ref,
            default_ref: self.default_ref,
            visibility: self.visibility,
            setup_command: self.setup_command,
            cleanup_command: self.cleanup_command,
            remote_provider: self.remote_provider,
            remote_workspace_ref: self.remote_workspace_ref,
            shared_workspace_key: self.shared_workspace_key,
            settle_services: None,
            refs_said: None,
            metadata: self.metadata,
            runtime_config: self.runtime_config,
            is_primary: self.is_primary,
            chosen: false,
        })
    }
}

/// Whether they may change where the work of projects happens.
pub(crate) async fn may_change_workspaces(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<(), ApiError> {
    assert_company_permission(state, actor, company_id, "tasks:assign").await?;
    if let Actor::Agent {
        agent_id, run_id, ..
    } = *actor
        && !agent_has_standard_trust(&state.store, company_id, agent_id, run_id).await?
    {
        return Err(ApiError::forbidden(
            "Low-trust agents cannot modify project workspaces",
        ));
    }
    Ok(())
}

/// The project, for someone who may change where its work happens.
pub(crate) async fn writable(
    state: &AppState,
    actor: &Actor,
    project: &str,
) -> Result<WorkspacePlace, ApiError> {
    let project = readable_project(state, actor, project).await?;
    let company_id = project.company_id;
    may_change_workspaces(state, actor, company_id).await?;
    Ok(WorkspacePlace {
        company_id,
        project_id: project.id,
        // Skills may be imported from there, so its files can be read. A
        // company's own administrators may not read every project, nor
        // other companies.
        may_name_folder: actor.require_instance_admin().is_ok(),
    })
}

/// The refs as they are said, also as they are saved, and whether whoever
/// says them may name commands: then they are agreed to.
async fn note_refs(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    change: &mut WorkspaceChange,
) {
    let may = assert_company_permission(state, actor, company_id, "agents:configure");
    change.refs_said = Some(RefsSaid {
        may: !matches!(actor, Actor::Agent { .. }) && may.await.is_ok(),
        repo_ref: change.repo_ref.clone(),
        default_ref: change.default_ref.clone(),
    });
}

/// The commands of a project run in what its workspaces hold. Who says which
/// that is steers them, and needs the right to name one.
async fn check_steering(
    state: &AppState,
    actor: &Actor,
    place: WorkspacePlace,
    saved: &Value,
) -> Result<(), ApiError> {
    let store = &state.store;
    let policy = store
        .get_project_execution_policy(place.project_id)
        .await?
        .unwrap_or_default();
    if !has_commands(&policy) && saved["cleanupCommand"].is_null() {
        return Ok(());
    }
    if matches!(actor, Actor::Agent { .. }) {
        return Err(ApiError::forbidden(
            "Agent keys cannot choose what host-executed workspace commands run on",
        ));
    }
    assert_company_permission(state, actor, place.company_id, "agents:configure").await?;
    Ok(())
}

/// Whether work would start from something else.
fn moves(change: &WorkspaceChange, saved: &Value) -> bool {
    let cwd = change.cwd.as_ref();
    change.repo_url.is_some()
        || change.repo_ref.is_some()
        || change.default_ref.is_some()
        || cwd.is_some_and(|cwd| cwd.as_deref() != saved["cwd"].as_str())
        || change
            .is_primary
            .is_some_and(|primary| saved["isPrimary"] != primary)
}

/// A cleanup command that came with a package runs once somebody who may name
/// commands has said it as well. Said by others, it stays as it is.
async fn drop_known_cleanup(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    change: &mut WorkspaceChange,
    saved: &Value,
) {
    let same = change.cleanup_command.as_ref().is_some_and(|new| {
        let new = new.as_deref().map(str::trim);
        new.filter(|new| !new.is_empty()) == saved["cleanupCommand"].as_str()
    });
    if !same {
        return;
    }
    let known = saved["cleanupCommand"].is_null() || saved["cleanupCommandConfirmed"] == true;
    let may = assert_company_permission(state, actor, company_id, "agents:configure");
    if known || may.await.is_err() {
        change.cleanup_command = None;
    }
}

/// Leave out what is said again as it is saved, so that it does not undo
/// what somebody else changes at the same time.
fn drop_unchanged(change: &mut WorkspaceChange, saved: &Value) {
    for (key, field) in [
        ("setupCommand", &mut change.setup_command),
        ("repoUrl", &mut change.repo_url),
        ("repoRef", &mut change.repo_ref),
        ("defaultRef", &mut change.default_ref),
    ] {
        let same = field.as_ref().is_some_and(|new| {
            let new = new.as_deref().map(str::trim);
            new.filter(|new| !new.is_empty()) == saved[key].as_str()
        });
        if same {
            *field = None;
        }
    }
    let known = &saved["runtimeConfig"]["workspaceRuntime"];
    let states = || {
        let none = ["desiredState", "serviceStates"].map(|key| (key.to_owned(), Value::Null));
        none.into_iter().collect()
    };
    // One word sums up the states, so said again as it is it changes none.
    if let Some(Some(config)) = &mut change.runtime_config
        && !config.contains_key("serviceStates")
        && config.get("desiredState") == Some(&saved["runtimeConfig"]["desiredState"])
    {
        config.remove("desiredState");
    }
    match &mut change.runtime_config {
        Some(None) if known.is_null() => change.runtime_config = Some(Some(states())),
        Some(Some(config)) if config.get("workspaceRuntime") == Some(known) => {
            config.remove("workspaceRuntime");
        }
        _ => {}
    }
}

/// Commands run as the server's own user, so whoever names one needs the
/// right that it takes to name the command of an agent. The same goes for
/// the repository when a command that is there works with it by name.
async fn check_commands(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    change: &WorkspaceChange,
    saved: &Value,
) -> Result<(), ApiError> {
    let runtime = match &change.runtime_config {
        None => false,
        Some(None) => true,
        Some(Some(config)) => config.contains_key("workspaceRuntime"),
    };
    let known = saved["runtimeConfig"]["workspaceRuntime"].to_string();
    let steers = |field: &Patched<String>, name: &str| field.is_some() && known.contains(name);
    if runtime
        || change.setup_command.is_some()
        || change.cleanup_command.is_some()
        || steers(&change.repo_url, "workspace.repoUrl")
        || steers(&change.repo_ref, "workspace.repoRef")
        || steers(&change.repo_ref, "workspace.branchName")
        || steers(&change.default_ref, "workspace.branchName")
    {
        assert_company_permission(state, actor, company_id, "agents:configure").await?;
    }
    Ok(())
}

/// An installation that only runs agents elsewhere has no folders.
pub(crate) async fn check_folders_allowed(
    state: &AppState,
    folder: Option<&str>,
) -> Result<(), ApiError> {
    if folder.is_none() {
        return Ok(());
    }
    let settings = state.store.get_instance_settings().await?;
    if settings["experimental"]["enableManagedSandboxOnly"] == true {
        return Err(ApiError::validation(
            "This instance runs agents only in the platform-managed environment; local folders \
             are not configurable.",
        ));
    }
    Ok(())
}

pub(crate) fn told(err: WorkspaceError) -> ApiError {
    match err {
        WorkspaceError::Folder | WorkspaceError::Steers => ApiError::forbidden(err.to_string()),
        WorkspaceError::Invalid(why) => ApiError::validation(why),
        WorkspaceError::Store(err) => err.into(),
    }
}

pub(crate) fn missing() -> ApiError {
    ApiError::not_found("Project workspace not found")
}

pub(crate) async fn note(
    state: &AppState,
    actor: &Actor,
    place: WorkspacePlace,
    action: &str,
    details: Value,
) {
    let on = ("project", place.project_id);
    note_change(state, actor, place.company_id, action, on, &details).await;
}

async fn list_workspaces(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Vec<Value>>, ApiError> {
    let project = readable_project(&state, &actor, &id).await?;
    let place = WorkspacePlace {
        company_id: project.company_id,
        project_id: project.id,
        may_name_folder: false,
    };
    let rows = state.store.project_workspaces(place).await?;
    Ok(Json(rows.into_iter().map(shown).collect()))
}

async fn create_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<WorkspaceBody>,
) -> Result<Response, ApiError> {
    let place = writable(&state, &actor, &id).await?;
    let mut new = body.restored(&Value::Null)?.checked(&actor)?;
    note_refs(&state, &actor, place.company_id, &mut new).await;
    drop_unchanged(&mut new, &Value::Null);
    // One more is there to be chosen.
    check_steering(&state, &actor, place, &Value::Null).await?;
    drop_known_cleanup(&state, &actor, place.company_id, &mut new, &Value::Null).await;
    check_commands(&state, &actor, place.company_id, &new, &Value::Null).await?;
    let folder = new.cwd.iter().flatten().next();
    check_folders_allowed(&state, folder.map(String::as_str)).await?;
    let made = state.store.create_project_workspace(place, &new).await;
    let made = made.map_err(told)?;
    let details = json!({
        "workspaceId": made["id"], "name": made["name"], "isPrimary": made["isPrimary"],
    });
    note(&state, &actor, place, "project.workspace_created", details).await;
    Ok((StatusCode::CREATED, Json(shown(made))).into_response())
}

async fn patch_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, workspace)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let place = writable(&state, &actor, &id).await?;
    let workspace = Uuid::parse_str(&workspace).map_err(|_| missing())?;
    let rows = state.store.project_workspaces(place).await?;
    let saved = rows.iter().find(|row| row["id"] == json!(workspace));
    let saved = saved.ok_or_else(missing)?;
    let mut details = changed_keys(&body);
    details["workspaceId"] = json!(workspace);
    let body: WorkspaceBody =
        serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))?;
    let mut change = body.restored(saved)?.checked(&actor)?;
    note_refs(&state, &actor, place.company_id, &mut change).await;
    drop_unchanged(&mut change, saved);
    if moves(&change, saved) {
        check_steering(&state, &actor, place, saved).await?;
    }
    drop_known_cleanup(&state, &actor, place.company_id, &mut change, saved).await;
    let config = change.runtime_config.iter_mut().flatten().next();
    let mut said = false;
    if let Some(config) = config {
        said = config.contains_key("serviceStates") || config.contains_key("desiredState");
        // One word for all of them counts for each.
        if said {
            let states = config.entry("serviceStates");
            states.or_insert(Value::Null);
        }
    }
    change.settle_services = (!said).then_some(carried);
    let moved = change.cwd.as_ref();
    let moved = moved.is_some_and(|cwd| cwd.as_deref() != saved["cwd"].as_str());
    if moved && matches!(actor, Actor::Agent { .. }) && !saved["sharedWorkspaceKey"].is_null() {
        return Err(ApiError::forbidden(
            "Agent keys cannot change the folder of a workspace that is shared",
        ));
    }
    check_commands(&state, &actor, place.company_id, &change, saved).await?;
    let folder = change.cwd.iter().flatten().next();
    check_folders_allowed(&state, folder.map(String::as_str)).await?;
    let changed = state
        .store
        .update_project_workspace(place, workspace, &change)
        .await
        .map_err(told)?
        .ok_or_else(missing)?;
    note(&state, &actor, place, "project.workspace_updated", details).await;
    Ok(Json(shown(changed)))
}

async fn delete_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, workspace)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let place = writable(&state, &actor, &id).await?;
    let workspace = Uuid::parse_str(&workspace).map_err(|_| missing())?;
    // Another one takes its place.
    check_steering(&state, &actor, place, &Value::Null).await?;
    let gone = state
        .store
        .delete_project_workspace(place, workspace)
        .await?
        .ok_or_else(missing)?;
    let details = json!({ "workspaceId": workspace, "name": gone["name"] });
    note(&state, &actor, place, "project.workspace_deleted", details).await;
    Ok(Json(shown(gone)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_said_again_leaves_the_states() {
        let saved = json!({ "runtimeConfig": {
            "desiredState": "running", "serviceStates": { "0": "running", "1": "stopped" },
        } });
        for (word, stays) in [("running", false), ("stopped", true)] {
            let config = json!({ "desiredState": word });
            let mut change = WorkspaceChange {
                runtime_config: Some(config.as_object().cloned()),
                ..WorkspaceChange::default()
            };
            drop_unchanged(&mut change, &saved);
            let config = change.runtime_config.flatten().unwrap();
            assert_eq!(config.contains_key("desiredState"), stays, "{word}");
        }
    }

    #[test]
    fn an_address_is_shown_without_its_login() {
        for (saved, told) in [
            (
                "https://me:word@host.test/a/b.git",
                "https://host.test/a/b.git",
            ),
            ("https://word@host.test/a?key=x#y", "https://host.test/a"),
            ("https://host.test/a@b", "https://host.test/a@b"),
            ("ssh://git@host.test/a", "ssh://git@host.test/a"),
            ("git@host.test:a/b", "git@host.test:a/b"),
            ("me:word@host.test/a", "host.test/a"),
            ("https://me:wo@rd@host.test", "https://host.test"),
            ("ssh://deploy@host.test/a", "ssh://deploy@host.test/a"),
            ("ssh://me:word@host.test/a", "ssh://host.test/a"),
            ("https:/me:word@host.test/a", "host.test/a"),
            ("https:///me:word@host.test/a", "host.test/a"),
        ] {
            assert_eq!(shown_address(saved), told);
        }
    }

    #[test]
    fn a_repository_name_does_not_lead_out_of_the_projects_folder() {
        use crate::routes_skills::{derive_repo_name_from_repo_url, managed_project_folder};
        let config = crate::config::Config::from_getter(|_| None).unwrap();
        let project = Uuid::now_v7();
        for address in ["https://host.test/a/...git", "https://host.test/.."] {
            let name = derive_repo_name_from_repo_url(Some(address));
            let folder = managed_project_folder(&config, Uuid::now_v7(), project, name.as_deref());
            assert!(
                folder.ends_with(format!("{project}/_default")),
                "{folder:?}"
            );
        }
    }

    #[test]
    fn plain_addresses_pass_and_telling_ones_do_not() {
        for fine in [
            "https://host.test/team/sk-learn-experiments",
            "https://host.test/ééa",
            "ssh://git@host.test:22/a.git",
        ] {
            check_address(fine).unwrap();
        }
        for telling in [
            "https://host.test/a#access_token=x",
            "https://host.test/a?x=1",
            "ssh://ghp_abcdefghijklmnop1234@host.test/a",
            "https://host.test/..",
            "https://host.test/a b",
            "https:\\\\host.test\\a",
        ] {
            assert!(check_address(telling).is_err(), "{telling}");
        }
    }
}
