//! Choosing where a task is worked on (W2-41 T1; TS
//! `routes/task-workspaces.ts`).

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::get;
use paperclip_db::workspace_choice::{AnsweredSelection, AskedSelection, Selection};
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_execution_workspaces::shown;
use crate::routes_issues::{load_issue_by_ref, require_assignee_actor};
use crate::routes_mcp5::readable_workspace;
use crate::routes_privacy::note_change;
use crate::services::authorization::require_read_scope;
use crate::services::workspace_choice::check_choice;

const MAX_KEY: usize = 200;
/// When a choice takes effect.
const NEXT_RUN: &str = "next_normal_admission";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/issues/{id}/workspace", get(inspect).put(select))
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
    let told = |choice: Option<Value>| choice.filter(|_| seen);
    Ok(Json(json!({
        "issueId": issue.id,
        "bindingRevision": task.revision,
        "selection": told(task.selection),
        "pendingSelection": told(task.pending),
        "workspace": workspace,
        "repositories": [],
        "capabilities": { "prepareRepository": "unsupported", "selectWorkspace": NEXT_RUN },
        "fileLocations": {
            "taskFiles": "workspace",
            "personalInstructionsAndMemory": "AGENT_HOME",
            "providerHome": "runtime_managed",
        },
    })))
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
