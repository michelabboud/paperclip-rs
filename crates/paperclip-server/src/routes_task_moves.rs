//! What people do about a task that stands still (P49): decide on a review
//! nobody looks at, or have its agent try again.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use paperclip_db::task_moves::{Retried, WantedRetry};
use paperclip_domain::{Issue, IssueStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::routes_issues::{
    CommentBody, board_user_id, comment_refused, issue_value, load_issue, ready_comment,
    tell_of_comment,
};
use crate::routes_privacy::note_change;
use crate::services::agent_files::to_the_end;
use crate::services::{task_monitors, task_wakes};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/issues/{id}/scheduled-retry/retry-now",
            post(retry_now),
        )
        .route("/api/issues/{id}/stalled-review-decision", post(decide))
        .route("/api/issues/{id}/retry", post(retry))
}

/// A task that a person may move on.
pub(crate) async fn moved_by(state: &AppState, actor: &Actor, id: &str) -> Result<Issue, ApiError> {
    if !matches!(actor, Actor::Board { .. }) {
        return Err(ApiError::forbidden("Board access required"));
    }
    load_issue(state, actor, path_uuid(id)?).await
}

async fn may_have_it_done(state: &AppState, actor: &Actor, task: &Issue) -> Result<(), ApiError> {
    if let Some(agent) = task.assignee_agent_id
        && !task_wakes::may_speak_for(state, actor, task, agent).await
    {
        return Err(ApiError::forbidden(
            "Only who takes part in a private task can have its agent work on it",
        ));
    }
    Ok(())
}

pub(crate) async fn may_retry(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
) -> Result<(), ApiError> {
    if task.conversation_agent_id.is_some()
        && task.conversation_user_id.as_deref() != Some(board_user_id(actor).as_str())
    {
        return Err(ApiError::forbidden(
            "Only the conversation owner can retry a chat run",
        ));
    }
    may_have_it_done(state, actor, task).await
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
    // Its agent is to work on it again, which it does for them.
    if body.action != Decision::Approve {
        may_have_it_done(&state, &actor, &task).await?;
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
    let note = match body.note {
        Some(note) => Some(ready_comment(state, actor, task, CommentBody::saying(note)).await?),
        None => None,
    };
    let to = match body.action {
        Decision::Approve => IssueStatus::Done,
        Decision::RequestChanges | Decision::SendBack => IssueStatus::Todo,
    };
    let company = task.company_id;
    let said = note.as_ref().map(|note| note.of(task));
    let ended = store.end_review(company, task.id, to, said.as_ref()).await;
    let ended = ended.map_err(comment_refused)?;
    let (after, said) = ended.ok_or_else(not_stalled)?;
    let details = json!({
        "identifier": after.identifier,
        "action": body.action.name(),
        "status": after.status,
        "commentId": said,
        "_previous": { "status": task.status },
    });
    let entity = ("issue", task.id);
    let action = "issue.stalled_review_decided";
    note_change(state, actor, company, action, entity, &details).await;
    task_monitors::settle(state, &after).await;
    // Told first, so that the run that is woken knows it.
    let comment = match (said, note) {
        (Some(id), Some(note)) => {
            let bare = json!({ "id": id, "issueId": task.id, "body": note.text() });
            let told = tell_of_comment(state, actor, &after, (id, note), false).await;
            // It is decided and said by now.
            told.unwrap_or_else(|err| {
                tracing::warn!(%err, issue = %task.id, "a comment on a review is not told of");
                bare
            })
        }
        _ => Value::Null,
    };
    task_wakes::changed(state, actor, task, &after).await;
    let is_woken = match after.assignee_agent_id {
        Some(agent) if !after.status.is_terminal() => {
            store.is_run_awaited(company, agent, task.id).await?
                || store.is_worked_on(company, task.id, None).await?
        }
        _ => false,
    };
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
    may_retry(&state, &actor, &task).await?;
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
    let wanted = WantedRetry {
        company: task.company_id,
        task: task.id,
        person,
        key: body.idempotency_key,
        seen: body.observed_run_id,
        moves_on: body.retry_action == Some(RetryAction::MoveForward),
        answers: false,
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
        Retried::Waits => {
            return Err(ApiError::conflict(
                "This task waits for others. Its agent goes on once they are done.",
            ));
        }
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

/// `POST /api/issues/{id}/scheduled-retry/retry-now`: do not wait for the time
/// at which the server tries again by itself.
async fn retry_now(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let task = moved_by(&state, &actor, &id).await?;
    may_retry(&state, &actor, &task).await?;
    to_the_end(async move {
        let begun = state
            .store
            .begin_retry_now(task.company_id, task.id)
            .await?;
        let (outcome, message) = (begun.outcome, begun.message);
        let run = json!(begun.run);
        let details = json!({
            "identifier": task.identifier,
            "outcome": outcome,
            "message": message,
            "scheduledRetry": run,
        });
        let (action, entity) = ("issue.scheduled_retry_retry_now", ("issue", task.id));
        note_change(&state, &actor, task.company_id, action, entity, &details).await;
        Ok(Json(json!({
            "outcome": outcome,
            "message": message,
            "scheduledRetry": run,
        })))
    })
    .await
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
                "UPDATE issues SET status = 'in_review', checkout_run_id = NULL, \
                 execution_run_id = NULL, execution_locked_at = NULL WHERE id = ?",
                &[&task.to_string()],
            )
            .await;
            (task, run)
        }

        async fn status_of_task(&self, task: Uuid) -> IssueStatus {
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
        assert_eq!(w.status_of_task(task).await, IssueStatus::InReview);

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
        assert_eq!(w.status_of_task(task).await, IssueStatus::Done);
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
        // It can work on the task, though that is in review.
        w.on(task).await;
    }

    #[tokio::test]
    async fn a_run_that_works_is_not_doubled() {
        let w = World::new().await;
        let given = json!({ "title": "Check", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.on(task).await;
        let Actor::Agent {
            run_id: Some(works),
            ..
        } = agent
        else {
            unreachable!("it works in a run");
        };
        w.speaks(&w.ben, task, json!({ "body": "Wait" }))
            .await
            .unwrap();
        w.run(
            "UPDATE heartbeat_runs SET status = 'cancelled', \
             error_code = 'queued_comment_discarded' WHERE status = 'queued'",
            &[],
        )
        .await;
        let sql = "SELECT id FROM heartbeat_runs WHERE status = 'cancelled'";
        let gone: String = sqlx::query_scalar(sql)
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        let seen = (Uuid::new_v4(), Some(gone.parse().unwrap()));
        let (_, told) = w.presses(&w.ann, task, seen).await.unwrap();
        assert_eq!(told["stale"], true, "{told}");
        assert_eq!(told["observedRunId"], json!(works));
        let seen = (Uuid::new_v4(), Some(works));
        let (_, told) = w.presses(&w.ann, task, seen).await.unwrap();
        assert_eq!(told["accepted"], true);
        assert!(w.awaits(task).await.is_empty());
    }

    #[tokio::test]
    async fn a_retry_speaks_for_nobody_who_did_not_press() {
        let w = World::new().await;
        let (task, run) = w.reviewed().await;
        let ben = board_user_id(&w.ben);
        w.run("UPDATE heartbeat_runs SET responsible_user_id = ?", &[&ben])
            .await;
        let mut admin = w.ann.clone();
        if let Actor::Board {
            user_id,
            instance_admin,
            memberships,
            ..
        } = &mut admin
        {
            *user_id = Uuid::new_v4();
            *instance_admin = true;
            memberships.clear();
        }
        let press = w.presses(&admin, task, (Uuid::new_v4(), Some(run)));
        assert_eq!(press.await.unwrap().0, 202);
        w.on(task).await;
        let sql = "SELECT responsible_user_id FROM heartbeat_runs WHERE retry_of_run_id = ?";
        let person: Option<String> = sqlx::query_scalar(sql)
            .bind(run.to_string())
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_ne!(person, Some(ben));
    }

    #[tokio::test]
    async fn what_the_server_ended_goes_on_by_itself() {
        let w = World::new().await;
        let store = &w.state.store;
        let given = json!({ "title": "Check", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let end = async |on: &Actor| {
            let Actor::Agent {
                run_id: Some(run), ..
            } = on
            else {
                unreachable!("it works in a run");
            };
            let why = crate::services::run_retries::SHUTDOWN;
            store
                .settle_run_at_shutdown(*run, "ended", why)
                .await
                .unwrap();
        };
        end(&w.on(task).await).await;
        assert!(w.awaits(task).await.is_empty());
        let later = paperclip_domain::now() + time::Duration::seconds(1);
        assert_eq!(store.begin_due_retries(later).await.unwrap(), 1);
        assert_eq!(w.awaits(task).await, ["server_restart_retry"]);

        // The next waits a while, which one can end.
        end(&w.on(task).await).await;
        assert_eq!(store.begin_due_retries(later).await.unwrap(), 0);
        let now = async |by: &Actor| {
            let at = Path(task.to_string());
            let told = retry_now(State(w.state.clone()), by.clone(), at).await;
            told.map(|Json(told)| told["outcome"].clone())
        };
        assert_eq!(status_of(now(&w.viewer()).await), 403);
        assert_eq!(now(&w.ann).await.unwrap(), "promoted");
        assert_eq!(now(&w.ann).await.unwrap(), "already_promoted");

        // Whoever has the task no more does not go on with it.
        end(&w.on(task).await).await;
        w.run("UPDATE issues SET assignee_agent_id = NULL", &[])
            .await;
        assert_eq!(now(&w.ann).await.unwrap(), "gate_suppressed");
        assert_eq!(now(&w.ann).await.unwrap(), "no_scheduled_retry");
    }

    /// The run of an agent actor.
    fn run_of(on: &Actor) -> Uuid {
        let Actor::Agent {
            run_id: Some(run), ..
        } = on
        else {
            unreachable!("it works in a run");
        };
        *run
    }

    #[tokio::test]
    async fn a_run_is_not_tried_again_beside_another() {
        let w = World::new().await;
        let store = &w.state.store;
        let given = json!({ "title": "Check", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let first = run_of(&w.on(task).await);
        let why = crate::services::run_retries::SHUTDOWN;
        store
            .settle_run_at_shutdown(first, "ended", why)
            .await
            .unwrap();
        let sql = "SELECT id FROM heartbeat_runs WHERE status = 'scheduled_retry'";
        let waits: String = sqlx::query_scalar(sql)
            .fetch_one(store.pool())
            .await
            .unwrap();
        // Ben says something, and that run begins before Ann presses.
        w.speaks(&w.ben, task, json!({ "body": "Go on" }))
            .await
            .unwrap();
        let works = run_of(&w.on(task).await);
        let seen = (Uuid::new_v4(), Some(waits.parse().unwrap()));
        let (_, told) = w.presses(&w.ann, task, seen).await.unwrap();
        assert_eq!(told["stale"], true, "{told}");
        assert_eq!(told["observedRunId"], json!(works));
        assert!(w.awaits(task).await.is_empty());
    }

    #[tokio::test]
    async fn what_was_taken_back_leaves_the_retry() {
        let w = World::new().await;
        let store = &w.state.store;
        let given = json!({ "title": "Check", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let run = run_of(&w.on(task).await);
        w.speaks(&w.ben, task, json!({ "body": "Wait" }))
            .await
            .unwrap();
        w.run(
            "UPDATE heartbeat_runs SET status = 'cancelled' WHERE status = 'queued'",
            &[],
        )
        .await;
        let why = crate::services::run_retries::SHUTDOWN;
        store
            .settle_run_at_shutdown(run, "ended", why)
            .await
            .unwrap();
        let later = paperclip_domain::now() + time::Duration::seconds(1);
        assert_eq!(store.begin_due_retries(later).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_task_that_was_set_aside_or_waits_is_not_gone_on_with() {
        for (sql, code) in [
            ("UPDATE issues SET status = 'backlog'", "issue_set_aside"),
            (
                "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, \
                 created_at, updated_at) SELECT 'r', i.company_id, i.id, r.issue_id, 'blocks', \
                 i.created_at, i.created_at FROM issues i JOIN heartbeat_runs r \
                 ON r.status = 'scheduled_retry' WHERE i.title = 'Before'",
                "issue_dependencies_blocked",
            ),
        ] {
            let w = World::new().await;
            let store = &w.state.store;
            w.files_task(&w.ann, json!({ "title": "Before" })).await;
            let given = json!({ "title": "Check", "assigneeAgentId": w.writer });
            let task = w.files_task(&w.ann, given).await;
            let run = run_of(&w.on(task).await);
            let why = crate::services::run_retries::SHUTDOWN;
            store
                .settle_run_at_shutdown(run, "ended", why)
                .await
                .unwrap();
            w.run(sql, &[]).await;
            let later = paperclip_domain::now() + time::Duration::seconds(1);
            assert_eq!(store.begin_due_retries(later).await.unwrap(), 0, "{code}");
            let sql = "SELECT error_code FROM heartbeat_runs WHERE retry_of_run_id = ?";
            let found: Option<String> = sqlx::query_scalar(sql)
                .bind(run.to_string())
                .fetch_one(store.pool())
                .await
                .unwrap();
            assert_eq!(found.as_deref(), Some(code));
        }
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
