//! Choosing where a task is worked on, and further repositories there (W2-41
//! T1 and T3; TS `routes/task-workspaces.ts`).

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::{delete, get, post};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::task_workspace::TaskWorkspace;
use paperclip_db::workspace_choice::{AnsweredSelection, AskedSelection, Selection};
use paperclip_db::workspace_repositories::{
    AnsweredRepository, AskedRepository, ChosenBy, LOCAL_BOARD, RepositoryPlace,
};
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_execution_workspaces::{require_trust, shown};
use crate::routes_issues::{load_issue_by_ref, require_assignee_actor};
use crate::routes_mcp5::readable_workspace;
use crate::routes_privacy::note_change;
use crate::services::authorization::require_read_scope;
use crate::services::repository_catalog::load;
use crate::services::run_folder::{configured, own_folder};
use crate::services::workspace_choice::{check_choice, is_trusted_with};
use crate::services::workspace_policy::check_place;
use crate::services::workspace_repositories::{
    NOT_TRUSTED, checked_address, checked_ref, is_absent, path_of, place_of_task,
};

const MAX_KEY: usize = 200;
const MAX_REPOSITORY_KEY: usize = 240;
/// When a choice takes effect.
const NEXT_RUN: &str = "next_normal_admission";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/issues/{id}/workspace", get(inspect).put(select))
        .route(
            "/api/issues/{id}/workspace/repositories",
            post(ask_for_repository),
        )
        .route(
            "/api/issues/{id}/workspace/repositories/{repository_id}",
            delete(withdraw_repository),
        )
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RepositorySource {
    Url { url: String },
    Catalog { id: String },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RepositoryBody {
    repository: RepositorySource,
    r#ref: Option<String>,
    request_key: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SelectBody {
    selection: Selection,
    expected_binding_revision: u32,
    request_key: String,
}

async fn inspect(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    let task = state.store.task_workspace(issue.id).await?;
    // Who may not see it is told of none, and can choose another one.
    let workspace = match task.bound {
        Some(id) => match readable_workspace(&state, &actor, &id.to_string()).await {
            Ok((_, _, workspace)) => shown(workspace),
            Err(ApiError::NotFound(_)) => Value::Null,
            Err(err) => return Err(err),
        },
        None => Value::Null,
    };
    // As for the task itself: who may not see its project is not told.
    let seen = match issue.project_id {
        Some(project) => {
            let scope = require_read_scope(&actor)?;
            let store = &state.store;
            store
                .project_readable(issue.company_id, &scope, project)
                .await?
        }
        None => true,
    };
    let place = match repository_place(&state, &issue, &task).await {
        Ok(place) => Some(place),
        // There is none yet.
        Err(ApiError::Conflict(_)) => None,
        Err(err) => return Err(err),
    };
    // Those of a workspace only for who sees that.
    let place = place.filter(|place| match place {
        RepositoryPlace::Worktree(_) => !workspace.is_null(),
        RepositoryPlace::Task(_) => true,
    });
    let repositories = match place {
        Some(place) => state.store.repositories_in(issue.company_id, place).await?,
        None => Vec::new(),
    };
    let prepare = place.map_or("unsupported", |_| NEXT_RUN);
    let told = |choice: Option<Value>| choice.filter(|_| seen);
    Ok(Json(json!({
        "issueId": issue.id,
        "bindingRevision": task.revision,
        "selection": told(task.selection),
        "pendingSelection": told(task.pending),
        "workspace": workspace,
        "repositories": repositories,
        "capabilities": { "prepareRepository": prepare, "selectWorkspace": NEXT_RUN },
        "fileLocations": {
            "taskFiles": "workspace",
            "personalInstructionsAndMemory": "AGENT_HOME",
            "providerHome": "runtime_managed",
        },
    })))
}

/// Where further repositories of this task go.
async fn repository_place(
    state: &AppState,
    issue: &Issue,
    task: &TaskWorkspace,
) -> Result<RepositoryPlace, ApiError> {
    let settled = match issue.assignee_agent_id {
        Some(agent) => {
            let agent = state.store.get_agent(agent).await?;
            configured(&agent.adapter_config).is_some()
        }
        None => false,
    };
    place_of_task(issue, task, settled)
}

/// An agent chooses only for the task its run works on.
async fn check_run(state: &AppState, actor: &Actor, issue: &Issue) -> Result<(), ApiError> {
    let Actor::Agent { run_id, .. } = *actor else {
        return Ok(());
    };
    let works_on = match run_id {
        Some(run) => {
            let run = state.store.get_run_context(issue.company_id, run).await?;
            run.and_then(|run| run.issue_id)
        }
        None => None,
    };
    if works_on != Some(issue.id) {
        return Err(ApiError::forbidden(
            "An agent chooses a workspace only for the task its run works on",
        ));
    }
    require_assignee_actor(actor, issue)
}

async fn select(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
    Json(body): Json<SelectBody>,
) -> Result<Json<Value>, ApiError> {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    check_run(&state, &actor, &issue).await?;
    let key = body.request_key.trim();
    if key.is_empty() || key.chars().count() > MAX_KEY {
        return Err(ApiError::validation(format!(
            "requestKey must have 1 to {MAX_KEY} characters"
        )));
    }
    let asked = AskedSelection {
        selection: body.selection,
        key: key.to_owned(),
        revision: i64::from(body.expected_binding_revision),
    };
    let store = &state.store;
    let saved = store.task_workspace(issue.id).await?;
    let answer = if let Some(answer) = saved.answered(&asked)? {
        answer
    } else {
        check_choice(&state, &actor, &issue, &saved, &asked.selection).await?;
        let company_id = issue.company_id;
        let answer = store.select_task_workspace(company_id, issue.id, &saved, &asked);
        let answer = answer.await?;
        // With the project, by which the feed leaves out what tells of it.
        let details = json!({ "projectId": issue.project_id,
            "workspaceSelection": asked.selection, "applies": NEXT_RUN });
        let action = "issue.workspace.selection_requested";
        let entity = ("issue", issue.id);
        note_change(&state, &actor, company_id, action, entity, &details).await;
        answer
    };
    Ok(Json(match answer {
        AnsweredSelection::Scheduled(revision) => {
            json!({ "kind": "scheduled", "applies": NEXT_RUN, "bindingRevision": revision })
        }
        AnsweredSelection::Applied(revision) => {
            json!({ "kind": "applied", "bindingRevision": revision })
        }
    }))
}

/// The place for a repository of this task, for somebody who may put one
/// there, and its folder.
async fn place_for(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<(RepositoryPlace, Option<std::path::PathBuf>), ApiError> {
    check_run(state, actor, issue).await?;
    check_place(state, actor, issue.company_id, issue.project_id).await?;
    require_trust(state, actor, issue.company_id).await?;
    let store = &state.store;
    if matches!(actor, Actor::Agent { .. }) {
        let mode = store.task_work_mode(issue.id).await?;
        if !matches!(mode.as_deref(), Some("standard" | "skill_test")) {
            return Err(ApiError::forbidden(
                "Repositories are not asked for while a task is only planned or asked about",
            ));
        }
    }
    let task = store.task_workspace(issue.id).await?;
    let place = repository_place(state, issue, &task).await?;
    let folder = match place {
        RepositoryPlace::Task(id) => Some(own_folder(&state.config.paperclip_home, id)),
        RepositoryPlace::Worktree(id) => {
            let found = readable_workspace(state, actor, &id.to_string()).await;
            let (_, _, workspace) = found.map_err(|err| match err {
                ApiError::NotFound(_) => ApiError::conflict(
                    "The workspace of this task is not one you can work in. Choose another one.",
                ),
                err => err,
            })?;
            workspace["cwd"].as_str().map(std::path::PathBuf::from)
        }
    };
    Ok((place, folder))
}

/// What it is about in the activity feed.
fn entity(place: RepositoryPlace) -> (&'static str, Uuid) {
    match place {
        RepositoryPlace::Worktree(id) => ("execution_workspace", id),
        RepositoryPlace::Task(id) => ("issue", id),
    }
}

/// A repository from the list of whoever asks. It is fetched with a sign-in
/// of theirs, which only they can lend.
pub(crate) async fn chosen_from_list(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    id: &str,
) -> Result<(String, ChosenBy), ApiError> {
    let local = matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    );
    let user_id = match actor.browser_user_id() {
        _ if local => LOCAL_BOARD.to_owned(),
        Some(user) => user.to_string(),
        None => {
            return Err(ApiError::forbidden(
                "Only people who are signed in choose from the list of GitHub repositories. Give \
                 the address of a public one.",
            ));
        }
    };
    // As the run looks at it, for which administrators are members like others.
    let ids = BTreeSet::from([issue.id]);
    let scope = ReadScope::User(user_id.clone());
    let company_id = issue.company_id;
    if !local
        && state
            .store
            .readable_issue_ids(company_id, &scope, &ids)
            .await?
            .is_empty()
    {
        return Err(ApiError::forbidden(
            "This task is not shared with you, so your sign-in is not used for it",
        ));
    }
    let catalog = load(state, actor, company_id).await?;
    let found = catalog.repositories.iter().find(|one| one.id == id);
    let found = found.ok_or_else(|| {
        ApiError::forbidden("You do not reach this repository any more. Refresh the list.")
    })?;
    let by = ChosenBy {
        repository_id: found.id.clone(),
        user_id,
    };
    Ok((checked_address(&found.url)?, by))
}

async fn ask_for_repository(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
    Json(body): Json<RepositoryBody>,
) -> Result<Json<Value>, ApiError> {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    let (place, folder) = place_for(&state, &actor, &issue).await?;
    let (url, chosen) = match &body.repository {
        RepositorySource::Url { url } => (checked_address(url)?, None),
        RepositorySource::Catalog { id } => {
            if id.is_empty() || id.chars().count() > MAX_REPOSITORY_KEY {
                return Err(ApiError::validation(
                    "repository.id is not one of a catalog",
                ));
            }
            let (url, by) = chosen_from_list(&state, &actor, &issue, id).await?;
            (url, Some(by))
        }
    };
    let git_ref = checked_ref(body.r#ref.as_deref())?;
    let key = body.request_key;
    if key.is_empty() || key.chars().count() > MAX_REPOSITORY_KEY {
        return Err(ApiError::validation(format!(
            "requestKey must have 1 to {MAX_REPOSITORY_KEY} characters"
        )));
    }
    let (store, company_id) = (&state.store, issue.company_id);
    if let Some(agent) = issue.assignee_agent_id
        && !is_trusted_with(store, &issue, agent).await?
    {
        return Err(ApiError::forbidden(NOT_TRUSTED));
    }
    let identity = url.to_lowercase();
    let relative_path = path_of(&identity);
    // In this order: a run can fetch it meanwhile.
    let there = store.repositories_in(company_id, place).await?;
    let before = there
        .into_iter()
        .find(|one| one.repository_identity == identity);
    let absent = is_absent(folder.as_deref(), &relative_path).await;
    let asked = AskedRepository {
        company_id,
        issue_id: issue.id,
        place,
        absent_since: before.filter(|_| absent).map(|one| one.updated_at),
        relative_path,
        identity,
        url,
        reference: git_ref,
        key,
        chosen,
    };
    let answer = store.ask_for_repository(&asked).await?;
    let repository = answer.repository();
    let mut details = json!({ "repositoryId": repository.id, "issueId": issue.id,
        "projectId": issue.project_id, "applies": NEXT_RUN });
    if let Some(by) = &repository.chosen_by_user_id {
        details["chosenByUserId"] = json!(by);
    }
    let action = match &answer {
        AnsweredRepository::Known(_) => None,
        AnsweredRepository::New(_) => Some("workspace.repository.requested"),
        AnsweredRepository::Chosen(_) => Some("workspace.repository.chosen"),
        AnsweredRepository::Corrected { repository, before } => {
            details["previousRef"] = json!(before);
            details["requestedRef"] = json!(repository.requested_ref);
            Some("workspace.repository.ref_corrected")
        }
    };
    if let Some(action) = action {
        note_change(&state, &actor, company_id, action, entity(place), &details).await;
    }
    Ok(Json(json!({
        "kind": "requires_next_admission",
        "applies": NEXT_RUN,
        "operationId": repository.id,
        "repository": repository,
        "reason": "immutable_admitted_workspace",
    })))
}

/// Take back the request for one that is not there. When it cannot be fetched
/// every run of the task is refused.
async fn withdraw_repository(
    State(state): State<AppState>,
    actor: Actor,
    Path((reference, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    let missing = || ApiError::not_found("Repository not found");
    let id = Uuid::parse_str(&id).map_err(|_| missing())?;
    let (place, folder) = place_for(&state, &actor, &issue).await?;
    let company_id = issue.company_id;
    let there = state.store.repositories_in(company_id, place).await?;
    let found = there.iter().find(|one| one.id == id).ok_or_else(missing)?;
    let absent = is_absent(folder.as_deref(), &found.relative_path).await;
    let gone = state
        .store
        .withdraw_repository(company_id, place, found, absent);
    let gone = gone.await?.ok_or_else(missing)?;
    let details = json!({ "repositoryId": id, "issueId": issue.id, "projectId": issue.project_id });
    let action = "workspace.repository.withdrawn";
    note_change(&state, &actor, company_id, action, entity(place), &details).await;
    Ok(Json(json!({ "repository": gone })))
}
