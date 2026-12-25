//! The runs that work now, for the dashboard and for the page of a task
//! (P06; TS `routes/agents.ts`). Plan:
//! `docs/plans/parity/p05-p06-sidebar-counts-live-runs.md`.

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use paperclip_db::live_runs::SilenceDecision;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::routes_issues::{board_user_id, load_issue_by_ref};
use crate::services::authorization::{require_read_scope, require_readable_run};
use crate::services::live_runs::{active, execution, listed, locked, on_task};
use crate::services::standing_tasks::report;
use crate::services::trust_preset::agent_has_standard_trust;

const MOST_RUNS: i64 = 50;
/// Of the reason somebody gives.
const MOST_REASON: usize = 4000;
/// A run that may go on is not told of again for so long.
const CONTINUE_FOR: Duration = Duration::minutes(30);

/// Of `2026-12-25`.
const DAY_LENGTH: usize = 10;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/live-runs", get(of_company))
        .route(
            "/api/companies/{cid}/assigned-work-invariant",
            get(standing_still),
        )
        .route("/api/issues/{ref}/live-runs", get(of_task))
        .route("/api/issues/{ref}/active-run", get(active_of_task))
        .route("/api/issues/{ref}/execution", get(standing))
        .route(
            "/api/heartbeat-runs/{run_id}/watchdog-decisions",
            post(decide_silence),
        )
        .route(
            "/api/heartbeat-runs/{run_id}/runtime-requests/{request}/resolve",
            post(resolve_request),
        )
}

/// A number of runs as the app writes it. What is none or not above zero
/// counts as not said.
fn count(query: &HashMap<String, String>, key: &str, usual: i64) -> i64 {
    let said: Option<f64> = query.get(key).and_then(|text| text.trim().parse().ok());
    match said {
        Some(number) if number.is_finite() && number > 0.0 => (number as i64).min(MOST_RUNS),
        _ => usual,
    }
}

/// Without `minCount` only runs that wait or work. With `distinctTasks` the
/// last run of each task, for the cards of the dashboard.
async fn of_company(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company = Uuid::parse_str(&company).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    let store = &state.store;
    if let Actor::Agent {
        agent_id, run_id, ..
    } = &actor
        && !agent_has_standard_trust(store, company, *agent_id, *run_id).await?
    {
        return Err(ApiError::forbidden(
            "Run telemetry is outside this actor's authorization boundary",
        ));
    }
    let most = count(&query, "limit", MOST_RUNS);
    let least = count(&query, "minCount", 0).min(most);
    let ids = if query.get("distinctTasks").is_some_and(|on| on == "true") {
        store.card_run_ids(company, most as usize).await?
    } else {
        let mut ids = store.live_run_ids(company, most).await?;
        let missing = least - ids.len() as i64;
        if missing > 0 {
            ids.extend(store.past_run_ids(company, missing).await?);
        }
        ids
    };
    let mut runs = store.shown_runs(company, &ids).await?;
    state.drain.tell(&mut runs);
    let ids: BTreeSet<Uuid> = runs.iter().filter_map(|run| run.id.parse().ok()).collect();
    let scope = require_read_scope(&actor)?;
    let readable = store.readable_run_ids(company, &scope, &ids).await?;
    let now = paperclip_domain::now();
    let rows = runs.iter().map(|run| {
        let is_readable = run.id.parse().is_ok_and(|id: Uuid| readable.contains(&id));
        if is_readable {
            listed(run, now)
        } else {
            locked(run, now)
        }
    });
    Ok(Json(rows.collect()))
}

/// How many open tasks of agents nobody works on, of those the reader sees.
async fn standing_still(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
) -> Answer {
    actor.require_board()?;
    let company = Uuid::parse_str(&company).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    let scope = require_read_scope(&actor)?;
    let now = paperclip_domain::now();
    Ok(Json(report(&state, company, &scope, now).await?))
}

async fn of_task(State(state): State<AppState>, actor: Actor, Path(task): Path<String>) -> Answer {
    let task = load_issue_by_ref(&state, &actor, &task).await?;
    let store = &state.store;
    let ids = store.live_run_ids_of(task.company_id, task.id).await?;
    let mut runs = store.shown_runs(task.company_id, &ids).await?;
    state.drain.tell(&mut runs);
    let is_person = matches!(actor, Actor::Board { .. });
    let now = paperclip_domain::now();
    let rows = runs.iter().map(|run| on_task(run, now, is_person));
    Ok(Json(rows.collect()))
}

async fn active_of_task(
    State(state): State<AppState>,
    actor: Actor,
    Path(task): Path<String>,
) -> Answer {
    let task = load_issue_by_ref(&state, &actor, &task).await?;
    let store = &state.store;
    let ids = store.live_run_ids_of(task.company_id, task.id).await?;
    let mut runs = store.shown_runs(task.company_id, &ids).await?;
    state.drain.tell(&mut runs);
    let is_person = matches!(actor, Actor::Board { .. });
    let run = active(&task, &runs).map(|run| on_task(run, paperclip_domain::now(), is_person));
    Ok(Json(run.unwrap_or_default()))
}

/// How it stands with a task: with its run, and what somebody has to do first.
async fn standing(State(state): State<AppState>, actor: Actor, Path(task): Path<String>) -> Answer {
    let task = load_issue_by_ref(&state, &actor, &task).await?;
    let (store, company) = (&state.store, task.company_id);
    let id = store.telling_run_id(company, task.id, task.execution_run_id);
    let Some(id) = id.await? else {
        return Ok(Json(Value::Null));
    };
    let mut runs = store.shown_runs(company, &[id]).await?;
    state.drain.tell(&mut runs);
    let Some(run) = runs.first() else {
        return Ok(Json(Value::Null));
    };
    let recovery = store.get_active_recovery_action(company, task.id).await?;
    Ok(Json(json!({
        "runId": run.id,
        "agentId": run.agent,
        "recoveryAction": recovery,
        "execution": execution(run, paperclip_domain::now()),
    })))
}

/// Put off or dismiss that a run is silent, or let it go on.
async fn decide_silence(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let run = require_readable_run(&state.store, &actor, path_uuid(&run_id)?).await?;
    let decision = body["decision"].as_str().and_then(SilenceDecision::parse);
    let decision =
        decision.ok_or_else(|| ApiError::bad_request("Unsupported watchdog decision"))?;
    let now = paperclip_domain::now();
    // A day alone is meant as its begin, in UTC.
    let until = body["snoozedUntil"].as_str().map(|text| match text.len() {
        DAY_LENGTH => format!("{text}T00:00:00Z"),
        _ => text.to_owned(),
    });
    let until = until.and_then(|text| OffsetDateTime::parse(&text, &Rfc3339).ok());
    let until = until.and_then(|at| at.checked_to_offset(UtcOffset::UTC));
    let until = until.filter(|until| *until > now && until.year() <= 9999);
    let until =
        match decision {
            SilenceDecision::Snooze => Some(until.ok_or_else(|| {
                ApiError::bad_request("snoozedUntil must be a future ISO datetime")
            })?),
            SilenceDecision::Continue => Some(now + CONTINUE_FOR),
            SilenceDecision::Dismiss => None,
        };
    if body["evaluationIssueId"]
        .as_str()
        .is_some_and(|id| !id.is_empty())
    {
        // This server begins no tasks to look into silent runs.
        return Err(ApiError::not_found("Evaluation issue not found"));
    }
    if !matches!(actor, Actor::Board { .. }) {
        return Err(ApiError::forbidden(
            "Agent watchdog decisions require the target evaluation issue",
        ));
    }
    let reason = body["reason"].as_str();
    let reason = reason.map(|text| text.chars().take(MOST_REASON).collect::<String>());
    let by = board_user_id(&actor);
    let store = &state.store;
    let noted = store.decide_silence(&run, &by, decision, until, reason.as_deref());
    Ok(Json(noted.await?))
}

/// Runs here ask nothing while they work: they ask on their task, and it is
/// answered there. So there is never a request that is open.
async fn resolve_request(
    State(state): State<AppState>,
    actor: Actor,
    Path((run_id, _)): Path<(String, String)>,
) -> Answer {
    actor.require_board()?;
    require_readable_run(&state.store, &actor, path_uuid(&run_id)?).await?;
    Err(ApiError::conflict(
        "This runner session is no longer accepting runtime responses.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::services::task_drain::Drain;

    impl World {
        async fn runs_live(&self, by: &Actor, said: &[(&str, &str)]) -> Answer {
            let query = said.iter().map(|(key, value)| (*key, *value));
            let query = query.map(|(key, value)| (key.to_owned(), value.to_owned()));
            let state = State(self.state.clone());
            let company = Path(self.company.to_string());
            of_company(state, by.clone(), company, Query(query.collect())).await
        }

        async fn standing_of(&self, by: &Actor, task: Uuid) -> Value {
            let state = State(self.state.clone());
            let shown = standing(state, by.clone(), Path(task.to_string())).await;
            shown.unwrap().0
        }

        /// The states of the runs on the page of a task, and the active one.
        async fn on_page(&self, by: &Actor, task: Uuid) -> (Vec<Value>, Value) {
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            let rows = of_task(state, by.clone(), at).await.unwrap().0;
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            let one = active_of_task(state, by.clone(), at).await.unwrap().0;
            (rows.as_array().unwrap().clone(), one)
        }

        async fn turn(&self, run: &str, status: &'static str, at: &str) {
            self.run(
                "UPDATE heartbeat_runs SET status = ?, created_at = ?, started_at = ?, \
                 trigger_detail = 'why' WHERE id = ?",
                &[status, at, at, run],
            )
            .await;
        }
    }

    #[tokio::test]
    async fn that_a_run_is_silent_can_be_put_off() {
        let w = World::new().await;
        let task = w.task("Work", "in_progress", &w.ann, true).await;
        let run = w.failed_run(w.writer, Some(task)).await;
        w.turn(&run, "running", "2026-01-01T09:00:00.000Z").await;
        let decide = async |by: &Actor, body: Value| {
            let (state, at) = (State(w.state.clone()), Path(run.clone()));
            decide_silence(state, by.clone(), at, Json(body)).await
        };
        let level = async || {
            let (rows, _) = w.on_page(&w.ann, task).await;
            let silence = &rows[0]["outputSilence"];
            let is_put_off = silence["snoozedUntil"].is_string();
            (silence["level"].as_str().unwrap().to_owned(), is_put_off)
        };
        assert_eq!(level().await, ("critical".to_owned(), false));
        for body in [
            json!({}),
            json!({ "decision": "stop" }),
            json!({ "decision": "snooze" }),
            json!({ "decision": "snooze", "snoozedUntil": "2026-01-01T00:00:00Z" }),
        ] {
            assert_eq!(status_of(decide(&w.ann, body).await), 400);
        }
        let go_on = json!({ "decision": "continue", "reason": "It builds." });
        let noted = decide(&w.ann, go_on.clone()).await.unwrap().0;
        assert_eq!(noted["reason"], "It builds.");
        assert_eq!(level().await, ("snoozed".to_owned(), true));
        w.run(
            "UPDATE heartbeat_run_watchdog_decisions SET snoozed_until = \
             '2026-01-02T00:00:00.000Z'",
            &[],
        )
        .await;
        assert_eq!(level().await, ("critical".to_owned(), false));
        let later = json!({ "decision": "snooze", "snoozedUntil": "2099-01-01T00:00:00+02:00" });
        let noted = decide(&w.ann, later).await.unwrap().0;
        assert_eq!(noted["snoozedUntil"], "2098-12-31T22:00:00.000Z");
        assert_eq!(level().await.0, "snoozed");
        let day = json!({ "decision": "snooze", "snoozedUntil": "2099-01-01" });
        let noted = decide(&w.ann, day).await.unwrap().0;
        assert_eq!(noted["snoozedUntil"], "2099-01-01T00:00:00.000Z");
        let fine = json!({ "decision": "dismissed_false_positive", "evaluationIssueId": "" });
        assert!(decide(&w.ann, fine).await.is_ok());
        assert_eq!(level().await.0, "not_applicable");

        let evaluated = json!({ "decision": "continue", "evaluationIssueId": "x" });
        assert_eq!(status_of(decide(&w.ann, evaluated).await), 404);
        let resolve = async |by: &Actor| {
            let at = Path((run.clone(), "x".to_owned()));
            status_of(resolve_request(State(w.state.clone()), by.clone(), at).await)
        };
        assert_eq!(resolve(&w.ben).await, 404);
        assert_eq!(status_of(decide(&w.ben, go_on.clone()).await), 404);
        assert_eq!(status_of(decide(&Actor::None, go_on.clone()).await), 401);
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        };
        let open = w.task("Open", "in_progress", &w.ann, false).await;
        w.run(
            "UPDATE heartbeat_runs SET issue_id = ? WHERE id = ?",
            &[&open.to_string(), &run],
        )
        .await;
        assert_eq!(status_of(decide(&agent, go_on.clone()).await), 403);
        assert_eq!(status_of(decide(&w.viewer(), go_on).await), 403);
        assert_eq!(resolve(&agent).await, 403);
        assert_eq!(resolve(&w.ann).await, 409);
        // Those four that were taken, and none that was refused.
        for table in [
            "SELECT COUNT(*) FROM heartbeat_run_watchdog_decisions WHERE run_id = ?",
            "SELECT COUNT(*) FROM activity_log WHERE entity_type = 'heartbeat_run' \
             AND action LIKE '%watchdog%' AND entity_id = ?",
        ] {
            let noted: i64 = sqlx::query_scalar(table)
                .bind(run.clone())
                .fetch_one(w.state.store.pool())
                .await
                .unwrap();
            assert_eq!(noted, 4, "{table}");
        }
    }

    fn ids(answer: &Value) -> Vec<&str> {
        let rows = answer.as_array().unwrap().iter();
        rows.map(|row| row["id"].as_str().unwrap()).collect()
    }

    #[tokio::test]
    async fn runs_are_told_as_far_as_their_task_may_be_read() {
        let w = World::new().await;
        let open = w.task("Open", "in_progress", &w.ann, false).await;
        let closed = w.task("Closed", "in_progress", &w.ann, true).await;
        let past = w.failed_run(w.writer, Some(open)).await;
        let queued = w.failed_run(w.writer, Some(open)).await;
        let running = w.failed_run(w.writer, Some(closed)).await;
        w.turn(&past, "failed", "2026-12-25T09:00:00.000Z").await;
        w.turn(&queued, "queued", "2026-12-25T10:00:00.000Z").await;
        w.turn(&running, "running", "2026-12-25T08:00:00.000Z")
            .await;

        // Those at work come first, and past ones only when asked for.
        let seen = w.runs_live(&w.ann, &[]).await.unwrap().0;
        assert_eq!(ids(&seen), [&running, &queued]);
        assert_eq!(seen[0]["issueId"], json!(closed));
        assert_eq!(seen[0]["execution"]["phase"], "reconnecting");
        let two = [("minCount", "2")];
        assert_eq!(
            ids(&w.runs_live(&w.ann, &two).await.unwrap()),
            [&running, &queued]
        );
        let padded = [("minCount", "9"), ("limit", "x")];
        let seen = w.runs_live(&w.ann, &padded).await.unwrap().0;
        assert_eq!(ids(&seen), [&running, &queued, &past]);
        let few = [("minCount", "9"), ("limit", "1")];
        assert_eq!(ids(&w.runs_live(&w.ann, &few).await.unwrap()), [&running]);
        // One card for each task, by its last run.
        let cards = [("distinctTasks", "true")];
        let seen = w.runs_live(&w.ann, &cards).await.unwrap().0;
        assert_eq!(ids(&seen), [&queued, &running]);

        // Ben learns that something runs, but not on what.
        let seen = w.runs_live(&w.ben, &[]).await.unwrap().0;
        assert_eq!(ids(&seen), [&running, &queued]);
        assert_eq!(seen[0]["redacted"], true);
        assert_eq!(seen[0]["agentName"], "Summarizer");
        assert!(!seen[0].to_string().contains(&closed.to_string()));
        assert!(seen[0].get("triggerDetail").is_none());
        assert_eq!(seen[1]["issueId"], json!(open));

        // One without standard trust learns nothing.
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(status_of(w.runs_live(&agent, &[]).await), 200);
        w.distrust().await;
        assert_eq!(status_of(w.runs_live(&agent, &[]).await), 403);
        assert_eq!(status_of(w.runs_live(&Actor::None, &[]).await), 401);
    }

    #[tokio::test]
    async fn a_task_shows_its_runs_and_how_it_stands() {
        let w = World::new().await;
        let task = w.task("Work", "in_progress", &w.ann, true).await;
        let key = task.to_string();
        assert_eq!(w.standing_of(&w.ann, task).await, Value::Null);
        let old = w.failed_run(w.writer, Some(task)).await;
        let run = w.failed_run(w.writer, Some(task)).await;
        w.turn(&old, "succeeded", "2026-12-25T08:00:00.000Z").await;
        w.turn(&run, "queued", "2026-12-25T09:00:00.000Z").await;
        // It waits for the last one to let go.
        w.run(
            "UPDATE heartbeat_runs SET tree_executor_boot_id = 'x' WHERE id = ?",
            &[&old],
        )
        .await;
        w.run(
            "UPDATE issues SET execution_run_id = ? WHERE id = ?",
            &[&old, &key],
        )
        .await;
        let (rows, active) = w.on_page(&w.ann, task).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["execution"]["cause"], "previous_run_settling");
        assert_eq!(rows[0]["triggerDetail"], "why");
        assert_eq!(active, Value::Null);
        let not_begun = "UPDATE heartbeat_runs SET started_at = NULL WHERE id = ?";
        w.run(not_begun, &[&run]).await;
        w.state.drain.set(Some(Drain::new(None, false)));
        let (rows, _) = w.on_page(&w.ann, task).await;
        assert_eq!(rows[0]["execution"]["cause"], "task_drain");
        w.state.drain.set(None);
        // The one that holds the task tells how it stands.
        let shown = w.standing_of(&w.ann, task).await;
        assert_eq!(shown["runId"], json!(old));
        assert_eq!(shown["execution"]["phase"], "completed");
        let _ = w.question(task, "ask_user_questions", json!({})).await;
        let shown = w.standing_of(&w.ann, task).await;
        assert_eq!(shown["execution"]["phase"], "waiting_for_answer");

        w.run(
            "UPDATE issues SET execution_run_id = NULL, assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &key],
        )
        .await;
        w.turn(&run, "running", "2026-12-25T09:00:00.000Z").await;
        // A server that says it works on it, and what it said last.
        w.run(
            "UPDATE heartbeat_runs SET tree_executor_lease_until = 99999999999999 WHERE id = ?",
            &[&run],
        )
        .await;
        let id: Uuid = run.parse().unwrap();
        let store = &w.state.store;
        for (kind, stream) in [("log", Some("stdout")), ("usage", None)] {
            store
                .append_run_event(id, kind, stream, None, Some("hello"), None)
                .await
                .unwrap();
        }
        let (rows, active) = w.on_page(&w.ann, task).await;
        assert_eq!(rows[0]["execution"]["phase"], "working");
        assert_eq!(rows[0]["lastOutputSeq"], 1);
        assert_eq!(rows[0]["outputSilence"]["level"], "ok");
        assert_eq!(active["id"], json!(run));
        assert_eq!(active["execution"], rows[0]["execution"]);
        assert_eq!(w.standing_of(&w.ann, task).await["runId"], json!(run));

        // What has to be done first is told on its own task only.
        let other = w.task("Other", "todo", &w.ann, false).await;
        for (of, cause) in [(other, "elsewhere"), (task, "lost")] {
            w.run(
                "INSERT INTO issue_recovery_actions (id, company_id, source_issue_id, kind, \
                 cause, fingerprint, evidence, next_action, created_at, updated_at) \
                 VALUES (?, ?, ?, 'k', ?, 'f', json_object('runId', ?), 'Look', 'x', 'x')",
                &[
                    &Uuid::now_v7().to_string(),
                    &w.company.to_string(),
                    &of.to_string(),
                    cause,
                    &run,
                ],
            )
            .await;
            let shown = w.standing_of(&w.ann, task).await;
            let told = &shown["execution"]["cause"];
            assert_eq!(*told == "lost", cause == "lost", "{told}");
            // Nor in the list of runs, where both tasks are read at once.
            if cause == "elsewhere" {
                let queued = w.failed_run(w.writer, Some(other)).await;
                w.turn(&queued, "queued", "2026-12-25T09:30:00.000Z").await;
                let seen = w.runs_live(&w.ann, &[]).await.unwrap().0;
                let mut rows = seen.as_array().unwrap().iter();
                let row = rows.find(|row| row["id"] == json!(run)).unwrap();
                assert_eq!(row["execution"]["phase"], "working");
            }
            assert_ne!(*told, "elsewhere");
        }

        // Who may not read the task finds none.
        for by in [&w.ben, &w.viewer()] {
            let (state, at) = (State(w.state.clone()), Path(key.clone()));
            assert_eq!(status_of(of_task(state, by.clone(), at).await), 404);
            let (state, at) = (State(w.state.clone()), Path(key.clone()));
            assert_eq!(status_of(active_of_task(state, by.clone(), at).await), 404);
            let (state, at) = (State(w.state.clone()), Path(key.clone()));
            assert_eq!(status_of(standing(state, by.clone(), at).await), 404);
        }
    }

    #[tokio::test]
    async fn only_people_see_how_many_tasks_stand_still() {
        let w = World::new().await;
        let ask = async |by: Actor, company: String| {
            standing_still(State(w.state.clone()), by, Path(company)).await
        };
        let company = w.company.to_string();
        let shown = ask(w.ann.clone(), company.clone()).await.unwrap().0;
        assert_eq!(shown["openTasks"], 0);
        let helper = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(status_of(ask(helper, company.clone()).await), 403);
        assert_eq!(status_of(ask(Actor::None, company).await), 401);
        let other = ask(w.ann.clone(), Uuid::now_v7().to_string()).await;
        assert_eq!(status_of(other), 404);
    }
}
