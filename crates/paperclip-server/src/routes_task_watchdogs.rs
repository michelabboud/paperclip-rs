//! Who watches a task (P51; TS `/issues/:id/watchdog` in `routes/issues.ts`).

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::routes_issues::load_issue;
use crate::services::agent_files::to_the_end;
use crate::services::task_watchdogs::{self, WatchdogBody};

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/issues/{id}/watchdog",
        get(show).put(put_one).delete(remove),
    )
}

async fn show(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let task = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let watchdog = state.store.task_watchdog(task.id).await?;
    Ok(Json(
        watchdog.map_or(Value::Null, |one| one.shown().clone()),
    ))
}

async fn put_one(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<WatchdogBody>,
) -> Result<Json<Value>, ApiError> {
    let task = load_issue(&state, &actor, path_uuid(&id)?).await?;
    actor.require_company(task.company_id)?;
    let place = (Some(task.id), task.project_id);
    let agent = Some(body.agent_id());
    let ready = task_watchdogs::ready(&state, &actor, task.company_id, place, body).await?;
    task_watchdogs::may_decide(&state, &actor, &task, agent).await?;
    to_the_end(async move {
        let set = task_watchdogs::set(&state, &actor, &task, &ready).await?;
        Ok(Json(set.shown().clone()))
    })
    .await
}

async fn remove(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let task = load_issue(&state, &actor, path_uuid(&id)?).await?;
    actor.require_company(task.company_id)?;
    task_watchdogs::may_decide(&state, &actor, &task, None).await?;
    to_the_end(async move {
        task_watchdogs::end(&state, &actor, &task).await?;
        Ok(Json(json!({ "ok": true })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use paperclip_domain::now;
    use time::Duration;
    use uuid::Uuid;

    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::task_unblocking::tests::blocked;

    impl World {
        async fn guards(&self, by: &Actor, task: Uuid, body: Value) -> Result<Value, ApiError> {
            let body = Json(serde_json::from_value(body).unwrap());
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            let set = put_one(state, by.clone(), at, body).await;
            set.map(|Json(set)| set)
        }

        async fn guard_of(&self, by: &Actor, task: Uuid) -> Value {
            let at = Path(task.to_string());
            let shown = show(State(self.state.clone()), by.clone(), at).await;
            shown.unwrap().0
        }

        /// How many agents are to look, a minute from now.
        async fn looks(&self) -> usize {
            let at = now() + Duration::MINUTE;
            task_watchdogs::look_at_all(&self.state, at).await.unwrap()
        }

        /// The run of the agent is over, and nothing is locked by it.
        async fn lets_go(&self) {
            self.end_runs().await;
            self.run(
                "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, \
                 execution_locked_at = NULL",
                &[],
            )
            .await;
        }

        /// A task of Ann with an open one below it, both quiet, and the agent
        /// that watches it.
        async fn watched(&self) -> (Uuid, Uuid) {
            let task = self.task("Build it", "in_progress", &self.ann, false).await;
            let part = json!({ "title": "A part", "parentId": task, "status": "todo" });
            let part = self.files_task(&self.ann, part).await;
            let body = json!({ "agentId": self.writer, "instructions": " Be kind. " });
            self.guards(&self.ann, task, body).await.unwrap();
            (task, part)
        }

        /// The agent at work for its watchdog of a task.
        async fn watches(&self, task: Uuid) -> (Uuid, Actor) {
            assert_eq!(self.looks().await, 1);
            let review = id_in(&self.guard_of(&self.ann, task).await["watchdogIssueId"]);
            (review, self.works_for_ann(review).await)
        }
    }

    #[tokio::test]
    async fn people_say_who_watches_a_task() {
        let w = World::new().await;
        let (task, _) = w.watched().await;
        let set = w.guard_of(&w.ben, task).await;
        assert_eq!(set["watchdogAgentId"], json!(w.writer));
        assert_eq!(set["instructions"], "Be kind.");
        assert_eq!(set["createdByUserId"], json!(board_user_id(&w.ann)));
        assert_eq!(set["triggerCount"], 0);
        let body = json!({ "agentId": w.writer });
        let viewer = w.guards(&w.viewer(), task, body.clone()).await;
        assert_eq!(status_of(viewer), 403);
        let nobody = json!({ "agentId": Uuid::new_v4() });
        assert_eq!(status_of(w.guards(&w.ann, task, nobody).await), 404);
        let long = json!({ "agentId": w.writer, "instructions": "x".repeat(10_001) });
        assert_eq!(status_of(w.guards(&w.ann, task, long).await), 422);
        let again = w.guards(&w.ben, task, body.clone()).await.unwrap();
        assert_eq!(again["id"], set["id"]);
        assert_eq!(again["instructions"], Value::Null);
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(status_of(w.guards(&w.ann, task, body).await), 409);

        let at = Path(task.to_string());
        let gone = remove(State(w.state.clone()), w.ann.clone(), at).await;
        assert_eq!(gone.unwrap().0, json!({ "ok": true }));
        assert_eq!(w.guard_of(&w.ann, task).await, Value::Null);
    }

    #[tokio::test]
    async fn what_is_sent_for_a_watchdog_is_read_strictly() {
        for wrong in [
            json!({}),
            json!({ "agentId": "x" }),
            json!({ "agentId": Uuid::new_v4(), "status": "active" }),
        ] {
            assert!(
                serde_json::from_value::<WatchdogBody>(wrong.clone()).is_err(),
                "{wrong}"
            );
        }
    }

    #[tokio::test]
    async fn a_watchdog_looks_once_at_what_stands_still() {
        let w = World::new().await;
        let (task, part) = w.watched().await;
        // The first run of a new task could still come.
        assert_eq!(
            task_watchdogs::look_at_all(&w.state, now()).await.unwrap(),
            0
        );
        let (review, _) = w.watches(task).await;
        let made = w.state.store.get_issue(review).await.unwrap();
        assert_eq!(made.parent_id, Some(task));
        assert_eq!(made.assignee_agent_id, Some(w.writer));
        let said = w.state.store.list_comments(review).await.unwrap();
        let name = w.state.store.get_issue(part).await.unwrap().identifier;
        let line = format!("- {}: todo", name.unwrap());
        assert!(said[0]["body"].as_str().unwrap().contains(&line));
        // It is at work.
        assert_eq!(w.looks().await, 0);
        w.lets_go().await;
        assert_eq!(w.looks().await, 0, "it has not said what it found");
        w.alters(&w.ann, review, json!({ "status": "done" })).await;
        assert_eq!(w.looks().await, 0);
        let set = w.guard_of(&w.ann, task).await;
        assert_eq!(
            set["lastReviewedFingerprint"],
            set["lastObservedFingerprint"]
        );
        assert!(set["lastCompletedAt"].is_string());

        // The same, in another way.
        w.alters(&w.ann, part, blocked()).await;
        assert_eq!(w.looks().await, 1);
        let set = w.guard_of(&w.ann, task).await;
        assert_eq!(id_in(&set["watchdogIssueId"]), review);
        assert_eq!(set["triggerCount"], 2);
        assert_eq!(w.awaits(review).await, ["task_watchdog_stopped_subtree"]);
    }

    #[tokio::test]
    async fn it_does_not_look_while_something_goes_on() {
        let w = World::new().await;
        let (task, part) = w.watched().await;
        let given = json!({ "assigneeAgentId": w.writer });
        w.alters(&w.ann, part, given).await;
        assert_eq!(w.looks().await, 0, "its agent is about to begin");
        w.end_runs().await;
        w.run("UPDATE agent_wakeup_requests SET status = 'completed'", &[])
            .await;
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(w.looks().await, 0, "it cannot look");
        w.run("UPDATE agents SET status = 'idle'", &[]).await;
        w.run(
            "UPDATE issues SET hidden_at = '2026-12-25T00:00:00.000Z' WHERE id = ?",
            &[&task.to_string()],
        )
        .await;
        assert_eq!(w.looks().await, 0, "the task is gone");
        w.run("UPDATE issues SET hidden_at = NULL", &[]).await;
        let claims = "UPDATE issues SET claim_token_hash = NULLIF(?, '') WHERE id = ?";
        w.run(claims, &["x", &part.to_string()]).await;
        assert_eq!(w.looks().await, 0, "a program works on it");
        w.run(claims, &["", &part.to_string()]).await;
        assert_eq!(w.looks().await, 1);
    }

    #[tokio::test]
    async fn a_watchdog_stays_with_what_it_watches() {
        let w = World::new().await;
        let (task, part) = w.watched().await;
        let other = w.task("Another", "todo", &w.ann, false).await;
        let (review, agent) = w.watches(task).await;
        let status = |status: &str| json!({ "status": status });
        let changes =
            async |task: Uuid, to: &str| status_of(w.tries(&agent, task, status(to)).await);
        assert_eq!(changes(other, "done").await, 403);
        let words = json!({ "body": "Hello" });
        let said = w.speaks(&agent, other, words.clone()).await;
        assert_eq!(status_of(said), 403);
        let config = json!({ "agentId": w.writer });
        for of in [task, part, other, review] {
            let set = w.guards(&agent, of, config.clone()).await;
            assert_eq!(status_of(set), 403);
        }
        let nested = w.guards(&w.ann, review, config).await;
        assert_eq!(status_of(nested), 422);

        // Nothing says what it would wait for.
        assert_eq!(changes(part, "blocked").await, 422);
        assert_eq!(changes(part, "cancelled").await, 200);
        // It is another standstill now, which it has not looked at.
        assert_eq!(changes(part, "todo").await, 409);
        w.alters(&w.ann, part, status("todo")).await;
        w.alters(&w.ann, part, status("cancelled")).await;
        assert_eq!(changes(task, "done").await, 409);
        let said = w.speaks(&agent, part, words).await;
        assert_eq!(status_of(said), 200);
        assert_eq!(changes(review, "done").await, 200);
    }

    #[tokio::test]
    async fn nobody_looks_for_a_person_who_left() {
        let w = World::new().await;
        let (task, _) = w.watched().await;
        w.run(
            "UPDATE company_memberships SET status = 'suspended' WHERE principal_id = ?",
            &[&board_user_id(&w.ann)],
        )
        .await;
        assert_eq!(w.looks().await, 0);
        // Ben has it look for him.
        let body = json!({ "agentId": w.writer });
        w.guards(&w.ben, task, body).await.unwrap();
        assert_eq!(w.looks().await, 1);
        let review = id_in(&w.guard_of(&w.ben, task).await["watchdogIssueId"]);
        let sql = "SELECT responsible_user_id FROM issues WHERE id = ?";
        let person: Option<String> = sqlx::query_scalar(sql)
            .bind(review.to_string())
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(person, Some(board_user_id(&w.ben)));
    }

    #[tokio::test]
    async fn every_address_of_a_task_holds_a_watchdog_to_what_it_watches() {
        use axum::http::Method;
        let w = World::new().await;
        let (task, part) = w.watched().await;
        let other = w.task("Another", "todo", &w.ann, false).await;
        let (review, agent) = w.watches(task).await;
        let Actor::Agent {
            run_id: Some(run), ..
        } = agent
        else {
            panic!("a run was expected");
        };
        let asks = async |task: Uuid, method: Method, what: &str| {
            let path = format!("/api/issues/{task}{what}");
            status_of(task_watchdogs::may_ask(&w.state, run, &method, &path).await)
        };
        for what in [
            "",
            "/checkout",
            "/release",
            "/monitor/check-now",
            "/interactions",
            "/interactions/x/accept",
            "/comments",
            "/documents/plan",
            "/not-made-yet",
        ] {
            assert_eq!(asks(other, Method::POST, what).await, 403, "{what}");
            assert_eq!(asks(Uuid::new_v4(), Method::POST, what).await, 403);
            assert_eq!(asks(part, Method::POST, what).await, 200, "{what}");
            assert_eq!(asks(review, Method::POST, what).await, 200, "{what}");
        }
        assert_eq!(asks(other, Method::GET, "").await, 200);
        let (company, writer) = (w.company, w.writer);
        for (path, expected) in [
            (format!("/api/agents/{writer}/wakeup"), 403),
            (format!("/api/agents/{writer}/heartbeat/invoke"), 403),
            ("/api/agents/me/secrets/KEY/value".to_owned(), 200),
            (format!("/api/routines/{task}/run"), 403),
            (format!("/api/companies/{company}/routines"), 403),
            (format!("/api/companies/{company}/issues"), 200),
        ] {
            let asked = task_watchdogs::may_ask(&w.state, run, &Method::POST, &path).await;
            assert_eq!(status_of(asked), expected, "{path}");
        }
        // Files and work products have addresses of their own.
        for (of, expected) in [(other, 403), (part, 200), (review, 200)] {
            let of = w.state.store.get_issue(of).await.unwrap();
            let may = crate::routes_work_products::write_gates(&w.state, &agent, &of).await;
            assert_eq!(status_of(may), expected);
        }
        // Once it is not as it was, only what is said can still be left there.
        w.alters(&w.ann, part, blocked()).await;
        assert_eq!(asks(part, Method::POST, "/checkout").await, 409);
        assert_eq!(asks(part, Method::PATCH, "").await, 409);
        assert_eq!(asks(part, Method::POST, "/comments").await, 200);
        let words = json!({ "body": "Go on", "resume": true });
        w.alters(&w.ann, part, json!({ "status": "done" })).await;
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &part.to_string()],
        )
        .await;
        let said = w.speaks(&agent, part, words).await;
        assert_eq!(status_of(said), 409);
        assert_eq!(asks(review, Method::PATCH, "").await, 200);
    }

    #[tokio::test]
    async fn a_review_that_only_says_something_is_over_too() {
        let w = World::new().await;
        let (task, part) = w.watched().await;
        let (review, _) = w.watches(task).await;
        w.run(
            "UPDATE issues SET status = 'in_review' WHERE id = ?",
            &[&review.to_string()],
        )
        .await;
        w.lets_go().await;
        for _ in 0..3 {
            assert_eq!(w.looks().await, 0);
        }
        let set = w.guard_of(&w.ann, task).await;
        assert_eq!(set["triggerCount"], 1);
        assert_eq!(
            set["lastReviewedFingerprint"],
            set["lastObservedFingerprint"]
        );
        w.alters(&w.ann, part, blocked()).await;
        assert_eq!(w.looks().await, 1);
    }

    #[tokio::test]
    async fn what_agents_file_does_not_keep_a_watchdog_from_looking() {
        let w = World::new().await;
        let (task, _) = w.watched().await;
        let (writer, entity, details) = (w.writer.to_string(), task.to_string(), json!({}));
        for _ in 0..24 {
            let filed = w.state.store.log_activity(
                w.company,
                "agent",
                &writer,
                "issue.task_watchdog_triggered",
                "issue",
                &entity,
                Some(w.writer),
                None,
                &details,
            );
            filed.await.unwrap();
        }
        assert_eq!(w.looks().await, 1);
    }

    #[tokio::test]
    async fn no_task_is_made_with_a_watchdog_that_could_not_look() {
        let w = World::new().await;
        let new = json!({
            "title": "Secret", "visibility": "private", "watchdog": { "agentId": w.writer },
        });
        let body = Json(serde_json::from_value(new).unwrap());
        let at = Path(w.company.to_string());
        let made =
            crate::routes_issues::create_issue(State(w.state.clone()), w.ann.clone(), at, body);
        assert_eq!(status_of(made.await), 409);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issues")
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn a_new_task_can_have_a_watchdog_from_the_start() {
        let w = World::new().await;
        let new = json!({ "title": "Build it", "watchdog": { "agentId": w.writer } });
        let task = w.files_task(&w.ann, new).await;
        let set = w.guard_of(&w.ann, task).await;
        assert_eq!(set["watchdogAgentId"], json!(w.writer));
    }
}
