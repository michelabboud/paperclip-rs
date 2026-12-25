//! How it stands with an agent at work, the sessions it goes on with, and the
//! log of a run (P17, P18; TS `routes/agents.ts`). Plan:
//! `docs/plans/parity/p17-p18-run-log-and-sessions.md`.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_domain::Agent;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::{fetch_agent, path_uuid, require_agent_manager};
use crate::routes_issues::board_user_id;
use crate::services::authorization::{require_read_scope, require_readable_run};
use crate::services::trust_preset::agent_has_standard_trust;

const LOG_PART: usize = 256_000;
const LOG_PART_MAX: usize = 1024 * 1024;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/agents/{id}/runtime-state", get(runtime_state))
        .route("/api/agents/{id}/task-sessions", get(task_sessions))
        .route(
            "/api/agents/{id}/runtime-state/reset-session",
            post(reset_session),
        )
        .route("/api/heartbeat-runs/{run_id}/log", get(run_log))
}

/// An agent for who manages the agents of its company.
async fn managed(state: &AppState, actor: &Actor, id: &str) -> Result<Agent, ApiError> {
    actor.require_board()?;
    let agent = fetch_agent(&state.store, path_uuid(id)?).await?;
    if !actor.can_access_company(agent.company_id) {
        return Err(ApiError::not_found("Agent not found"));
    }
    require_agent_manager(state, actor, agent.company_id).await?;
    Ok(agent)
}

async fn runtime_state(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Answer {
    let agent = managed(&state, &actor, &id).await?;
    let scope = require_read_scope(&actor)?;
    let shown = state
        .store
        .runtime_state(agent.company_id, agent.id, &scope);
    Ok(Json(shown.await?))
}

async fn task_sessions(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Answer {
    let agent = managed(&state, &actor, &id).await?;
    let scope = require_read_scope(&actor)?;
    let shown = state
        .store
        .task_sessions(agent.company_id, agent.id, &scope);
    Ok(Json(Value::Array(shown.await?)))
}

/// The next runs of the agent begin new sessions, on all tasks or on one.
async fn reset_session(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Bytes,
) -> Answer {
    let agent = managed(&state, &actor, &id).await?;
    let invalid = || ApiError::bad_request("taskKey must be a non-empty string");
    let said: Value = match body.is_empty() {
        true => Value::Null,
        false => serde_json::from_slice(&body).map_err(|_| invalid())?,
    };
    let task = match &said["taskKey"] {
        Value::Null => None,
        Value::String(task) if !task.trim().is_empty() => Some(task.trim()),
        _ => return Err(invalid()),
    };
    let (store, company) = (&state.store, agent.company_id);
    let (scope, person) = (require_read_scope(&actor)?, board_user_id(&actor));
    let cleared = store.reset_sessions(company, agent.id, task, &scope, &person);
    let cleared = cleared.await?;
    let mut shown = store.runtime_state(company, agent.id, &scope).await?;
    // As after a reset of all, also when that was of one task.
    for key in ["sessionId", "sessionDisplayId", "sessionParamsJson"] {
        shown[key] = Value::Null;
    }
    shown["clearedTaskSessions"] = json!(cleared);
    Ok(Json(shown))
}

/// The log of a run from a byte on, as lines of JSON.
async fn run_log(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let run_id = path_uuid(&run_id)?;
    let run = require_readable_run(&state.store, &actor, run_id).await?;
    if let Actor::Agent {
        agent_id, run_id, ..
    } = &actor
        && !agent_has_standard_trust(&state.store, run.company_id, *agent_id, *run_id).await?
    {
        return Err(ApiError::forbidden(
            "Run telemetry is outside this actor's authorization boundary",
        ));
    }
    let number = |key: &str| {
        let number: Option<f64> = query.get(key).and_then(|text| text.trim().parse().ok());
        number.filter(|number| number.is_finite())
    };
    let offset = number("offset").map_or(0, |offset| offset.max(0.0) as i64);
    let limit = number("limitBytes").map_or(LOG_PART, |limit| limit.max(0.0) as usize);
    let whole_line = query
        .get("alignStartToRecord")
        .is_some_and(|on| on == "true");
    let limit = limit.clamp(1, LOG_PART_MAX);
    let part = state.store.run_log(run_id, offset, limit, whole_line);
    let part = part.await?;
    let mut shown = json!({
        "runId": run_id, "store": "database", "logRef": run_id, "content": part.content,
    });
    if let Some(next) = part.next {
        shown["nextOffset"] = json!(next);
    }
    let headers = [(header::CACHE_CONTROL, "no-cache, no-store")];
    Ok((headers, Json(shown)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};
    use paperclip_db::task_sessions::EndedSession;
    use uuid::Uuid;

    impl World {
        async fn log_of(&self, by: &Actor, run: &str, said: &[(&str, &str)]) -> (u16, Value) {
            let said = said.iter().map(|(key, value)| (*key, *value));
            let said = said.map(|(key, value)| (key.to_owned(), value.to_owned()));
            let at = Path(run.to_owned());
            let state = State(self.state.clone());
            let answer = run_log(state, by.clone(), at, Query(said.collect())).await;
            let answer = match answer {
                Ok(answer) => answer,
                Err(err) => return (status_of(Err::<(), _>(err)), Value::Null),
            };
            let body = axum::body::to_bytes(answer.into_body(), 1 << 24).await;
            (200, serde_json::from_slice(&body.unwrap()).unwrap())
        }

        async fn spoke(&self, run: Uuid, words: &str) {
            let store = &self.state.store;
            let said = store.append_run_event(run, "log", Some("stdout"), None, Some(words), None);
            said.await.unwrap();
        }

        /// A run on a task that had a session.
        async fn had_session(&self, task: Uuid, session: &str) -> Uuid {
            let run = self.failed_run(self.writer, Some(task)).await;
            self.run(
                "UPDATE heartbeat_runs SET status = 'running', finished_at = NULL, \
                 started_at = '2099-01-01T00:00:00.000Z' WHERE id = ?",
                &[&run],
            )
            .await;
            let store = &self.state.store;
            let run = store.get_run(run.parse().unwrap()).await.unwrap();
            let ended = EndedSession {
                task,
                adapter: "claude_local",
                session,
                cwd: "/work",
                digest: "digest",
                resumed: None,
                error: None,
            };
            assert!(store.keep_session(&run, &ended).await.unwrap());
            run.id
        }

        async fn sessions_of(&self, by: &Actor) -> Vec<Value> {
            let at = Path(self.writer.to_string());
            let seen = task_sessions(State(self.state.clone()), by.clone(), at).await;
            seen.unwrap().0.as_array().unwrap().clone()
        }

        async fn forgets(&self, by: &Actor, body: Value) -> Answer {
            let at = Path(self.writer.to_string());
            let body = Bytes::from(body.to_string());
            reset_session(State(self.state.clone()), by.clone(), at, body).await
        }
    }

    #[tokio::test]
    async fn a_log_is_read_in_parts() {
        let w = World::new().await;
        let task = w.task("Work", "todo", &w.ann, true).await;
        let run = w.failed_run(w.writer, Some(task)).await;
        let id: Uuid = run.parse().unwrap();
        for words in ["one \"1\"\n", "zwei é\n", "three"] {
            w.spoke(id, words).await;
            let store = &w.state.store;
            let other = store.append_run_event(id, "usage", None, None, Some("no"), None);
            other.await.unwrap();
        }
        let (_, all) = w.log_of(&w.ann, &run, &[]).await;
        let whole = all["content"].as_str().unwrap().to_owned();
        assert!(all.get("nextOffset").is_none());
        let lines: Vec<Value> = whole
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let chunks: Vec<_> = lines.iter().map(|line| line["chunk"].clone()).collect();
        assert_eq!(chunks, ["one \"1\"\n", "zwei é\n", "three"]);
        assert_eq!(
            (&lines[2]["seq"], &lines[2]["stream"]),
            (&json!(5), &json!("stdout"))
        );
        let bytes = w.state.store.run_log_bytes(id).await.unwrap();
        assert_eq!(bytes, Some(whole.len() as i64));

        // Whatever the size of the parts, together they are the log. Also when
        // it was not counted as it was written.
        for _ in 0..2 {
            for limit in ["1", "7", "100", "1000"] {
                let (mut text, mut offset) = (String::new(), "0".to_owned());
                loop {
                    let said = [("offset", offset.as_str()), ("limitBytes", limit)];
                    let (_, part) = w.log_of(&w.ann, &run, &said).await;
                    text.push_str(part["content"].as_str().unwrap());
                    let Some(next) = part.get("nextOffset") else {
                        break;
                    };
                    offset = next.to_string();
                }
                assert_eq!(text, whole, "{limit}");
            }
            w.run("UPDATE heartbeat_run_events SET log_end = NULL", &[])
                .await;
            w.run("UPDATE heartbeat_runs SET log_bytes = NULL", &[])
                .await;
        }
        // The end of it, from the begin of a line.
        let near = (whole.len() - 3).to_string();
        let said = [("offset", near.as_str()), ("alignStartToRecord", "true")];
        let (_, end) = w.log_of(&w.ann, &run, &said).await;
        assert_eq!(
            end["content"],
            whole.lines().last().unwrap().to_owned() + "\n"
        );
        assert_eq!(end["nextOffset"], json!(whole.len()));
        let past = [("offset", "99999"), ("limitBytes", "x")];
        let (_, none) = w.log_of(&w.ann, &run, &past).await;
        assert_eq!(
            (&none["content"], none.get("nextOffset")),
            (&json!(""), None)
        );

        assert_eq!(w.log_of(&w.ben, &run, &[]).await.0, 404);
        assert_eq!(w.log_of(&Actor::None, &run, &[]).await.0, 401);
        assert_eq!(w.log_of(&w.ann, "x", &[]).await.0, 404);
    }

    #[tokio::test]
    async fn a_line_that_is_late_is_waited_for() {
        let w = World::new().await;
        let run = w.failed_run(w.writer, None).await;
        let id: Uuid = run.parse().unwrap();
        for words in ["one", "two", "three"] {
            w.spoke(id, words).await;
        }
        w.run(
            "DELETE FROM heartbeat_run_events WHERE message = 'two'",
            &[],
        )
        .await;
        let (_, seen) = w.log_of(&w.ann, &run, &[]).await;
        assert!(!seen["content"].as_str().unwrap().contains("three"));
        // One that never comes does not hold up the rest.
        w.run(
            "UPDATE heartbeat_run_events SET created_at = '2026-01-01T00:00:00.000Z'",
            &[],
        )
        .await;
        let (_, seen) = w.log_of(&w.ann, &run, &[]).await;
        let content = seen["content"].as_str().unwrap();
        assert!(content.contains("one") && content.contains("three"));
        let bytes = w.state.store.run_log_bytes(id).await.unwrap();
        assert_eq!(seen["nextOffset"], json!(bytes));
    }

    #[tokio::test]
    async fn sessions_are_shown_and_forgotten() {
        let w = World::new().await;
        let open = w.task("Open", "todo", &w.ann, false).await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin'",
            &[],
        )
        .await;
        w.had_session(open, "s-open").await;
        w.had_session(own, "s-own").await;
        let seen = w.sessions_of(&w.ann).await;
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["taskKey"], json!(own));
        assert_eq!(
            seen[0]["sessionParamsJson"],
            json!({ "sessionId": "s-own", "cwd": "/work" })
        );
        assert!(!json!(seen).to_string().contains("digest"));

        let at = || Path(w.writer.to_string());
        let state = || State(w.state.clone());
        let stands = runtime_state(state(), w.ann.clone(), at()).await.unwrap().0;
        assert_eq!(stands["sessionDisplayId"], "s-own");
        assert_eq!(stands["totalInputTokens"], 0);

        for body in [json!({ "taskKey": "" }), json!({ "taskKey": 1 })] {
            assert_eq!(status_of(w.forgets(&w.ann, body).await), 400);
        }
        let one = json!({ "taskKey": open.to_string().to_uppercase() });
        let done = w.forgets(&w.ann, one).await.unwrap().0;
        assert_eq!(done["clearedTaskSessions"], 1);
        assert_eq!(done["sessionId"], Value::Null);
        assert_eq!(w.sessions_of(&w.ann).await.len(), 1);
        let done = w.forgets(&w.ann, json!({})).await.unwrap().0;
        assert_eq!(done["clearedTaskSessions"], 1);

        assert_eq!(status_of(w.forgets(&w.viewer(), json!({})).await), 403);
        assert_eq!(status_of(w.forgets(&Actor::None, json!({})).await), 401);
    }

    #[tokio::test]
    async fn who_may_not_read_a_task_learns_nothing_of_its_session() {
        let w = World::new().await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        let run = w.had_session(own, "s-own").await.to_string();
        w.run(
            "UPDATE heartbeat_runs SET status = 'failed', error = 'Secret', \
             finished_at = '2026-12-25T00:00:00.000Z' WHERE id = ?",
            &[&run],
        )
        .await;
        let ben = &w.ben;
        w.run(
            "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
             principal_id, permission_key, created_at, updated_at) \
             VALUES ('g', ?, 'user', ?, 'agents:create', 'x', 'x')",
            &[&w.company.to_string(), &board_user_id(ben)],
        )
        .await;
        assert!(w.sessions_of(ben).await.is_empty());
        let at = Path(w.writer.to_string());
        let stands = runtime_state(State(w.state.clone()), ben.clone(), at).await;
        let stands = stands.unwrap().0;
        assert_eq!(stands["lastRunStatus"], "failed");
        for key in ["lastRunId", "lastError", "sessionId", "sessionParamsJson"] {
            assert_eq!(stands[key], Value::Null, "{key}");
        }
        let one = json!({ "taskKey": own });
        let done = w.forgets(ben, one).await.unwrap().0;
        assert_eq!(done["clearedTaskSessions"], 0);
        // All are forgotten, but how many is not told.
        let left = async || {
            let store = &w.state.store;
            let left = store.task_session(w.writer, own, "claude_local").await;
            left.unwrap().is_some()
        };
        assert!(left().await);
        let done = w.forgets(ben, json!({})).await.unwrap().0;
        assert_eq!(done["clearedTaskSessions"], 0);
        assert!(!left().await);
    }

    #[tokio::test]
    async fn what_a_session_read_is_forgotten_under_each_of_its_ids() {
        let w = World::new().await;
        let store = &w.state.store;
        let task = w.task("Work", "todo", &w.ann, false).await;
        let first = w.had_session(task, "s-1").await;
        // Has a new run go on with the last session, and gives what it is to keep.
        let goes_on = async |to: &'static str, from: &'static str| {
            let run = w.failed_run(w.writer, Some(task)).await;
            w.run(
                "UPDATE heartbeat_runs SET status = 'running', finished_at = NULL WHERE id = ?",
                &[&run],
            )
            .await;
            let run = store.get_run(run.parse().unwrap()).await.unwrap();
            let last = store.task_session(w.writer, task, "claude_local").await;
            let last = last.unwrap().unwrap();
            assert_eq!(last.session, from);
            assert!(store.resume_session(run.id, &last).await.unwrap());
            let ended = EndedSession {
                task,
                adapter: "claude_local",
                session: to,
                cwd: "/work",
                digest: "digest",
                resumed: Some(from),
                error: None,
            };
            (run, last, ended)
        };
        let (second, _, ended) = goes_on("s-2", "s-1").await;
        assert!(store.keep_session(&second, &ended).await.unwrap());
        // The last one still works when the content of the first is deleted.
        let (third, last, ended) = goes_on("s-3", "s-2").await;
        let scrub = async || {
            let at = "2026-12-25T00:00:00.000Z";
            let first = first.to_string();
            let done = store.finish_run_scrub(w.company, &first, at).await;
            done.unwrap()
        };
        assert!(scrub().await);
        let left = store.task_session(w.writer, task, "claude_local").await;
        assert!(left.unwrap().is_none());
        assert!(!store.resume_session(first, &last).await.unwrap());
        assert!(!store.keep_session(&third, &ended).await.unwrap());
        let left: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE \
             COALESCE(session_id_before, session_id_after, session_root) IS NOT NULL",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(left, 0);
        assert!(!scrub().await);
    }
}
