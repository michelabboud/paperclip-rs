//! Running the jobs set up for a workspace of a project (P12 S2; TS
//! `handleProjectWorkspaceRuntimeCommand` in `routes/projects.ts`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use paperclip_db::project_workspaces::WorkspacePlace;
use paperclip_db::workspace_operations::NewWorkspaceJob;
use paperclip_domain::AgentRole;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_privacy::{note_change, readable_project};
use crate::routes_project_workspaces::{check_folders_allowed, missing, shown};
use crate::services::agent_config::masked;
use crate::services::trust_preset::{
    ActorSourceTrustState, IssueTrustContext, SourceTrustActor, agent_has_standard_trust,
    resolve_actor_source_trust_state,
};
use crate::services::workspace_commands::{
    CommandKind, JobActor, WorkspaceCommand, commands, run_filed_job, shell_job,
};

const NOT_ALLOWED: &str = "Missing permission to manage workspace runtime services";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/projects/{id}/workspaces/{workspaceId}/runtime-commands/{action}",
            post(control),
        )
        .route(
            "/api/projects/{id}/workspaces/{workspaceId}/runtime-services/{action}",
            post(control),
        )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ControlBody {
    workspace_command_id: Option<String>,
    runtime_service_id: Option<Uuid>,
    #[serde(rename = "serviceIndex")]
    _service_index: Option<u32>,
}

/// People who may assign work. An agent where it, or one that reports to
/// it, has an open task, or as the CEO. Neither the run nor the task may be
/// one whose work is not trusted.
async fn may_run(
    state: &AppState,
    actor: &Actor,
    place: WorkspacePlace,
    workspace: Uuid,
) -> Result<(), ApiError> {
    let company_id = place.company_id;
    let Actor::Agent {
        agent_id, run_id, ..
    } = *actor
    else {
        return assert_company_permission(state, actor, company_id, "tasks:assign").await;
    };
    let store = &state.store;
    if !agent_has_standard_trust(store, company_id, agent_id, run_id).await? {
        return Err(ApiError::forbidden(
            "Low-trust runs cannot manage workspace runtime services",
        ));
    }
    if store.get_agent(agent_id).await?.role == AgentRole::Ceo {
        return Ok(());
    }
    let tasks = store
        .open_workspace_tasks(company_id, workspace, agent_id)
        .await?;
    for issue_id in tasks {
        let context = IssueTrustContext {
            issue_id,
            company_id,
            project_id: Some(place.project_id),
        };
        let source = SourceTrustActor {
            agent_id: Some(agent_id),
            run_id,
        };
        let trust = resolve_actor_source_trust_state(store, &context, &source).await;
        if matches!(trust, Ok(ActorSourceTrustState::Standard)) {
            return Ok(());
        }
    }
    Err(ApiError::forbidden(NOT_ALLOWED))
}

/// The job that was asked for, with its command.
fn chosen<'a>(
    all: &'a [WorkspaceCommand],
    id: Option<&str>,
    action: &str,
) -> Result<(&'a WorkspaceCommand, &'a str), ApiError> {
    let id = id.map(str::trim).filter(|id| !id.is_empty());
    let found = id.map(|id| {
        let found = all.iter().find(|command| command.id == id);
        found.ok_or_else(|| {
            ApiError::not_found("Workspace command not found for this project workspace")
        })
    });
    let found = found.transpose()?;
    let kind = found.map(|found| (found, found.kind));
    match (action, kind) {
        ("run", Some((job, CommandKind::Job))) => {
            if let Some(why) = &job.disabled_reason {
                return Err(ApiError::validation(why));
            }
            let command = job.command.as_deref().ok_or_else(|| {
                ApiError::validation(format!("Workspace job \"{}\" is missing command", job.name))
            })?;
            Ok((job, command))
        }
        ("run", Some((service, CommandKind::Service))) => Err(ApiError::validation(format!(
            "Workspace service \"{}\" should be started or restarted, not run",
            service.name
        ))),
        ("run", None) => Err(ApiError::validation("Select a workspace job to run")),
        (_, Some((job, CommandKind::Job))) => Err(ApiError::validation(format!(
            "Workspace job \"{}\" can only be run",
            job.name
        ))),
        // TODO(P12 S3): start, stop and restart services.
        _ => Err(ApiError::validation(
            "This server cannot start or stop workspace services yet",
        )),
    }
}

async fn control(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, workspace, action)): Path<(String, String, String)>,
    Json(body): Json<ControlBody>,
) -> Result<Json<Value>, ApiError> {
    let action = action.trim().to_lowercase();
    if !["start", "stop", "restart", "run"].contains(&action.as_str()) {
        return Err(ApiError::not_found("Workspace command action not found"));
    }
    let project = readable_project(&state, &actor, &id).await?;
    let place = WorkspacePlace {
        company_id: project.company_id,
        project_id: project.id,
        may_name_folder: false,
    };
    let workspace_id = Uuid::parse_str(&workspace).map_err(|_| missing())?;
    let saved = async || -> Result<Value, ApiError> {
        let all = state.store.project_workspaces(place).await?;
        let own = json!(workspace_id);
        all.into_iter()
            .find(|row| row["id"] == own)
            .ok_or_else(missing)
    };
    let workspace = saved().await?;
    may_run(&state, &actor, place, workspace_id).await?;
    let Some(folder) = workspace["cwd"].as_str() else {
        return Err(ApiError::validation(
            "Project workspace needs a local path before Paperclip can run workspace commands",
        ));
    };
    if let Some(service) = body.runtime_service_id {
        let mut known = workspace["runtimeServices"]
            .as_array()
            .into_iter()
            .flatten();
        if !known.any(|row| row["id"] == json!(service)) {
            return Err(ApiError::not_found(
                "Runtime service not found for this project workspace",
            ));
        }
    }
    let all = commands(&workspace["runtimeConfig"]["workspaceRuntime"]);
    let (command, text) = chosen(&all, body.workspace_command_id.as_deref(), &action)?;
    check_folders_allowed(&state, Some(folder)).await?;

    let runner = match &actor {
        Actor::Agent { agent_id, .. } => JobActor {
            agent_id: Some(*agent_id),
            name: "Agent",
        },
        _ => JobActor {
            agent_id: None,
            name: "Board",
        },
    };
    let job = shell_job(command, text, &workspace, &runner, state.shutdown.clone());
    if !tokio::fs::metadata(&job.cwd)
        .await
        .is_ok_and(|found| found.is_dir())
    {
        return Err(ApiError::validation(
            "The folder this job runs in is not there",
        ));
    }
    let facts = json!({
        "action": action,
        "projectId": place.project_id,
        "projectWorkspaceId": workspace_id,
        "workspaceCommandId": command.id,
        "workspaceCommandKind": "job",
        "workspaceCommandName": command.name,
    });
    let new = NewWorkspaceJob {
        company_id: place.company_id,
        project_id: place.project_id,
        workspace_id,
        command: text.to_owned(),
        cwd: job.cwd.to_string_lossy().into_owned(),
        metadata: facts.clone(),
    };
    // A task of its own from the start on: it ends properly when the caller
    // goes away, and when the server stops.
    let task = {
        let (state, actor, command) = (state.clone(), actor.clone(), command.clone());
        let jobs = state.workspace_jobs.clone();
        jobs.spawn(async move {
            let Some(claim) = state.store.start_workspace_job(&new).await? else {
                return Ok(None);
            };
            let done = run_filed_job(&state.store, &claim, &command, job).await?;
            let mut details = facts;
            for (key, value) in [
                ("operationId", "id"),
                ("status", "status"),
                ("exitCode", "exitCode"),
            ] {
                details[key] = done[value].clone();
            }
            let action = "project.workspace_runtime_run";
            let on = ("project", place.project_id);
            note_change(&state, &actor, place.company_id, action, on, &details).await;
            Ok::<_, ApiError>(Some(done))
        })
    };
    let done = task
        .await
        .map_err(|err| ApiError::Internal(format!("workspace job: {err}")))??;
    let Some(mut done) = done else {
        return Err(ApiError::detailed(
            StatusCode::CONFLICT,
            "Another job is still running in this workspace.",
            "workspace_runtime_control_in_progress",
            json!({ "projectWorkspaceId": workspace_id }),
        ));
    };
    done["command"] = masked(&done["command"]);
    if done["status"] != "succeeded" {
        let said = ["stderrExcerpt", "stdoutExcerpt"]
            .iter()
            .filter_map(|key| done[*key].as_str().map(str::trim))
            .filter(|said| !said.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let code = done["exitCode"].as_i64().unwrap_or(-1);
        let message = if said.is_empty() {
            format!(
                "Workspace job \"{}\" failed with exit code {code}",
                command.name
            )
        } else {
            format!("Workspace job \"{}\" failed: {said}", command.name)
        };
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            message,
            "workspace_job_failed",
            json!({ "exitCode": done["exitCode"], "operationId": done["id"] }),
        ));
    }
    Ok(Json(
        json!({ "workspace": shown(saved().await?), "operation": done }),
    ))
}
