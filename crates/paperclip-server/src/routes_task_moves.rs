//! What people do about a task that stands still (P49): decide on a review
//! nobody looks at, or have its agent try again.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use paperclip_db::Store;
use paperclip_db::task_moves::{Retried, WantedRetry};
use paperclip_domain::{Issue, IssueStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::routes_issue_summaries::tasks_going_on;
use crate::routes_issues::{
    CommentBody, board_user_id, check_ready_comment, file_comment, issue_value, load_issue,
    ready_comment,
};
use crate::routes_privacy::note_change;
use crate::services::agent_files::to_the_end;
use crate::services::{task_monitors, task_wakes};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/issues/{id}/stalled-review-decision", post(decide))
        .route("/api/issues/{id}/retry", post(retry))
}

/// A task that a person may move on.
async fn moved_by(state: &AppState, actor: &Actor, id: &str) -> Result<Issue, ApiError> {
    if !matches!(actor, Actor::Board { .. }) {
        return Err(ApiError::forbidden("Board access required"));
    }
    load_issue(state, actor, path_uuid(id)?).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Approve,
    RequestChanges,
    SendBack,
}

impl Decision {
    fn name(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::RequestChanges => "request_changes",
            Self::SendBack => "send_back",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionBody {
    action: Decision,
    note: Option<String>,
}

fn not_stalled() -> ApiError {
    ApiError::conflict("Issue is no longer a stalled review")
}

/// Whether nobody and nothing will end the review of this task.
async fn is_stalled(store: &Store, task: &Issue) -> Result<bool, ApiError> {
    if task.status != IssueStatus::InReview
        || task.assignee_user_id.is_some()
        || task.conversation_agent_id.is_some()
        || !tasks_going_on(store, task.company_id, &[task.id])
            .await?
            .is_empty()
    {
        return Ok(false);
    }
    let looked_after = store.tasks_looked_after(task.company_id).await?;
    Ok(!looked_after.contains(&task.id.to_string()))
}

/// `POST /api/issues/{id}/stalled-review-decision`.
async fn decide(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<DecisionBody>,
) -> Result<Json<Value>, ApiError> {
    let task = moved_by(&state, &actor, &id).await?;
    if body.action == Decision::RequestChanges && body.note.is_none() {
        return Err(ApiError::validation("Request changes requires a note"));
    }
    to_the_end(async move { end_review(&state, &actor, &task, body).await }).await
}

async fn end_review(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    body: DecisionBody,
) -> Result<Json<Value>, ApiError> {
    let store = &state.store;
    if !is_stalled(store, task).await? {
        return Err(not_stalled());
    }
    let note = match body.note {
        Some(note) => {
            let ready = ready_comment(state, actor, task, CommentBody::saying(note)).await?;
            check_ready_comment(state, task, &ready).await?;
            Some(ready)
        }
        None => None,
    };
    let to = match body.action {
        Decision::Approve => IssueStatus::Done,
        Decision::RequestChanges | Decision::SendBack => IssueStatus::Todo,
    };
    let after = store.end_review(task.company_id, task.id, to).await?;
    let after = after.ok_or_else(not_stalled)?;
    let details = json!({
        "identifier": after.identifier,
        "action": body.action.name(),
        "status": after.status,
        "hasNote": note.is_some(),
        "_previous": { "status": task.status },
    });
    let (company, entity) = (task.company_id, ("issue", task.id));
    let action = "issue.stalled_review_decided";
    note_change(state, actor, company, action, entity, &details).await;
    task_monitors::settle(state, &after).await;
    // Said first, so that the run that is woken knows it.
    let said = match note {
        Some(note) => Some(file_comment(state, actor, &after, note, false).await),
        None => None,
    };
    task_wakes::changed(state, actor, task, &after).await;
    let comment = said.transpose()?;
    let is_open = !after.status.is_terminal();
    let is_woken = is_open && !tasks_going_on(store, company, &[task.id]).await?.is_empty();
    Ok(Json(json!({
        "issue": issue_value(state, actor, &after).await?,
        "action": body.action.name(),
        "comment": comment,
        "wakeQueued": is_woken,
    })))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RetryAction {
    MoveForward,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetryBody {
    idempotency_key: Uuid,
    /// Has to be sent, as null when they saw no run.
    #[serde(deserialize_with = "Option::deserialize")]
    observed_run_id: Option<Uuid>,
    retry_action: Option<RetryAction>,
}

/// `POST /api/issues/{id}/retry`: go on from the last run of a task.
async fn retry(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<RetryBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let task = moved_by(&state, &actor, &id).await?;
    let person = board_user_id(&actor);
    if task.conversation_agent_id.is_some()
        && task.conversation_user_id.as_deref() != Some(person.as_str())
    {
        return Err(ApiError::forbidden(
            "Only the conversation owner can retry a chat run",
        ));
    }
    if let Some(agent) = task.assignee_agent_id
        && !task_wakes::may_speak_for(&state, &actor, &task, agent).await
    {
        return Err(ApiError::forbidden(
            "Only who takes part in a private task can have its agent try again",
        ));
    }
    to_the_end(async move { try_again(&state, &actor, &task, &person, &body).await }).await
}

async fn try_again(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    person: &str,
    body: &RetryBody,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let store = &state.store;
    if store.waits_for_tasks(task.company_id, task.id).await? {
        return Err(ApiError::conflict(
            "This task waits for others. Its agent goes on once they are done.",
        ));
    }
    let wanted = WantedRetry {
        company: task.company_id,
        task: task.id,
        person,
        key: body.idempotency_key,
        seen: body.observed_run_id,
        moves_on: body.retry_action == Some(RetryAction::MoveForward),
    };
    let not_done = |last: Option<Uuid>, is_stale: bool| {
        json!({
            "requestId": null,
            "accepted": false,
            "stale": is_stale,
            "observedRunId": last,
        })
    };
    Ok(match store.retry_task(&wanted).await? {
        Retried::TooLate(last) => (StatusCode::OK, Json(not_done(last, true))),
        Retried::MovedOn(last) => {
            let mut told = not_done(Some(last), false);
            told["alreadyMovedOn"] = json!(true);
            (StatusCode::OK, Json(told))
        }
        Retried::Asked {
            request,
            last,
            joined,
            again,
        } => {
            if !again {
                let details = json!({
                    "identifier": task.identifier,
                    "requestId": request,
                    "sourceRunId": last,
                    "attachedToExistingWork": joined,
                });
                let (action, entity) = ("issue.retry_requested", ("issue", task.id));
                note_change(state, actor, task.company_id, action, entity, &details).await;
            }
            let told = json!({
                "requestId": request,
                "accepted": true,
                "stale": false,
                "observedRunId": last,
            });
            (StatusCode::ACCEPTED, Json(told))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        async fn rules(&self, by: &Actor, task: Uuid, body: Value) -> Result<Value, ApiError> {
            let body = Json(serde_json::from_value(body).unwrap());
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            let told = decide(state, by.clone(), at, body).await;
            told.map(|Json(told)| told)
        }

        async fn presses(
            &self,
            by: &Actor,
            task: Uuid,
            (key, seen): (Uuid, Option<Uuid>),
        ) -> Result<(u16, Value), ApiError> {
            let body = json!({ "idempotencyKey": key, "observedRunId": seen });
            let body = Json(serde_json::from_value(body).unwrap());
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            let told = retry(state, by.clone(), at, body).await;
            told.map(|(status, Json(told))| (status.as_u16(), told))
        }

        /// A task of the agent, in review once its run ended. That run.
        async fn reviewed(&self) -> (Uuid, Uuid) {
            let given = json!({ "title": "Check", "assigneeAgentId": self.writer });
            let task = self.files_task(&self.ann, given).await;
            let Actor::Agent {
                run_id: Some(run), ..
            } = self.on(task).await
            else {
                unreachable!("it works in a run");
            };
            self.end_runs().await;
            self.run(
                "UPDATE issues SET status = 'in_review' WHERE id = ?",
                &[&task.to_string()],
            )
            .await;
            (task, run)
        }

        async fn stands(&self, task: Uuid) -> IssueStatus {
            self.state.store.get_issue(task).await.unwrap().status
        }
    }

    #[test]
    fn what_is_sent_is_read_strictly() {
        let key = Uuid::new_v4();
        for wrong in [
            json!({ "idempotencyKey": key }),
            json!({ "idempotencyKey": "x", "observedRunId": null }),
            json!({ "idempotencyKey": key, "observedRunId": null, "retryAction": "again" }),
            json!({ "idempotencyKey": key, "observedRunId": null, "more": 1 }),
        ] {
            assert!(
                serde_json::from_value::<RetryBody>(wrong.clone()).is_err(),
                "{wrong}"
            );
        }
        for wrong in [
            json!({}),
            json!({ "action": "x" }),
            json!({ "action": "approve", "x": 1 }),
        ] {
            assert!(
                serde_json::from_value::<DecisionBody>(wrong.clone()).is_err(),
                "{wrong}"
            );
        }
    }

    #[tokio::test]
    async fn people_decide_on_a_review_nobody_looks_at() {
        let w = World::new().await;
        let (task, _) = w.reviewed().await;
        let changes = json!({ "action": "request_changes", "note": "Shorter." });
        let bare = w.rules(&w.ann, task, json!({ "action": "request_changes" }));
        assert_eq!(status_of(bare.await), 422);
        let empty = w.rules(&w.ann, task, json!({ "action": "approve", "note": " " }));
        assert_eq!(status_of(empty.await), 422);
        let viewer = w.rules(&w.viewer(), task, changes.clone()).await;
        assert_eq!(status_of(viewer), 403);
        assert_eq!(w.stands(task).await, IssueStatus::InReview);

        let told = w.rules(&w.ann, task, changes.clone()).await.unwrap();
        assert_eq!(told["issue"]["status"], "todo", "{told}");
        assert_eq!(told["comment"]["body"], "Shorter.");
        assert_eq!(told["wakeQueued"], true);
        assert_eq!(w.awaits(task).await.len(), 1);
        let twice = w.rules(&w.ann, task, changes).await;
        assert_eq!(status_of(twice), 409);

        w.end_runs().await;
        let (task, _) = w.reviewed().await;
        let told = w.rules(&w.ben, task, json!({ "action": "approve" })).await;
        let told = told.unwrap();
        assert_eq!(told["issue"]["status"], "done");
        assert_eq!(told["comment"], Value::Null);
        assert_eq!(told["wakeQueued"], false);
        assert!(w.awaits(task).await.is_empty());
    }

    #[tokio::test]
    async fn a_review_that_somebody_looks_at_is_left_to_them() {
        let w = World::new().await;
        let approve = json!({ "action": "approve" });
        let (task, _) = w.reviewed().await;
        let id = task.to_string();
        let company = w.company.to_string();
        w.run(
            "INSERT INTO task_monitors (issue_id, company_id, status, next_check_at, \
             scheduled_by) VALUES (?, ?, 'scheduled', '2099-01-01T00:00:00Z', 'assignee')",
            &[&id, &company],
        )
        .await;
        let refused = w.rules(&w.ann, task, approve.clone()).await;
        assert_eq!(status_of(refused), 409);
        w.run("UPDATE task_monitors SET next_check_at = NULL", &[])
            .await;
        w.run(
            "UPDATE issues SET assignee_user_id = 'someone', assignee_agent_id = NULL \
             WHERE id = ?",
            &[&id],
        )
        .await;
        let refused = w.rules(&w.ann, task, approve.clone()).await;
        assert_eq!(status_of(refused), 409);
        w.run(
            "UPDATE issues SET assignee_user_id = NULL WHERE id = ?",
            &[&id],
        )
        .await;
        w.rules(&w.ann, task, approve).await.unwrap();
        assert_eq!(w.stands(task).await, IssueStatus::Done);
    }

    #[tokio::test]
    async fn a_retry_gives_one_run_however_often_it_is_sent() {
        let w = World::new().await;
        let store = &w.state.store;
        let (task, run) = w.reviewed().await;
        let (key, seen) = (Uuid::new_v4(), Some(run));
        let viewer = w.presses(&w.viewer(), task, (key, seen)).await;
        assert_eq!(status_of(viewer), 403);
        let (status, told) = w.presses(&w.ann, task, (key, None)).await.unwrap();
        assert_eq!((status, &told["stale"]), (200, &json!(true)));
        assert_eq!(told["observedRunId"], json!(run));
        assert!(w.awaits(task).await.is_empty());

        let (status, first) = w.presses(&w.ann, task, (key, seen)).await.unwrap();
        assert_eq!((status, &first["accepted"]), (202, &json!(true)));
        let (_, again) = w.presses(&w.ann, task, (key, seen)).await.unwrap();
        assert_eq!(again["requestId"], first["requestId"]);
        assert_eq!(w.awaits(task).await, ["task_retry"]);
        let other = w.presses(&w.ben, task, (key, seen)).await;
        assert_eq!(status_of(other), 409);

        // What waits already is joined.
        let sql = "SELECT id FROM heartbeat_runs WHERE retry_of_run_id = ?";
        let next: String = sqlx::query_scalar(sql)
            .bind(run.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap();
        let seen = Some(next.parse().unwrap());
        let (_, joined) = w
            .presses(&w.ben, task, (Uuid::new_v4(), seen))
            .await
            .unwrap();
        assert_eq!(joined["requestId"], first["requestId"]);
        assert_eq!(w.awaits(task).await.len(), 1);
    }

    #[tokio::test]
    async fn only_people_have_work_tried_again() {
        let w = World::new().await;
        let given = json!({ "title": "Check", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let by_agent = w.presses(&agent, task, (Uuid::new_v4(), None)).await;
        assert_eq!(status_of(by_agent), 403);
        let by_agent = w.rules(&agent, task, json!({ "action": "approve" })).await;
        assert_eq!(status_of(by_agent), 403);
    }
}
