//! Whether the workspace chosen for a task may be used, when it is chosen and
//! by each run that works there (W2-41 T1; TS `validateSelection` in
//! `services/execution-workspaces.ts` and
//! `services/task-workspace-access.ts`).

use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::task_workspace::TaskWorkspace;
use paperclip_db::workspace_choice::{Selection, SourceMode};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::services::authorization::{agent_person, require_read_scope};
use crate::services::run_folder::RunFolderError;
use crate::services::trust_preset::{
    ActorSourceTrustState, IssueTrustContext, SourceTrustActor, agent_has_standard_trust,
    resolve_actor_source_trust_state,
};
use crate::services::workspace_policy::{check_place, has_commands};
use crate::services::workspace_repositories::checked_address;

/// Not which of them it is, nor what it was.
pub(super) const GONE: &str = "The workspace chosen for this task is not there any more, or this agent may \
     not work in it. Choose another one for the task.";
pub(super) const NOT_APART: &str = "This task is to be worked on in a working copy of its own, \
     and this installation or the project of that workspace does not make any. Choose another \
     workspace for the task.";
const OWN: &str = "This workspace was made for the task itself. Choose the workspace of the \
     project it was made from.";
const HIDES: &str = "This task is hidden from people who work in that workspace, and they would \
     not see it any more. Choose another one.";

/// Whether somebody may have the task worked on there.
pub async fn check_choice(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    saved: &TaskWorkspace,
    selection: &Selection,
) -> Result<(), ApiError> {
    let (store, company_id) = (&state.store, issue.company_id);
    check_place(state, actor, company_id, issue.project_id).await?;
    let mut steers = saved.settings.as_ref().is_some_and(has_commands);
    match selection {
        Selection::TaskDirectory {} => {}
        Selection::Existing { workspace_id } => {
            let missing = || ApiError::not_found("Workspace is unavailable or inaccessible");
            let scope = require_read_scope(actor)?;
            let id = *workspace_id;
            if !store
                .execution_workspace_readable(company_id, &scope, id)
                .await?
            {
                return Err(missing());
            }
            let found = store.shared_worktree(company_id, id, issue.id).await?;
            let found = found.ok_or_else(missing)?;
            if found.source == issue.id {
                return Err(ApiError::validation(OWN));
            }
            if found.hides {
                return Err(ApiError::validation(HIDES));
            }
            let policy = match found.project_id {
                Some(project) => store.get_project_execution_policy(project).await?,
                None => None,
            };
            let source = match found.project_workspace_id {
                Some(source) => store.workspace_source(company_id, source).await?,
                None => None,
            };
            steers = steers
                || found.has_commands
                || source.is_some_and(|source| source.has_commands)
                || policy.as_ref().is_some_and(has_commands);
        }
        Selection::ConfiguredSource {
            project_workspace_id,
            mode,
        } => {
            let missing = || ApiError::not_found("Workspace source is unavailable or inaccessible");
            let source = store.workspace_source(company_id, *project_workspace_id);
            let source = source.await?.ok_or_else(missing)?;
            let scope = require_read_scope(actor)?;
            let project = source.project_id;
            if !store.project_readable(company_id, &scope, project).await? {
                return Err(missing());
            }
            let address = source.repo_url.as_deref();
            if !source.has_folder && !address.is_some_and(|url| checked_address(url).is_ok()) {
                return Err(ApiError::validation(
                    "This workspace has no folder on this host, and no repository of github.com",
                ));
            }
            if *mode == SourceMode::ManagedIsolated {
                let settings = store.get_instance_settings().await?;
                if settings["experimental"]["enableIsolatedWorkspaces"] != true {
                    return Err(ApiError::validation(
                        "This installation does not make working copies for tasks",
                    ));
                }
            }
            // The commands of that project would run on what is there, or
            // on what the task makes of it.
            let settings = saved.settings.as_ref();
            let joined = matches!(saved.chosen()?, Some(Selection::Existing { .. }));
            let same = !joined
                && saved.project_workspace_id == Some(*project_workspace_id)
                && settings.is_some_and(|settings| settings["mode"] == mode.setting());
            if !same {
                let policy = store.get_project_execution_policy(project).await?;
                steers = steers || source.has_commands || policy.as_ref().is_some_and(has_commands);
            }
        }
    }
    if steers {
        if matches!(actor, Actor::Agent { .. }) {
            return Err(ApiError::forbidden(
                "Agent keys cannot choose what host-executed workspace commands run on",
            ));
        }
        assert_company_permission(state, actor, company_id, "agents:configure").await?;
    }
    Ok(())
}

/// What the run may read: what its agent and the person behind it both may.
fn scope_of(agent: &Agent, run: &HeartbeatRun) -> ReadScope {
    let person = run.responsible_user_id.as_deref();
    ReadScope::Agent {
        agent_id: agent.id,
        on_behalf_of: person.and_then(agent_person),
    }
}

/// Whether this run may work in a workspace of this project. Of its own
/// project when it may read it; of another one also only with trusted work.
async fn may_use(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    issue: &Issue,
    project_id: Uuid,
) -> Result<bool, StoreError> {
    let company_id = run.company_id;
    let scope = scope_of(agent, run);
    if !store
        .project_readable(company_id, &scope, project_id)
        .await?
    {
        return Ok(false);
    }
    if issue.project_id == Some(project_id) {
        return Ok(true);
    }
    if !agent_has_standard_trust(store, company_id, agent.id, Some(run.id)).await? {
        return Ok(false);
    }
    // Nor does the other project ask for work that is looked at first.
    let there = IssueTrustContext {
        issue_id: Uuid::nil(),
        company_id,
        project_id: Some(project_id),
    };
    is_trusted_there(store, &there, agent.id).await
}

/// Whether the work of this agent on a task needs no look first, by what its
/// task and project say now.
pub(crate) async fn is_trusted_with(
    store: &Store,
    issue: &Issue,
    agent_id: Uuid,
) -> Result<bool, StoreError> {
    let there = IssueTrustContext {
        issue_id: issue.id,
        company_id: issue.company_id,
        project_id: issue.project_id,
    };
    is_trusted_there(store, &there, agent_id).await
}

async fn is_trusted_there(
    store: &Store,
    there: &IssueTrustContext,
    agent_id: Uuid,
) -> Result<bool, StoreError> {
    let by = SourceTrustActor {
        agent_id: Some(agent_id),
        run_id: None,
    };
    match resolve_actor_source_trust_state(store, there, &by).await {
        Ok(trust) => Ok(trust == ActorSourceTrustState::Standard),
        Err(deny) if deny.reason == "store_error" => Err(StoreError::InvalidData(
            "trust preset".to_owned(),
            deny.detail,
        )),
        Err(_) => Ok(false),
    }
}

/// What is chosen for the task of a run that begins, after it took over what
/// waited. The right to it is asked each time, as it can be gone.
pub async fn choice_for_run(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    issue: &Issue,
) -> Result<Option<Selection>, RunFolderError> {
    let mut task = store.task_workspace(issue.id).await?;
    loop {
        let found = settled(store, agent, run, issue, &task).await;
        let now = store.task_workspace(issue.id).await?;
        // Somebody can say something else while this is looked at.
        if found.is_ok() || now == task {
            return found;
        }
        task = now;
    }
}

async fn settled(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    issue: &Issue,
    task: &TaskWorkspace,
) -> Result<Option<Selection>, RunFolderError> {
    let refused = |why: &str| RunFolderError::Refused(why.to_owned());
    let waiting = task.waiting()?;
    let waits = waiting.is_some();
    let Some(selection) = waiting.map_or_else(|| task.chosen(), |found| Ok(Some(found)))? else {
        return Ok(None);
    };
    match &selection {
        Selection::TaskDirectory {} => {}
        Selection::Existing { workspace_id } => {
            let company_id = run.company_id;
            let found = store.shared_worktree(company_id, *workspace_id, issue.id);
            let found = found.await?.ok_or_else(|| refused(GONE))?;
            if found.source == issue.id || (!waits && task.bound != Some(*workspace_id)) {
                return Err(refused(GONE));
            }
            let scope = scope_of(agent, run);
            let readable = store.execution_workspace_readable(company_id, &scope, *workspace_id);
            let mut may = readable.await?;
            if may {
                may = agent_has_standard_trust(store, company_id, agent.id, Some(run.id)).await?;
            }
            if let Some(project) = found.project_id.filter(|_| may) {
                may = may_use(store, agent, run, issue, project).await?;
            }
            if !may {
                return Err(refused(GONE));
            }
            if waits && found.hides {
                return Err(refused(HIDES));
            }
        }
        Selection::ConfiguredSource {
            project_workspace_id,
            ..
        } => {
            let source = store.workspace_source(run.company_id, *project_workspace_id);
            let source = source.await?.ok_or_else(|| refused(GONE))?;
            if !may_use(store, agent, run, issue, source.project_id).await? {
                return Err(refused(GONE));
            }
        }
    }
    if waits {
        let taken = store.take_over_selection(run.company_id, issue.id, run.id, task);
        taken.await.map_err(|err| match err {
            StoreError::Conflict(why) => RunFolderError::Refused(why),
            err => err.into(),
        })?;
    }
    Ok(Some(selection))
}
