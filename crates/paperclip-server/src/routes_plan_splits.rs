//! Making the tasks of a plan that somebody accepted, in one call (P48).

use std::collections::BTreeSet;

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use paperclip_db::StoreError;
use paperclip_db::plan_splits::{PlanPart, PlanSplit, SplitRefused, WantedSplit};
use paperclip_domain::{HeartbeatRunStatus, Issue};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::routes_issues::{
    CreateIssueBody, MOST_CHILDREN, ReadyIssue, check_ready_issues, load_issue, ready_with_data,
    save_issue,
};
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

/// The same, with which of them it is.
fn cannot_make(at: usize, why: ApiError) -> ApiError {
    match why {
        ApiError::Validation(why) => ApiError::validation(format!("children[{at}]: {why}")),
        ApiError::Conflict(why) => ApiError::conflict(format!("children[{at}]: {why}")),
        ApiError::NotFound(why) => ApiError::not_found(format!("children[{at}]: {why}")),
        ApiError::Forbidden(why) => ApiError::forbidden(format!("children[{at}]: {why}")),
        ApiError::BadRequest(why) => ApiError::bad_request(format!("children[{at}]: {why}")),
        ApiError::Detailed {
            status,
            message,
            code,
            details,
        } => ApiError::Detailed {
            status,
            message: format!("children[{at}]: {message}"),
            code,
            details,
        },
        why => why,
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

/// The run of an agent makes no more once somebody stopped it.
async fn still_runs(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    let Actor::Agent {
        run_id: Some(run), ..
    } = actor
    else {
        return Ok(());
    };
    match state.store.get_run(*run).await?.status {
        HeartbeatRunStatus::Running => Ok(()),
        _ => Err(ApiError::conflict(
            "This run has ended. Ask again in another to have the rest of the tasks made.",
        )),
    }
}

/// Make the tasks of a plan that are missing, `from` that place on.
async fn make_rest(
    state: &AppState,
    actor: &Actor,
    wanted: &WantedSplit,
    (from, ready): (usize, Vec<ReadyIssue>),
    split: &mut PlanSplit,
    new: &mut Vec<Uuid>,
) -> Result<(), ApiError> {
    let fingerprint = wanted.fingerprint();
    for (at, ready) in (from..).zip(ready) {
        if split.fingerprint != fingerprint {
            return Err(refused(SplitRefused::OtherTasks));
        }
        // Somebody else who asked for the same made it meanwhile.
        if split.children.len() > at {
            continue;
        }
        still_runs(state, actor).await?;
        let part = PlanPart {
            split: split.id,
            fingerprint: fingerprint.clone(),
            at,
        };
        let saved = save_issue(state, actor, ready.part_of(part)).await;
        if let Ok(child) = &saved {
            new.push(child.id);
        }
        let now = state.store.plan_split(wanted).await?.map_err(refused)?;
        *split = now.ok_or_else(|| ApiError::conflict("The plan is gone"))?;
        if let Err(why) = saved
            && !(split.fingerprint == fingerprint && split.children.len() > at)
        {
            return Err(why);
        }
    }
    Ok(())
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
    let mut ended = Ok(());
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
                let one = ready_with_data(state, actor, task.company_id, Some(task.id), body).await;
                ready.push(one.map_err(|err| cannot_make(made + at, err))?);
            }
            let could = check_ready_issues(state, task.company_id, &ready).await?;
            could.map_err(|(at, err)| cannot_make(made + at, err))?;
            let by = issue_creator(actor);
            let begun = store.begin_plan_split(wanted, &by).await?;
            let mut split = begun.map_err(refused)?;
            ended = make_rest(state, actor, wanted, (made, ready), &mut split, &mut new).await;
            split
        }
    };
    if !new.is_empty() {
        let details = json!({
            "identifier": task.identifier,
            "acceptedPlanRevisionId": wanted.revision,
            "decompositionId": split.id,
            "status": split.shown["status"],
            "requestedChildCount": wanted.children.len(),
            "childIssueIds": split.children,
            "newlyCreatedChildIssueIds": new,
        });
        let action = "issue.accepted_plan_decomposition_updated";
        let entity = ("issue", task.id);
        note_change(state, actor, task.company_id, action, entity, &details).await;
    }
    ended?;
    let (value, _) = shown(state, actor, task.company_id, &split).await?;
    let ids = value["childIssueIds"].clone();
    Ok(Json(json!({
        "decomposition": value,
        "childIssueIds": ids,
        "newlyCreatedChildIssueIds": new,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        /// A plan on a task, for which somebody is asked. Its version and the
        /// question.
        async fn plan(&self, task: Uuid) -> (Uuid, Uuid) {
            let (revision, card) = (Uuid::new_v4(), Uuid::new_v4());
            let (company, task) = (self.company.to_string(), task.to_string());
            let (document, link) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
            let (version, at) = (revision.to_string(), "2026-01-01T00:00:00Z");
            self.run(
                "INSERT INTO documents (id, company_id, latest_body, latest_revision_id, \
                 created_at, updated_at) VALUES (?, ?, 'Two steps.', ?, ?, ?)",
                &[&document, &company, &version, at, at],
            )
            .await;
            self.run(
                "INSERT INTO document_revisions (id, company_id, document_id, revision_number, \
                 format, body, created_at) VALUES (?, ?, ?, 1, 'markdown', 'Two steps.', ?)",
                &[&version, &company, &document, at],
            )
            .await;
            self.run(
                "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'plan', ?, ?)",
                &[&link, &company, &task, &document, at, at],
            )
            .await;
            let target = json!({ "type": "issue_document", "key": "plan", "revisionId": revision });
            let asked = json!({ "version": 1, "prompt": "Shall I?", "target": target });
            self.run(
                "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, payload, \
                 created_at, updated_at) VALUES (?, ?, ?, 'request_confirmation', ?, ?, ?)",
                &[
                    &card.to_string(),
                    &company,
                    &task,
                    &asked.to_string(),
                    at,
                    at,
                ],
            )
            .await;
            (revision, card)
        }

        async fn accepts(&self, card: Uuid) {
            self.run(
                "UPDATE issue_thread_interactions SET status = 'accepted', \
                 resolved_at = '2026-01-02T00:00:00Z', \
                 result = '{\"version\":1,\"outcome\":\"accepted\"}' WHERE id = ?",
                &[&card.to_string()],
            )
            .await;
        }

        async fn splits(
            &self,
            by: &Actor,
            task: Uuid,
            plan: Uuid,
            children: &Value,
        ) -> Result<Value, ApiError> {
            let body = json!({ "acceptedPlanRevisionId": plan, "children": children });
            let body = Json(serde_json::from_value(body).unwrap());
            let state = State(self.state.clone());
            let answer = split(state, by.clone(), Path(task.to_string()), body).await;
            answer.map(|Json(told)| told)
        }
    }

    fn ids(told: &Value) -> Vec<Uuid> {
        let all = told.as_array().unwrap().iter();
        all.map(|id| id.as_str().unwrap().parse().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn an_accepted_plan_becomes_tasks_once() {
        let w = World::new().await;
        let store = &w.state.store;
        let given = json!({
            "title": "Release", "assigneeAgentId": w.writer, "projectId": w.project,
        });
        let task = w.files_task(&w.ann, given).await;
        let (plan, card) = w.plan(task).await;
        let agent = w.works_for_ann(task).await;
        let children = json!([
            {
                "title": "Build", "description": "Do it.", "assigneeAgentId": w.writer,
                "acceptanceCriteria": ["It works", " Fast "],
            },
            {
                "title": "Tell", "blockParentUntilDone": true,
                "kvLabels": { "kind": "note" },
            },
        ]);
        let refused = w.splits(&agent, task, plan, &children).await;
        assert_eq!(status_of(refused), 422);
        w.accepts(card).await;
        let other = w.splits(&agent, task, Uuid::new_v4(), &children).await;
        assert_eq!(status_of(other), 422);
        let many = json!(vec![json!({ "title": "x" }); 26]);
        for wrong in [
            json!([]),
            many,
            json!([{ "title": "Good" }, { "title": " " }]),
            json!([{ "title": "Good" }, { "title": 5 }]),
            json!([{ "title": "Good", "acceptanceCriteria": [""] }]),
            json!([{ "title": "Good", "resultSchemaRef": "nothing@1" }]),
        ] {
            let refused = w.splits(&agent, task, plan, &wrong).await;
            assert_eq!(status_of(refused), 422, "{wrong}");
        }
        assert_eq!(store.open_children(w.company, task).await.unwrap(), 0);

        let told = w.splits(&agent, task, plan, &children).await.unwrap();
        assert_eq!(told["decomposition"]["status"], "completed", "{told}");
        assert_eq!(told["decomposition"]["acceptedInteractionId"], json!(card));
        let made = ids(&told["childIssueIds"]);
        assert_eq!(ids(&told["newlyCreatedChildIssueIds"]), made);
        let first = store.get_issue(made[0]).await.unwrap();
        assert_eq!(
            first.description.as_deref(),
            Some("Do it.\n\n## Acceptance Criteria\n\n- It works\n- Fast")
        );
        assert_eq!(first.parent_id, Some(task));
        assert_eq!(first.project_id, Some(w.project));
        assert_eq!(w.awaits(made[0]).await, ["issue_assigned"]);
        let waits_for = store.blockers_of(w.company, task).await.unwrap();
        assert_eq!(waits_for, [made[1]]);
        let second = store.program_task(w.company, made[1]).await.unwrap();
        assert_eq!(json!(second.labels), json!({ "kind": "note" }));

        // Again, it makes nothing more, and only what is missing.
        let again = w.splits(&w.ann, task, plan, &children).await.unwrap();
        assert_eq!(ids(&again["childIssueIds"]), made);
        assert!(ids(&again["newlyCreatedChildIssueIds"]).is_empty());
        w.run(
            "UPDATE issue_plan_decompositions SET status = 'in_flight', child_issue_ids = ?",
            &[&json!([made[0]]).to_string()],
        )
        .await;
        let rest = w.splits(&w.ann, task, plan, &children).await.unwrap();
        let new = ids(&rest["newlyCreatedChildIssueIds"]);
        assert_eq!(ids(&rest["childIssueIds"]), [made[0], new[0]]);
        let others = json!([{ "title": "Else" }]);
        let refused = w.splits(&agent, task, plan, &others).await;
        assert_eq!(status_of(refused), 409);

        let listed = list(
            State(w.state.clone()),
            w.ben.clone(),
            Path(task.to_string()),
        );
        let Json(listed) = listed.await.unwrap();
        assert_eq!(listed[0]["acceptedPlanRevisionNumber"], 1);
        assert_eq!(listed[0]["requestedChildCount"], 2);
        assert_eq!(listed[0]["childIssues"][0]["title"], "Build");
    }

    #[tokio::test]
    async fn only_who_may_see_a_task_of_a_plan_is_told_of_it() {
        let w = World::new().await;
        let task = w.files_task(&w.ann, json!({ "title": "Release" })).await;
        let (plan, card) = w.plan(task).await;
        w.accepts(card).await;
        let children = json!([{ "title": "Secret", "visibility": "private" }, { "title": "Open" }]);
        let told = w.splits(&w.ann, task, plan, &children).await.unwrap();
        let made = ids(&told["childIssueIds"]);
        assert_eq!(made.len(), 2);
        let again = w.splits(&w.ben, task, plan, &children).await.unwrap();
        assert_eq!(ids(&again["childIssueIds"]), [made[1]]);

        // An agent that works for somebody else does not decide on it.
        let own = json!({ "title": "Own", "assigneeAgentId": w.writer });
        let own = w.files_task(&w.ben, own).await;
        let agent = w.on(own).await;
        let refused = w.splits(&agent, task, plan, &children).await;
        assert_eq!(status_of(refused), 403);
    }

    #[tokio::test]
    async fn what_cannot_be_saved_leaves_no_plan_half_done() {
        let w = World::new().await;
        let store = &w.state.store;
        let task = w.files_task(&w.ann, json!({ "title": "Release" })).await;
        let (plan, card) = w.plan(task).await;
        w.accepts(card).await;
        for second in [
            json!({ "title": "Aim", "goalId": Uuid::new_v4() }),
            json!({
                "title": "Turn", "blockedByIssueIds": [task], "blockParentUntilDone": true,
            }),
        ] {
            let children = json!([{ "title": "Good" }, second]);
            let refused = w.splits(&w.ann, task, plan, &children).await;
            let why = refused.unwrap_err().to_string();
            assert!(why.contains("children[1]"), "{why}");
        }
        assert_eq!(store.open_children(w.company, task).await.unwrap(), 0);

        // Others can follow what is made, but not take its place.
        let children = json!([{ "title": "Good" }, { "title": "Bad" }]);
        w.splits(&w.ann, task, plan, &children).await.unwrap();
        w.run(
            "UPDATE issue_plan_decompositions SET status = 'in_flight', \
             child_issue_ids = json_array(json_extract(child_issue_ids, '$[0]'))",
            &[],
        )
        .await;
        for other in [
            json!([{ "title": "Else" }, { "title": "Bad" }]),
            json!([{ "title": "Good" }]),
        ] {
            let refused = w.splits(&w.ann, task, plan, &other).await;
            assert_eq!(status_of(refused), 409, "{other}");
        }
        let better = json!([{ "title": "Good" }, { "title": "Better" }]);
        let told = w.splits(&w.ann, task, plan, &better).await.unwrap();
        assert_eq!(told["decomposition"]["status"], "completed");
        assert_eq!(ids(&told["newlyCreatedChildIssueIds"]).len(), 1);
    }

    #[tokio::test]
    async fn no_task_takes_the_place_of_one_of_others() {
        let w = World::new().await;
        let store = &w.state.store;
        let task = w.files_task(&w.ann, json!({ "title": "Release" })).await;
        let (plan, card) = w.plan(task).await;
        w.accepts(card).await;
        let wanted = |names: [&str; 2]| WantedSplit {
            company: w.company,
            task,
            revision: plan,
            children: names.map(|name| json!({ "title": name })).to_vec(),
        };
        let (first, second) = (wanted(["A", "B"]), wanted(["C", "D"]));
        let by = issue_creator(&w.ann);
        let begun = store.begin_plan_split(&first, &by).await.unwrap().unwrap();
        store.begin_plan_split(&second, &by).await.unwrap().unwrap();
        for (of, status) in [(&first, 409), (&second, 200)] {
            let body = CreateIssueBody::deserialize(&of.children[0]).unwrap();
            let ready = ready_with_data(&w.state, &w.ann, w.company, Some(task), body);
            let part = PlanPart {
                split: begun.id,
                fingerprint: of.fingerprint(),
                at: 0,
            };
            let ready = ready.await.unwrap().part_of(part);
            let saved = save_issue(&w.state, &w.ann, ready).await;
            assert_eq!(status_of(saved), status);
        }
        assert_eq!(store.open_children(w.company, task).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_stopped_run_makes_no_more_tasks() {
        let w = World::new().await;
        let given = json!({ "title": "Release", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let (plan, card) = w.plan(task).await;
        w.accepts(card).await;
        let agent = w.works_for_ann(task).await;
        w.end_runs().await;
        let children = json!([{ "title": "One" }]);
        let refused = w.splits(&agent, task, plan, &children).await;
        assert_eq!(status_of(refused), 409);
        let open = w.state.store.open_children(w.company, task).await;
        assert_eq!(open.unwrap(), 0);
        w.splits(&w.ann, task, plan, &children).await.unwrap();
    }
}
