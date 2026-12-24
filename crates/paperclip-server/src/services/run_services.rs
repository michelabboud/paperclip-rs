//! The services a run works with (W2-40 E6b; TS `ensureRuntimeServicesForRun`
//! and `releaseRuntimeServicesForRun` in `services/workspace-runtime.ts`).

use std::path::Path;
use std::time::Duration;

use paperclip_db::workspace_operations::{NewTaskWorkspaceJob, SiteJob, WorkspaceJobEnd};
use paperclip_db::workspace_services::{ServiceSite, UnusedService, WorkspaceService};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::services::agent_config::masked;
use crate::services::run_folder::{RunFolderError, TOO_LONG};
use crate::services::trust_preset::agent_has_standard_trust;
use crate::services::workspace_commands::{
    JobActor, WorkspaceCommand, beating, commands, file_end, filled,
};
use crate::services::workspace_services::{
    Begun, NEW, ServiceHost, ServiceToStart, Starter, check_usable, services, set_runtime, start,
    stop,
};
use crate::services::worktree_commands::{before_services, taken};

/// How often to look for services nobody works with any more.
const LOOK_INTERVAL: Duration = Duration::from_secs(30);
/// How long such a one is kept when its stop policy does not say (TS).
const IDLE_SECONDS: i64 = 1800;

/// Whose services are started, and where.
pub struct ServicesOfRun<'a> {
    pub run: &'a HeartbeatRun,
    pub agent: &'a Agent,
    pub issue: &'a Issue,
    pub workspace_id: Uuid,
    /// What the project sets up for its runs. `None` leaves what is set up
    /// for the runs of the task it was made for.
    pub runtime: Option<Option<&'a Value>>,
    /// Where the logs go.
    pub home: Option<&'a Path>,
    /// When the run would be taken for lost.
    pub until: Instant,
}

/// What came of starting them.
#[derive(Default)]
struct Done {
    begun: Vec<Begun>,
    /// What the command before them wrote.
    said: String,
    failed: Option<String>,
}

/// The services a run gets: all that nobody stopped (TS: `running` unless
/// it is said otherwise). Those of the project's own folder are started by
/// people.
fn for_a_run(workspace: &Value) -> Vec<(usize, WorkspaceCommand)> {
    if workspace["forRuns"] != true {
        return Vec::new();
    }
    let config = &workspace["runtimeConfig"];
    let all = commands(&config["workspaceRuntime"]);
    let usual = config["desiredState"].as_str().unwrap_or("running");
    let found = services(&all).into_iter().enumerate();
    let found = found.filter(|(at, command)| {
        let state = config["serviceStates"][at.to_string()].as_str();
        ["running", NEW].contains(&state.unwrap_or(usual)) && command.disabled_reason.is_none()
    });
    found.map(|(at, command)| (at, command.clone())).collect()
}

/// The services that were there for runs and are not set up any more. Each
/// can hold a port that others need.
async fn left_over(
    store: &Store,
    site: ServiceSite,
    workspace: &Value,
) -> Result<Vec<WorkspaceService>, StoreError> {
    let all = commands(&workspace["runtimeConfig"]["workspaceRuntime"]);
    let known = |id: &str| services(&all).iter().any(|command| command.id == id);
    let mut found = store.services_of(site).await?;
    found.retain(|service| {
        let set_up = service.command_id.as_deref().is_some_and(known);
        service.live && service.used_by.is_some() && !set_up
    });
    Ok(found)
}

/// The workspace as it is now.
async fn as_it_is(store: &Store, site: ServiceSite) -> Result<Value, String> {
    let found = store.service_workspace(site).await.map_err(|err| {
        tracing::error!(?err, id = %site.id(), "workspace not read again");
        "The workspace could not be read".to_owned()
    })?;
    found.ok_or_else(|| "The workspace was closed meanwhile".to_owned())
}

const NOT_TRUSTED: &str = "Services are set up for the runs of this task, and an agent whose \
     work is not trusted does not get any.";

async fn start_all(
    host: &ServiceHost<'_>,
    site: ServiceSite,
    starter: &Starter,
    agent: Uuid,
) -> Done {
    let mut done = Done::default();
    let work = async {
        let mut workspace = as_it_is(host.store, site).await?;
        let unread = |err: StoreError| {
            tracing::error!(?err, id = %site.id(), "services not read");
            "The services could not be read".to_owned()
        };
        let known = host.store.services_of(site).await.map_err(unread)?;
        let runs = |command: &WorkspaceCommand| {
            let id = Some(command.id.as_str());
            let mut live = known.iter().filter(|service| service.live);
            live.any(|service| service.command_id.as_deref() == id)
        };
        for old in left_over(host.store, site, &workspace)
            .await
            .map_err(unread)?
        {
            stop(host.store, &old).await?;
        }
        if for_a_run(&workspace).is_empty() {
            return Ok(());
        }
        // They can be set up while the run waits for its turn.
        let trusted =
            agent_has_standard_trust(host.store, site.company_id(), agent, starter.run_id);
        if !trusted.await.map_err(unread)? {
            return Err(NOT_TRUSTED.to_owned());
        }
        check_usable(&workspace)?;
        if !for_a_run(&workspace)
            .iter()
            .all(|(_, command)| runs(command))
        {
            let company = site.company_id();
            let (said, ready) =
                before_services(&workspace, &starter.actor, company, host.stop).await;
            done.said = said;
            ready?;
            // That can take minutes, in which people change the settings.
            workspace = as_it_is(host.store, site).await?;
            check_usable(&workspace)?;
        }
        for (index, command) in for_a_run(&workspace) {
            let what = ServiceToStart {
                site,
                workspace: &workspace,
                command: &command,
                index,
            };
            done.begun.push(start(host, &what, starter).await?);
        }
        Ok::<_, String>(())
    };
    let failed = work.await.err();
    done.failed = failed;
    done
}

/// Have the services run that are set up for the runs of a task, and tell
/// what the run is told of them. A run does not begin without them.
pub async fn services_of_run(
    store: &Store,
    what: &ServicesOfRun<'_>,
    cancelled: &CancellationToken,
) -> Result<Vec<Value>, RunFolderError> {
    let (run, agent, workspace_id) = (what.run, what.agent, what.workspace_id);
    let site = ServiceSite::Task {
        company_id: run.company_id,
        workspace_id,
    };
    if let Some(wanted) = what.runtime {
        let wanted = wanted.cloned().unwrap_or_default();
        // What people said for this one alone stays.
        let settle = |own: &mut Value, config: &mut Value, of_project: &Value| {
            if own["workspaceRuntime"] != true && config["workspaceRuntime"] != wanted {
                set_runtime(config, of_project, &wanted);
            }
        };
        store.change_worktree_settings(workspace_id, settle).await?;
    }
    let Some(workspace) = store.service_workspace(site).await? else {
        return Ok(Vec::new());
    };
    let all = commands(&workspace["runtimeConfig"]["workspaceRuntime"]);
    let any = workspace["forRuns"] == true && !services(&all).is_empty();
    let starts = !for_a_run(&workspace).is_empty();
    let idle = !starts && left_over(store, site, &workspace).await?.is_empty();
    if idle && !any {
        return Ok(Vec::new());
    }
    if any && !agent_has_standard_trust(store, run.company_id, agent.id, Some(run.id)).await? {
        return Err(RunFolderError::Refused(NOT_TRUSTED.to_owned()));
    }
    if idle {
        return Ok(Vec::new());
    }
    if starts {
        check_usable(&workspace).map_err(|why| RunFolderError::Refused(why.to_owned()))?;
    }
    let home = what.home.ok_or_else(|| {
        RunFolderError::Refused("There is no folder for the logs of services".to_owned())
    })?;

    let new = NewTaskWorkspaceJob {
        company_id: run.company_id,
        workspace_id,
        run_id: Some(run.id),
        issue_id: Some(what.issue.id),
        phase: "workspace_provision",
        command: "workspace command start".to_owned(),
        cwd: workspace["cwd"].as_str().unwrap_or_default().to_owned(),
        metadata: json!({ "action": "start", "reason": "run" }),
        closing: false,
        control: None,
    };
    let claim = tokio::time::timeout_at(what.until, taken(store, &new, cancelled)).await;
    let claim = claim.map_err(|_| RunFolderError::Refused(TOO_LONG.to_owned()))??;
    let stopped = cancelled.child_token();
    let host = ServiceHost {
        store,
        home,
        stop: &stopped,
    };
    let starter = Starter {
        actor: JobActor {
            agent_id: Some(agent.id),
            name: agent.name.clone(),
        },
        run_id: Some(run.id),
        used_by: Some(run.id),
        may_replace: true,
    };
    let mut late = false;
    let done = {
        let work = beating(store, &claim, start_all(&host, site, &starter, agent.id));
        tokio::pin!(work);
        tokio::select! {
            done = &mut work => done,
            () = tokio::time::sleep_until(what.until) => {
                late = true;
                // What is half started is ended properly.
                stopped.cancel();
                work.await
            }
        }
    };
    let Done {
        begun,
        said,
        failed,
    } = done;
    let end = match &failed {
        None => WorkspaceJobEnd {
            succeeded: true,
            exit_code: Some(0),
            stdout: said,
            system: "The services of the run are there.\n".to_owned(),
            ..WorkspaceJobEnd::default()
        },
        Some(why) => WorkspaceJobEnd {
            stdout: said,
            stderr: why.clone(),
            metadata: json!({ "failureReason": "runtime_control_error" }),
            ..WorkspaceJobEnd::default()
        },
    };
    file_end(store, &claim, &end).await?;
    if cancelled.is_cancelled() {
        return Err(RunFolderError::Cancelled);
    }
    if late {
        return Err(RunFolderError::Refused(TOO_LONG.to_owned()));
    }
    if let Some(why) = failed {
        // The rest is what the service wrote.
        let first = why.lines().next().unwrap_or_default();
        return Err(RunFolderError::Refused(format!(
            "The services of this task are not ready. {first}. What was written is with the \
             operations of the workspace."
        )));
    }
    let known = store.services_of(site).await?;
    let told = begun.iter().filter_map(|begun| {
        let service = known.iter().find(|service| service.id == begun.id)?;
        Some(json!({
            "id": service.id,
            "companyId": service.company_id,
            "executionWorkspaceId": workspace_id,
            "issueId": what.issue.id,
            "serviceName": service.name,
            "status": "running",
            "port": service.port,
            "url": service.url,
            "reused": !begun.new,
        }))
    });
    Ok(told.collect())
}

/// Tell the task what was started for it (TS `buildWorkspaceReadyComment`),
/// without the folders of the host.
pub fn ready_comment(branch: &str, services: &[Value]) -> Option<String> {
    if services.iter().all(|service| service["reused"] == true) {
        return None;
    }
    let mut lines = vec![
        "## Workspace Ready".to_owned(),
        String::new(),
        "- Strategy: `git_worktree`".to_owned(),
        format!("- Branch: `{branch}`"),
    ];
    for service in services {
        let url = masked(&service["url"]);
        let place = url.as_str().unwrap_or("running");
        let name = service["serviceName"].as_str().unwrap_or("Service");
        let reused = if service["reused"] == true {
            " (reused)"
        } else {
            ""
        };
        lines.push(format!("- Service: {name}: {place}{reused}"));
    }
    Some(lines.join("\n"))
}

/// Whether a service goes that no run works with any more.
fn is_over(unused: &UnusedService, now: OffsetDateTime) -> bool {
    let policy = &unused.stop_policy;
    match filled(policy.get("type")) {
        _ if unused.ephemeral => true,
        Some("on_run_finish") => true,
        Some("idle_timeout") => {
            let seconds = policy["idleSeconds"].as_f64();
            // A cast of a number that is too large gives the largest one.
            let seconds = seconds.map_or(IDLE_SECONDS, |seconds| seconds as i64);
            let idle = time::Duration::seconds(seconds.max(1));
            now - unused.since >= idle
        }
        _ => false,
    }
}

/// End what the run of a task leaves behind, if no other one needs it.
pub async fn release_after(store: &Store, issue_id: Uuid) {
    match store.workspace_of_task(issue_id).await {
        Ok(Some(workspace)) => release(store, Some(workspace)).await,
        Ok(None) => {}
        Err(err) => tracing::error!(?err, %issue_id, "could not look for services of a run"),
    }
}

/// End the services that no run works with any more, when their stop policy
/// says so: in one workspace, or in all. What cannot be done is told in the
/// log and the operations.
pub async fn release(store: &Store, only: Option<Uuid>) {
    let now = OffsetDateTime::now_utc;
    let found = match store.unused_services(only).await {
        Ok(found) => found,
        Err(err) => {
            tracing::error!(?err, "could not look for services nobody uses");
            return;
        }
    };
    let mut last = None;
    for unused in found.iter().filter(|unused| is_over(unused, now())) {
        // They come one workspace after the other.
        if last.replace(unused.site.id()) == Some(unused.site.id()) {
            continue;
        }
        match release_in(store, unused).await {
            // Closing it, or whatever runs there, comes first.
            Ok(()) | Err(StoreError::Conflict(_)) => {}
            Err(err) => {
                tracing::error!(?err, id = %unused.site.id(), "unused services not stopped");
            }
        }
    }
}

async fn release_in(store: &Store, first: &UnusedService) -> Result<(), StoreError> {
    let new = SiteJob {
        phase: "workspace_teardown",
        command: "workspace command stop".to_owned(),
        cwd: first.folder.clone().unwrap_or_default(),
        metadata: json!({ "action": "stop", "reason": "run_finished" }),
        control: None,
    };
    let Some(claim) = store.start_site_job(first.site, &new).await? else {
        return Ok(());
    };
    // A run can have begun before the workspace was claimed. One that begins
    // now waits, and starts them again.
    let work = async {
        let mut failed = Vec::new();
        let now = OffsetDateTime::now_utc();
        let found = store.unused_services(Some(first.site.id())).await?;
        for unused in found.iter().filter(|unused| is_over(unused, now)) {
            if let Err(why) = stop(store, &unused.service).await {
                failed.push(why);
                // Not tried for ever: it is shown, and people can stop it.
                let (id, by) = (unused.service.id, unused.service.used_by);
                store.keep_service(id, by, &Value::Null, false).await?;
            }
        }
        Ok::<_, StoreError>(failed)
    };
    let done = beating(store, &claim, work).await;
    let failed = match &done {
        Ok(failed) => failed.join("\n"),
        Err(_) => "The services could not be read".to_owned(),
    };
    let end = if failed.is_empty() {
        WorkspaceJobEnd {
            succeeded: true,
            exit_code: Some(0),
            system: "Stopped the services no run works with any more.\n".to_owned(),
            ..WorkspaceJobEnd::default()
        }
    } else {
        tracing::warn!(id = %first.site.id(), failed, "unused services still run");
        WorkspaceJobEnd {
            stderr: failed,
            metadata: json!({ "failureReason": "runtime_control_error" }),
            ..WorkspaceJobEnd::default()
        }
    };
    file_end(store, &claim, &end).await?;
    done.map(|_| ())
}

/// Look for them until the server stops.
pub async fn watch_unused(store: Store, shutdown: CancellationToken) {
    loop {
        tokio::select! {
            () = tokio::time::sleep(LOOK_INTERVAL) => {}
            () = shutdown.cancelled() => return,
        }
        release(&store, None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_nobody_uses_goes_when_its_policy_says_so() {
        let now = OffsetDateTime::now_utc();
        let over = |policy: Value, ephemeral: bool, idle: i64| {
            let unused = UnusedService {
                site: ServiceSite::Task {
                    company_id: Uuid::nil(),
                    workspace_id: Uuid::nil(),
                },
                folder: None,
                service: WorkspaceService {
                    id: Uuid::nil(),
                    company_id: Uuid::nil(),
                    workspace_id: None,
                    name: "web".to_owned(),
                    live: true,
                    command_id: None,
                    reuse_key: None,
                    port: None,
                    url: None,
                    identity: None,
                    used_by: None,
                },
                ephemeral,
                stop_policy: policy,
                since: now - time::Duration::seconds(idle),
            };
            is_over(&unused, now)
        };
        for (policy, ephemeral, idle, expected) in [
            (Value::Null, false, 1_000_000, false),
            (Value::Null, true, 0, true),
            (json!({ "type": "manual" }), false, 1_000_000, false),
            (json!({ "type": "on_run_finish" }), false, 0, true),
            (json!({ "type": "idle_timeout" }), false, 1799, false),
            (json!({ "type": "idle_timeout" }), false, 1800, true),
            (
                json!({ "type": "idle_timeout", "idleSeconds": 60 }),
                false,
                59,
                false,
            ),
            (
                json!({ "type": "idle_timeout", "idleSeconds": 60 }),
                false,
                60,
                true,
            ),
            (
                json!({ "type": "idle_timeout", "idleSeconds": -5 }),
                false,
                0,
                false,
            ),
            (
                json!({ "type": "idle_timeout", "idleSeconds": 1e300 }),
                false,
                60,
                false,
            ),
        ] {
            let said = format!("{policy} {ephemeral} {idle}");
            assert_eq!(over(policy, ephemeral, idle), expected, "{said}");
        }
    }

    #[test]
    fn a_run_gets_what_nobody_stopped() {
        let names = |config: Value| -> Vec<usize> {
            let mut config = config;
            config["workspaceRuntime"] = json!({ "services": [
                { "name": "web", "command": "a" }, { "name": "api", "command": "b" },
            ] });
            let found = for_a_run(&json!({ "forRuns": true, "runtimeConfig": config }));
            found.into_iter().map(|(at, _)| at).collect()
        };
        assert_eq!(names(json!({})), [0, 1]);
        assert_eq!(names(json!({ "serviceStates": { "0": "stopped" } })), [1]);
        assert_eq!(names(json!({ "serviceStates": { "1": "manual" } })), [0]);
        let stopped = json!({ "desiredState": "stopped", "serviceStates": { "1": "running" } });
        assert_eq!(names(stopped), [1]);
        let new =
            json!({ "desiredState": "stopped", "serviceStates": { "0": NEW, "1": "stopped" } });
        assert_eq!(names(new), [0]);
        // Nor what somebody turned off.
        let off = json!({ "forRuns": true, "runtimeConfig": { "workspaceRuntime": { "services": [
            { "name": "web", "command": "a", "disabledReason": "broken" },
        ] } } });
        assert!(for_a_run(&off).is_empty());
    }

    #[test]
    fn a_task_is_told_of_services_that_are_new() {
        let old = json!({ "serviceName": "api", "url": null, "reused": true });
        assert_eq!(ready_comment("one", &[]), None);
        assert_eq!(ready_comment("one", std::slice::from_ref(&old)), None);
        let new = json!({ "serviceName": "web", "url": "http://127.0.0.1:4000/", "reused": false });
        let said = ready_comment("one", &[new, old]).unwrap();
        assert!(said.starts_with("## Workspace Ready\n\n- Strategy: `git_worktree`\n"));
        assert!(said.contains("- Branch: `one`"), "{said}");
        assert!(
            said.contains("- Service: web: http://127.0.0.1:4000/"),
            "{said}"
        );
        assert!(said.ends_with("- Service: api: running (reused)"), "{said}");
    }
}
