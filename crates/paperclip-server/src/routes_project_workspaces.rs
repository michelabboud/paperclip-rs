//! The workspaces of a project (P12 S1; TS `routes/projects.ts:684-786`
//! and `:1056-1085`): which folder or repository its work happens in.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch};
use paperclip_db::project_workspaces::{WorkspaceChange, WorkspaceError, WorkspacePlace};
use paperclip_domain::redaction::redact_value;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_core::looks_like_credential_token;
use crate::routes_privacy::{administers, note_change, readable_project};
use crate::routes_routines::{Patched, patched};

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
fn check_folder(cwd: &str) -> Result<(), ApiError> {
    let path = std::path::Path::new(cwd.trim());
    let up = |part| matches!(part, std::path::Component::ParentDir);
    if !path.is_absolute() || path.components().any(up) || cwd.contains('\0') {
        return Err(ApiError::validation(
            "cwd must be an absolute path without ..",
        ));
    }
    Ok(())
}

/// Everyone who opens the project sees the address, so it holds no login.
fn check_address(address: &str) -> Result<(), ApiError> {
    let url = reqwest::Url::parse(address.trim())
        .map_err(|_| ApiError::validation("repoUrl must be a web address"))?;
    if !matches!(url.scheme(), "https" | "http" | "ssh" | "git") || url.host_str().is_none() {
        return Err(ApiError::validation(
            "repoUrl must start with https, http, ssh or git",
        ));
    }
    let web = matches!(url.scheme(), "https" | "http");
    let telling = url.password().is_some()
        || (web && !url.username().is_empty())
        || url.query().is_some()
        || url.path().split('/').any(looks_like_credential_token);
    if telling {
        return Err(ApiError::validation(
            "repoUrl must not hold a user name, password or token",
        ));
    }
    Ok(())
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

/// Shown to everyone who opens the project.
fn check_open(field: &str, value: Option<&Map<String, Value>>) -> Result<(), ApiError> {
    let value = value.map_or(Value::Null, |value| Value::Object(value.clone()));
    if value.to_string().len() > MAX_METADATA {
        return Err(ApiError::validation(format!("{field} is too long")));
    }
    if redact_value(&value) != value {
        return Err(ApiError::validation(format!(
            "{field} holds what looks like a secret. Save it as a company secret instead."
        )));
    }
    Ok(())
}

impl WorkspaceBody {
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
        if texts.iter().any(|text| looks_like_credential_token(text)) {
            return Err(ApiError::validation(
                "a text of the workspace looks like a token",
            ));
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
        check_open("metadata", self.metadata.iter().flatten().next())?;
        let config = self.runtime_config.iter().flatten().next();
        check_open("runtimeConfig", config)?;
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
            metadata: self.metadata,
            runtime_config: self.runtime_config,
            is_primary: self.is_primary,
        })
    }
}

/// The project, for someone who may change where its work happens.
async fn writable(
    state: &AppState,
    actor: &Actor,
    project: &str,
) -> Result<WorkspacePlace, ApiError> {
    let project = readable_project(state, actor, project).await?;
    let company_id = project.company_id;
    assert_company_permission(state, actor, company_id, "tasks:assign").await?;
    let person = matches!(actor, Actor::Board { .. });
    Ok(WorkspacePlace {
        company_id,
        project_id: project.id,
        // Skills may be imported from there, so its files can be read.
        may_name_folder: person && administers(state, actor, company_id).await?,
    })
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

fn told(err: WorkspaceError) -> ApiError {
    match err {
        WorkspaceError::Folder => ApiError::forbidden(err.to_string()),
        WorkspaceError::Invalid(why) => ApiError::validation(why),
        WorkspaceError::Store(err) => err.into(),
    }
}

pub(crate) fn missing() -> ApiError {
    ApiError::not_found("Project workspace not found")
}

async fn note(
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
    Ok(Json(state.store.project_workspaces(place).await?))
}

async fn create_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<WorkspaceBody>,
) -> Result<Response, ApiError> {
    let place = writable(&state, &actor, &id).await?;
    let new = body.checked(&actor)?;
    check_folders_allowed(&state, new.cwd.iter().flatten().next().map(String::as_str)).await?;
    let made = state.store.create_project_workspace(place, &new).await;
    let made = made.map_err(told)?;
    let details = json!({
        "workspaceId": made["id"], "name": made["name"], "isPrimary": made["isPrimary"],
    });
    note(&state, &actor, place, "project.workspace_created", details).await;
    Ok((StatusCode::CREATED, Json(made)).into_response())
}

async fn patch_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, workspace)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let place = writable(&state, &actor, &id).await?;
    let workspace = Uuid::parse_str(&workspace).map_err(|_| missing())?;
    let keys: Vec<String> = body
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, _)| key.clone())
        .collect();
    let body: WorkspaceBody =
        serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))?;
    let change = body.checked(&actor)?;
    check_folders_allowed(
        &state,
        change.cwd.iter().flatten().next().map(String::as_str),
    )
    .await?;
    let changed = state
        .store
        .update_project_workspace(place, workspace, &change)
        .await
        .map_err(told)?
        .ok_or_else(missing)?;
    let details = json!({ "workspaceId": workspace, "changedKeys": keys });
    note(&state, &actor, place, "project.workspace_updated", details).await;
    Ok(Json(changed))
}

async fn delete_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, workspace)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let place = writable(&state, &actor, &id).await?;
    let workspace = Uuid::parse_str(&workspace).map_err(|_| missing())?;
    let gone = state
        .store
        .delete_project_workspace(place, workspace)
        .await?
        .ok_or_else(missing)?;
    let details = json!({ "workspaceId": workspace, "name": gone["name"] });
    note(&state, &actor, place, "project.workspace_deleted", details).await;
    Ok(Json(gone))
}
