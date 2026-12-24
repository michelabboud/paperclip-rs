//! Running the jobs set up for a workspace of a project or the working copy
//! of a task, and starting and stopping its services (P12 S2, W2-40 S3a and
//! E4b; TS `handleProjectWorkspaceRuntimeCommand` in `routes/projects.ts` and
//! `handleExecutionWorkspaceRuntimeCommand` in
//! `routes/execution-workspaces.ts`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use paperclip_db::Store;
use paperclip_db::project_workspaces::WorkspacePlace;
use paperclip_db::workspace_operations::{SiteJob, WorkspaceControl, WorkspaceJobEnd};
use paperclip_db::workspace_services::{ServiceSite, WorkspaceService};
use paperclip_domain::AgentRole;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_execution_workspaces::shown as shown_task_workspace;
use crate::routes_mcp5::readable_workspace;
use crate::routes_privacy::{note_change, readable_project};
use crate::routes_project_workspaces::{check_folders_allowed, missing, shown};
use crate::services::agent_config::masked;
use crate::services::trust_preset::{
    ActorSourceTrustState, IssueTrustContext, SourceTrustActor, agent_has_standard_trust,
    resolve_actor_source_trust_state,
};
use crate::services::workspace_commands::{
    CommandKind, JobActor, WorkspaceCommand, beating, commands, file_end, run_filed_job, shell_job,
};
use crate::services::workspace_services::{
    self, ServiceHost, ServiceToStart, Starter, check_usable,
};
use crate::services::worktree_commands::before_services;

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
        .route(
            "/api/execution-workspaces/{id}/runtime-commands/{action}",
            post(control_task_workspace),
        )
        .route(
            "/api/execution-workspaces/{id}/runtime-services/{action}",
            post(control_task_workspace),
        )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ControlBody {
    workspace_command_id: Option<String>,
    runtime_service_id: Option<Uuid>,
    service_index: Option<u32>,
}

/// People who may assign work. An agent where it, or one that reports to
/// it, has an open task whose work is trusted, or as the CEO. The run may not
/// be one whose work is not trusted. What is returned is for what work an agent
/// does it, where that counts.
async fn may_run(
    state: &AppState,
    actor: &Actor,
    site: ServiceSite,
    action: &str,
) -> Result<Option<WorkspaceControl>, ApiError> {
    let company_id = site.company_id();
    let Actor::Agent {
        agent_id, run_id, ..
    } = *actor
    else {
        assert_company_permission(state, actor, company_id, "tasks:assign").await?;
        return Ok(None);
    };
    let store = &state.store;
    if !agent_has_standard_trust(store, company_id, agent_id, run_id).await? {
        return Err(ApiError::forbidden(
            "Low-trust runs cannot manage workspace runtime services",
        ));
    }
    let tasks: Vec<(Uuid, Option<Uuid>)> = match site {
        ServiceSite::Project(place, id) => {
            let tasks = store.open_workspace_tasks(company_id, id, agent_id).await?;
            let project = Some(place.project_id);
            tasks.into_iter().map(|task| (task, project)).collect()
        }
        ServiceSite::Task { workspace_id, .. } => {
            store
                .open_tasks_in_worktree(company_id, workspace_id, agent_id)
                .await?
        }
    };
    let for_work = |issue_id: Option<Uuid>| {
        let leased = matches!(site, ServiceSite::Task { .. }) && action != "run";
        leased.then(|| WorkspaceControl {
            action: action.to_owned(),
            agent_id,
            run_id,
            issue_id,
        })
    };
    for (issue_id, of_site) in tasks {
        // A task can work in the workspace of another project than its own.
        let own = store.get_issue(issue_id).await?.project_id;
        let mut trusted = true;
        for project_id in [of_site, own] {
            let context = IssueTrustContext {
                issue_id,
                company_id,
                project_id,
            };
            let source = SourceTrustActor {
                agent_id: Some(agent_id),
                run_id,
            };
            let trust = resolve_actor_source_trust_state(store, &context, &source).await;
            trusted = trusted && matches!(trust, Ok(ActorSourceTrustState::Standard));
        }
        if trusted {
            return Ok(for_work(Some(issue_id)));
        }
    }
    if store.get_agent(agent_id).await?.role == AgentRole::Ceo {
        return Ok(for_work(None));
    }
    Err(ApiError::forbidden(NOT_ALLOWED))
}

/// The job that was asked for, with its command.
fn chosen_job(found: Option<&WorkspaceCommand>) -> Result<(&WorkspaceCommand, &str), ApiError> {
    let job = found.ok_or_else(|| ApiError::validation("Select a workspace job to run"))?;
    if job.kind == CommandKind::Service {
        return Err(ApiError::validation(format!(
            "Workspace service \"{}\" should be started or restarted, not run",
            job.name
        )));
    }
    if let Some(why) = &job.disabled_reason {
        return Err(ApiError::validation(why));
    }
    let command = job.command.as_deref().ok_or_else(|| {
        ApiError::validation(format!("Workspace job \"{}\" is missing command", job.name))
    })?;
    Ok((job, command))
}

/// The services an action is about.
#[derive(Debug, Default)]
struct ChosenServices {
    /// Their places among those that are set up.
    start: Vec<usize>,
    stop: Vec<WorkspaceService>,
    /// Whose wanted state changes.
    changed: Vec<usize>,
}

/// One when it is named in any way, else all of them.
fn chosen_services(
    action: &str,
    command: Option<&WorkspaceCommand>,
    body: &ControlBody,
    all: &[&WorkspaceCommand],
    known: Vec<WorkspaceService>,
) -> Result<ChosenServices, ApiError> {
    if let Some(job) = command.filter(|command| command.kind == CommandKind::Job) {
        return Err(ApiError::validation(format!(
            "Workspace job \"{}\" can only be run",
            job.name
        )));
    }
    let place = |id: &str| all.iter().position(|service| service.id == id);
    let row = body
        .runtime_service_id
        .map(|id| {
            let row = known.iter().find(|service| service.id == id);
            row.cloned()
                .ok_or_else(|| ApiError::not_found("Runtime service not found for this workspace"))
        })
        .transpose()?;
    let named = command.is_some() || body.service_index.is_some() || row.is_some();
    let differ =
        || ApiError::validation("The command and the runtime service are not the same service");
    let of_row = row.as_ref().map(|row| row.command_id.as_deref());
    if let (Some(command), Some(of_row)) = (command, of_row)
        && of_row != Some(command.id.as_str())
    {
        return Err(differ());
    }
    let index = match (command, body.service_index, &row) {
        (Some(command), ..) => place(&command.id),
        (None, Some(index), _) => {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            if index >= all.len() {
                return Err(ApiError::validation(
                    "Selected runtime service is not defined in this workspace runtime config",
                ));
            }
            if of_row.is_some_and(|of_row| of_row != Some(all[index].id.as_str())) {
                return Err(differ());
            }
            Some(index)
        }
        (None, None, Some(row)) => row.command_id.as_deref().and_then(place),
        (None, None, None) => None,
    };
    let mut chosen = ChosenServices::default();
    if action != "stop" {
        chosen.start = match index {
            Some(index) => {
                if let Some(why) = &all[index].disabled_reason {
                    return Err(ApiError::validation(why));
                }
                vec![index]
            }
            None if named => {
                return Err(ApiError::validation(
                    "This service is no longer set up for the workspace, so it can only be stopped",
                ));
            }
            None => {
                let usable = |at: &usize| all[*at].disabled_reason.is_none();
                (0..all.len()).filter(usable).collect()
            }
        };
        if chosen.start.is_empty() {
            return Err(ApiError::validation(
                "The workspace has no workspace command configuration",
            ));
        }
        chosen.changed.clone_from(&chosen.start);
    } else {
        chosen.changed = index.map_or_else(
            || {
                if named {
                    Vec::new()
                } else {
                    (0..all.len()).collect()
                }
            },
            |index| vec![index],
        );
    }
    if action != "start" {
        chosen.stop = match (row, index) {
            (Some(row), _) => vec![row],
            (None, Some(index)) => {
                let id = Some(all[index].id.as_str());
                let same = |service: &WorkspaceService| service.command_id.as_deref() == id;
                known.into_iter().filter(same).collect()
            }
            (None, None) => known,
        };
    }
    chosen.stop.retain(|service| service.live);
    Ok(chosen)
}

/// What an action on services needs, as it runs without its caller.
struct ServiceAction {
    state: AppState,
    site: ServiceSite,
    workspace: Value,
    all: Vec<WorkspaceCommand>,
    chosen: ChosenServices,
    starter: Starter,
    /// What a command wrote that ran before them.
    said: String,
}

/// The workspace as it is now, when nothing of what counts changed since it
/// was looked up. `Err` says why nothing is done there.
async fn unchanged(store: &Store, site: ServiceSite, before: &Value) -> Result<Value, String> {
    let now = store.service_workspace(site).await.map_err(|err| {
        tracing::error!(?err, id = %site.id(), "workspace not read again");
        "The workspace could not be read".to_owned()
    })?;
    let now = now.ok_or("The workspace is closed, or not there any more")?;
    let same = |key: &str| now[key] == before[key];
    let runtime = |of: &Value| of["runtimeConfig"]["workspaceRuntime"].clone();
    let texts = [
        "cwd",
        "repoUrl",
        "repoRef",
        "defaultRef",
        "sharedWorkspaceKey",
        "runtimeProvisionCommand",
        "agreed",
        "making",
        "taskGone",
    ];
    if !texts.into_iter().all(same) || runtime(&now) != runtime(before) {
        return Err("The settings of the workspace changed meanwhile. Try again.".to_owned());
    }
    Ok(now)
}

impl ServiceAction {
    /// What was looked up before the workspace was claimed may have changed
    /// since: by another action, or by somebody who sets it up.
    async fn look_again(&mut self) -> Result<(), String> {
        let store = &self.state.store;
        let failed = |err: paperclip_db::StoreError| {
            tracing::error!(?err, id = %self.site.id(), "workspace not read again");
            "The workspace could not be read".to_owned()
        };
        let now = unchanged(store, self.site, &self.workspace).await?;
        let known = store.services_of(self.site).await.map_err(failed)?;
        let ids: Vec<Uuid> = self.chosen.stop.iter().map(|service| service.id).collect();
        let stop = known.into_iter();
        let stop = stop.filter(|service| service.live && ids.contains(&service.id));
        self.chosen.stop = stop.collect();
        self.workspace = now;
        Ok(())
    }

    /// What the project set up to run before services start, unless all of
    /// them run already.
    async fn before_start(&mut self) -> Result<(), String> {
        let known = self.state.store.services_of(self.site).await;
        let known = known.map_err(|err| {
            tracing::error!(?err, id = %self.site.id(), "services not read");
            "The services could not be read".to_owned()
        })?;
        let services = workspace_services::services(&self.all);
        let runs = |at: &usize| {
            let id = Some(services[*at].id.as_str());
            let mut live = known.iter().filter(|service| service.live);
            live.any(|service| service.command_id.as_deref() == id)
        };
        if self.chosen.start.iter().all(runs) {
            return Ok(());
        }
        let (actor, company) = (&self.starter.actor, self.site.company_id());
        let stop = &self.state.shutdown;
        let (said, done) = before_services(&self.workspace, actor, company, stop).await;
        self.said = said;
        done?;
        // That can take minutes, in which people change the settings.
        self.workspace = unchanged(&self.state.store, self.site, &self.workspace).await?;
        Ok(())
    }

    /// One after the other. What was done stays when the next one fails.
    async fn done(&mut self) -> Result<(), String> {
        self.look_again().await?;
        for service in &self.chosen.stop {
            workspace_services::stop(&self.state.store, service).await?;
        }
        // Those that were stopped for it stay stopped when this fails, and
        // are still wanted.
        self.before_start().await?;
        let services = workspace_services::services(&self.all);
        let mut started = Vec::new();
        let mut failed = Ok(());
        for index in &self.chosen.start {
            let what = ServiceToStart {
                site: self.site,
                workspace: &self.workspace,
                command: services[*index],
                index: *index,
            };
            let host = ServiceHost::from(&self.state);
            let begun = workspace_services::start(&host, &what, &self.starter).await;
            failed = begun.map(|_| ());
            if failed.is_err() {
                break;
            }
            started.push(*index);
        }
        let store = &self.state.store;
        let run = !self.chosen.start.is_empty();
        let changed = if run { &started } else { &self.chosen.changed };
        // What an agent does in its run holds for that run: it is not what
        // people want, neither to run on nor to stay stopped.
        let for_run = self.starter.used_by.is_some();
        if !changed.is_empty() && !for_run {
            let changed: Vec<String> = changed.iter().map(|at| services[*at].id.clone()).collect();
            let in_worktree = matches!(self.site, ServiceSite::Task { .. });
            let next = |config: &Value| {
                workspace_services::wanted_after(config, &changed, run, in_worktree)
            };
            let saved = store.want_workspace_services(self.site, next);
            saved.await.map_err(|err| {
                tracing::error!(?err, id = %self.site.id(), "wanted services not saved");
                "Which services should run could not be saved".to_owned()
            })?;
        }
        failed
    }
}

fn said_of(action: &str) -> &'static str {
    match action {
        "stop" => {
            "Stopped workspace runtime services.\n\
             This does not pause issue work or held wake scheduling."
        }
        "restart" => {
            "Restarted workspace runtime services.\n\
             This does not pause issue work or held wake scheduling."
        }
        _ => "Started workspace runtime services.\n",
    }
}

/// Tell the feed how an action ended.
async fn note_action(
    state: &AppState,
    actor: &Actor,
    site: ServiceSite,
    done: &Value,
    mut details: Value,
) {
    for (key, value) in [
        ("operationId", "id"),
        ("status", "status"),
        ("exitCode", "exitCode"),
    ] {
        details[key] = done[value].clone();
    }
    let action = details["action"].as_str().unwrap_or("run");
    let (action, on) = match site {
        ServiceSite::Project(place, _) => {
            let action = format!("project.workspace_runtime_{action}");
            (action, ("project", place.project_id))
        }
        ServiceSite::Task { workspace_id, .. } => {
            let action = format!("execution_workspace.runtime_{action}");
            (action, ("execution_workspace", workspace_id))
        }
    };
    note_change(state, actor, site.company_id(), &action, on, &details).await;
}

fn known_action(action: &str) -> Result<String, ApiError> {
    let action = action.trim().to_lowercase();
    if ["start", "stop", "restart", "run"].contains(&action.as_str()) {
        return Ok(action);
    }
    Err(ApiError::not_found("Workspace command action not found"))
}

async fn control(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, workspace, action)): Path<(String, String, String)>,
    Json(body): Json<ControlBody>,
) -> Result<Json<Value>, ApiError> {
    let action = known_action(&action)?;
    let project = readable_project(&state, &actor, &id).await?;
    let place = WorkspacePlace {
        company_id: project.company_id,
        project_id: project.id,
        may_name_folder: false,
    };
    let id = Uuid::parse_str(&workspace).map_err(|_| missing())?;
    let site = ServiceSite::Project(place, id);
    let workspace = state.store.service_workspace(site).await?;
    let workspace = workspace.ok_or_else(missing)?;
    let done = act(&state, &actor, site, workspace, action, body).await?;
    let workspace = state.store.service_workspace(site).await?;
    let workspace = workspace.ok_or_else(missing)?;
    Ok(Json(
        json!({ "workspace": shown(workspace), "operation": done }),
    ))
}

async fn control_task_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw, action)): Path<(String, String)>,
    Json(body): Json<ControlBody>,
) -> Result<Json<Value>, ApiError> {
    let action = known_action(&action)?;
    let (workspace_id, company_id, _) = readable_workspace(&state, &actor, &raw).await?;
    let site = ServiceSite::Task {
        company_id,
        workspace_id,
    };
    let workspace = state.store.service_workspace(site).await?;
    let workspace = workspace.ok_or_else(|| ApiError::conflict("This workspace is closed"))?;
    if action != "stop" {
        // Others have no folder of their own here.
        if workspace["providerType"] != "git_worktree" {
            return Err(ApiError::validation(
                "Commands run only in a workspace that is a git worktree. Use the workspace of \
                 the project for others.",
            ));
        }
        check_usable(&workspace).map_err(ApiError::conflict)?;
    }
    let done = act(&state, &actor, site, workspace, action, body).await?;
    let (_, _, workspace) = readable_workspace(&state, &actor, &raw).await?;
    Ok(Json(
        json!({ "workspace": shown_task_workspace(workspace), "operation": done }),
    ))
}

/// Do it, and return how it went when it went well.
async fn act(
    state: &AppState,
    actor: &Actor,
    site: ServiceSite,
    workspace: Value,
    action: String,
    body: ControlBody,
) -> Result<Value, ApiError> {
    let control = may_run(state, actor, site, &action).await?;
    // What runs can be stopped, wherever the workspace is by now.
    let folder = workspace["cwd"].as_str();
    if action != "stop" {
        if folder.is_none() {
            return Err(ApiError::validation(
                "The workspace needs a local path before Paperclip can run workspace commands",
            ));
        }
        check_folders_allowed(state, folder).await?;
    }
    // What a whole project shares is not for one agent to take away.
    let kept = matches!(actor, Actor::Agent { .. }) && !workspace["sharedWorkspaceKey"].is_null();
    if kept && matches!(action.as_str(), "stop" | "restart") {
        return Err(ApiError::forbidden(NOT_ALLOWED));
    }
    let all = commands(&workspace["runtimeConfig"]["workspaceRuntime"]);
    let id = body.workspace_command_id.as_deref().map(str::trim);
    let named = id.filter(|id| !id.is_empty()).map(|id| {
        let found = all.iter().find(|command| command.id == id);
        found.ok_or_else(|| ApiError::not_found("Workspace command not found for this workspace"))
    });
    let named = named.transpose()?;

    let (runner, run_id) = match actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => {
            let agent = JobActor {
                agent_id: Some(*agent_id),
                name: "Agent".to_owned(),
            };
            (agent, *run_id)
        }
        _ => {
            let board = JobActor {
                agent_id: None,
                name: "Board".to_owned(),
            };
            (board, None)
        }
    };
    let (project, of_project, of_task) = match site {
        ServiceSite::Project(place, id) => (json!(place.project_id), json!(id), Value::Null),
        ServiceSite::Task { workspace_id, .. } => (
            workspace["projectId"].clone(),
            workspace["projectWorkspaceId"].clone(),
            json!(workspace_id),
        ),
    };
    let mut facts = json!({
        "action": action,
        "projectId": project,
        "projectWorkspaceId": of_project,
        "executionWorkspaceId": of_task,
        "workspaceCommandId": named.map(|command| &command.id),
        "workspaceCommandKind": named.map(|command| match command.kind {
            CommandKind::Job => "job",
            CommandKind::Service => "service",
        }),
        "workspaceCommandName": named.map(|command| &command.name),
    });
    let mut new = SiteJob {
        phase: if action == "stop" {
            "workspace_teardown"
        } else {
            "workspace_provision"
        },
        command: format!("workspace command {action}"),
        cwd: folder.unwrap_or_default().to_owned(),
        metadata: Value::Null,
        control,
    };
    // Each is a task of its own from the start on: it ends properly when the
    // caller goes away, and when the server stops.
    let task = if action == "run" {
        let (command, text) = chosen_job(named)?;
        let job = shell_job(command, text, &workspace, &runner, state.shutdown.clone());
        if !tokio::fs::metadata(&job.cwd)
            .await
            .is_ok_and(|found| found.is_dir())
        {
            return Err(ApiError::validation(
                "The folder this job runs in is not there",
            ));
        }
        text.clone_into(&mut new.command);
        new.cwd = job.cwd.to_string_lossy().into_owned();
        new.metadata = facts.clone();
        let (state, actor, command) = (state.clone(), actor.clone(), command.clone());
        let before = workspace.clone();
        let jobs = state.workspace_jobs.clone();
        jobs.spawn(async move {
            let Some(claim) = state.store.start_site_job(site, &new).await? else {
                return Ok(None);
            };
            let store = &state.store;
            let done = match unchanged(store, site, &before).await {
                Ok(_) => run_filed_job(store, &claim, &command, job).await?,
                Err(why) => {
                    let end = WorkspaceJobEnd {
                        stderr: why,
                        metadata: json!({ "failureReason": "runtime_control_error" }),
                        ..WorkspaceJobEnd::default()
                    };
                    file_end(store, &claim, &end).await?
                }
            };
            note_action(&state, &actor, site, &done, facts).await;
            Ok::<_, ApiError>(Some(done))
        })
    } else {
        let known = state.store.services_of(site).await?;
        let services = workspace_services::services(&all);
        let chosen = chosen_services(&action, named, &body, &services, known)?;
        facts["runtimeServiceId"] = json!(body.runtime_service_id);
        facts["serviceIndex"] = json!(body.service_index);
        facts["runtimeServiceCount"] = json!(chosen.start.len());
        if let Some(text) = named.and_then(|command| command.command.as_ref()) {
            new.command.clone_from(text);
        }
        new.metadata = facts.clone();
        let mut work = ServiceAction {
            state: state.clone(),
            site,
            workspace: workspace.clone(),
            all: all.clone(),
            chosen,
            starter: Starter {
                actor: runner,
                run_id,
                // Without a working copy of their own runs have none.
                used_by: run_id.filter(|_| matches!(site, ServiceSite::Task { .. })),
                may_replace: !kept,
            },
            said: String::new(),
        };
        let (state, actor) = (state.clone(), actor.clone());
        let jobs = state.workspace_jobs.clone();
        jobs.spawn(async move {
            let store = &state.store;
            let Some(claim) = store.start_site_job(site, &new).await? else {
                return Ok(None);
            };
            let done = beating(store, &claim, work.done()).await;
            let stdout = std::mem::take(&mut work.said);
            let end = match done {
                Ok(()) => WorkspaceJobEnd {
                    succeeded: true,
                    exit_code: Some(0),
                    system: said_of(&action).to_owned(),
                    stdout,
                    ..WorkspaceJobEnd::default()
                },
                Err(why) => WorkspaceJobEnd {
                    stderr: why,
                    stdout,
                    metadata: json!({ "failureReason": "runtime_control_error" }),
                    ..WorkspaceJobEnd::default()
                },
            };
            let done = file_end(store, &claim, &end).await?;
            note_action(&state, &actor, site, &done, facts).await;
            Ok::<_, ApiError>(Some(done))
        })
    };
    let done = task
        .await
        .map_err(|err| ApiError::Internal(format!("workspace job: {err}")))??;
    let Some(mut done) = done else {
        return Err(ApiError::detailed(
            StatusCode::CONFLICT,
            "Another job or action is still running in this workspace.",
            "workspace_runtime_control_in_progress",
            json!({ "projectWorkspaceId": of_project, "executionWorkspaceId": of_task }),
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
        let job = done["metadata"]["action"] == "run";
        let name = named.map_or("", |command| command.name.as_str());
        let message = match (job, said.is_empty()) {
            (false, _) => said,
            (true, true) => format!("Workspace job \"{name}\" failed with exit code {code}"),
            (true, false) => format!("Workspace job \"{name}\" failed: {said}"),
        };
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            message,
            if job {
                "workspace_job_failed"
            } else {
                "workspace_service_failed"
            },
            json!({ "exitCode": done["exitCode"], "operationId": done["id"] }),
        ));
    }
    Ok(done)
}
