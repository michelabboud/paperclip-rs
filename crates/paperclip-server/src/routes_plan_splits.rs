//! Making the tasks of a plan that somebody accepted, in one call (P48).

use std::collections::BTreeSet;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use paperclip_db::StoreError;
use paperclip_db::plan_splits::{PlanPart, PlanSplit, SplitRefused, WantedSplit};
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::routes_issues::{CreateIssueBody, MOST_CHILDREN, load_issue, ready_issue, save_issue};
use crate::routes_privacy::note_change;
use crate::services::agent_files::to_the_end;
use crate::services::authorization::{issue_creator, read_scope};
use crate::services::task_giving;

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/issues/{id}/accepted-plan-decompositions",
        get(list).post(split),
    )
}

/// One that was made, with only the tasks that whoever asks may see.
async fn shown(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    split: &PlanSplit,
) -> Result<(Value, Vec<Issue>), ApiError> {
    let scope = read_scope(actor);
    let scope = scope.ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let all: BTreeSet<Uuid> = split.children.iter().copied().collect();
    let store = &state.store;
    let readable = store.readable_issue_ids(company, &scope, &all).await?;
    let mut tasks = Vec::new();
    for id in split.children.iter().filter(|id| readable.contains(id)) {
        match store.get_issue(*id).await {
            Ok(task) => tasks.push(task),
            Err(StoreError::NotFound(_)) => {}
            Err(err) => return Err(err.into()),
        }
    }
    let mut value = split.shown.clone();
    let ids = tasks.iter().map(|task| task.id);
    value["childIssueIds"] = json!(ids.collect::<Vec<_>>());
    Ok((value, tasks))
}

/// `GET /api/issues/{id}/accepted-plan-decompositions`.
async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let task = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let mut all = Vec::new();
    let found = state.store.plan_splits_of(task.company_id, task.id).await?;
    for (split, number) in found {
        let (mut value, tasks) = shown(&state, &actor, task.company_id, &split).await?;
        value["acceptedPlanRevisionNumber"] = json!(number);
        let short = |task: &Issue| {
            json!({
                "id": task.id,
                "identifier": task.identifier,
                "title": task.title,
                "status": task.status,
                "priority": task.priority,
                "assigneeAgentId": task.assignee_agent_id,
                "assigneeUserId": task.assignee_user_id,
            })
        };
        value["childIssues"] = tasks.iter().map(short).collect();
        all.push(value);
    }
    Ok(Json(Value::Array(all)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SplitBody {
    accepted_plan_revision_id: String,
    children: Vec<Value>,
}

fn refused(why: SplitRefused) -> ApiError {
    match why {
        SplitRefused::NotItsPlan => ApiError::validation(
            "acceptedPlanRevisionId must belong to the source issue's plan document",
        ),
        SplitRefused::NotAccepted => {
            ApiError::validation("acceptedPlanRevisionId must have an accepted plan confirmation")
        }
        SplitRefused::OtherTasks => ApiError::conflict(
            "Accepted-plan decomposition already exists for this revision with a different child \
             set",
        ),
    }
}

/// `POST /api/issues/{id}/accepted-plan-decompositions`: make the tasks of an
/// accepted plan. The same call again makes what is missing and nothing twice.
async fn split(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<SplitBody>,
) -> Result<Json<Value>, ApiError> {
    let task = load_issue(&state, &actor, path_uuid(&id)?).await?;
    task_giving::may_change(&state, &actor, &task).await?;
    let revision = Uuid::parse_str(body.accepted_plan_revision_id.trim())
        .map_err(|_| ApiError::validation("acceptedPlanRevisionId must be a valid uuid"))?;
    if !(1..=MOST_CHILDREN).contains(&body.children.len()) {
        return Err(ApiError::validation(format!(
            "children must hold 1 to {MOST_CHILDREN} tasks"
        )));
    }
    let wanted = WantedSplit {
        company: task.company_id,
        task: task.id,
        revision,
        children: body.children,
    };
    to_the_end(async move { make(&state, &actor, &task, &wanted).await }).await
}

async fn make(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    wanted: &WantedSplit,
) -> Result<Json<Value>, ApiError> {
    let store = &state.store;
    let there = store.plan_split(wanted).await?.map_err(refused)?;
    let mut new = Vec::new();
    let made = there.as_ref().map_or(0, |there| there.children.len());
    let split = match there {
        Some(there) if there.is_done => there,
        _ => {
            // All of them are looked at before the first is made.
            let missing = &wanted.children[made.min(wanted.children.len())..];
            let open = store.open_children(task.company_id, task.id).await?;
            if open as usize + missing.len() > MOST_CHILDREN {
                return Err(ApiError::validation(format!(
                    "A task can have at most {MOST_CHILDREN} open tasks below it"
                )));
            }
            let mut ready = Vec::new();
            for (at, child) in missing.iter().enumerate() {
                let body = CreateIssueBody::deserialize(child).map_err(|err| {
                    ApiError::validation(format!("children[{}]: {err}", made + at))
                })?;
                ready.push(ready_issue(state, actor, task.company_id, Some(task.id), body).await?);
            }
            let by = issue_creator(actor);
            let begun = store.begin_plan_split(wanted, &by).await?;
            let mut split = begun.map_err(refused)?;
            for (at, ready) in (made..).zip(ready) {
                // Somebody else who asked for the same made it meanwhile.
                if split.children.len() > at {
                    continue;
                }
                let part = PlanPart {
                    split: split.id,
                    at,
                };
                let saved = save_issue(state, actor, ready.part_of(part)).await;
                let now = store.plan_split(wanted).await?.map_err(refused)?;
                split = now.ok_or_else(|| ApiError::conflict("The plan is gone"))?;
                match saved {
                    Ok(child) => new.push(child.id),
                    Err(_) if split.children.len() > at => {}
                    Err(why) => return Err(why),
                }
            }
            split
        }
    };
    let (value, _) = shown(state, actor, task.company_id, &split).await?;
    let ids = value["childIssueIds"].clone();
    if !new.is_empty() {
        let details = json!({
            "identifier": task.identifier,
            "acceptedPlanRevisionId": wanted.revision,
            "decompositionId": split.id,
            "status": value["status"],
            "requestedChildCount": wanted.children.len(),
            "childIssueIds": ids,
            "newlyCreatedChildIssueIds": new,
        });
        let action = "issue.accepted_plan_decomposition_updated";
        let entity = ("issue", task.id);
        note_change(state, actor, task.company_id, action, entity, &details).await;
    }
    Ok(Json(json!({
        "decomposition": value,
        "childIssueIds": ids,
        "newlyCreatedChildIssueIds": new,
    })))
}
