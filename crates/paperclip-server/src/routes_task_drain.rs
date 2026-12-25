//! Hold back new work of agents on the whole server, and let it go on (P69; TS
//! `routes/instance-settings.ts`, `/instance/task-drain`). Plan:
//! `docs/plans/parity/p69-task-drain.md`.

use std::collections::HashMap;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_issues::board_user_id;
use crate::services::agent_files::to_the_end;
use crate::services::task_drain::Drain;

/// The longest that it lasts by itself, and the bounds for one that has an
/// owner, in milliseconds.
const LONGEST: u64 = 24 * 60 * 60 * 1000;
const OWNED: std::ops::RangeInclusive<u64> = 5_000..=300_000;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/instance/task-drain",
            get(status).post(start).delete(stop),
        )
        .route("/api/instance/task-drain/status", post(status_for_cloud))
}

async fn status(
    State(state): State<AppState>,
    actor: Actor,
    Query(asked): Query<HashMap<String, String>>,
) -> Answer {
    actor.require_board_org_access()?;
    for report in ["upgradeReadiness", "idleSleepSafety"] {
        if asked.get(report).is_some_and(|on| on == "1") {
            // They tell of the work of every company.
            actor.require_instance_admin()?;
            return Err(ApiError::detailed(
                StatusCode::NOT_IMPLEMENTED,
                "This server does not make this report. Wait until quiescent is true",
                "task_drain_report_unsupported",
                json!({ "report": report }),
            ));
        }
    }
    Ok(Json(state.drain.status()))
}

/// Only the cloud asks so, and this server knows no signature of it.
async fn status_for_cloud() -> Answer {
    Err(ApiError::forbidden(
        "Cloud body-bound read authority is required",
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Purpose {
    Idle,
}

fn not_null<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<Purpose>, D::Error> {
    Purpose::deserialize(from).map(Some)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Asked {
    #[serde(default, deserialize_with = "not_null")]
    purpose: Option<Purpose>,
    ttl_ms: Option<u64>,
}

impl Asked {
    fn check(&self) -> Result<(), ApiError> {
        if self.ttl_ms.is_some_and(|ms| ms == 0 || ms > LONGEST) {
            let told = format!("ttlMs has to be between 1 and {LONGEST}");
            return Err(ApiError::validation(told));
        }
        let is_bound = self.ttl_ms.is_some_and(|ms| OWNED.contains(&ms));
        if self.purpose.is_some() && !is_bound {
            let told = "Idle holds require ttlMs between 5000 and 300000";
            return Err(ApiError::validation(told));
        }
        Ok(())
    }
}

async fn start(State(state): State<AppState>, actor: Actor, body: Option<Json<Value>>) -> Answer {
    actor.require_instance_admin()?;
    let asked: Asked = body.map_or(Ok(Asked::default()), |Json(body)| parsed(body))?;
    asked.check()?;
    // Else it could be told in the feed and not be so.
    to_the_end(async move {
        let _turn = state.drain.turn.lock().await;
        let is_owned = asked.purpose.is_some();
        let before = state.drain.drain();
        if before.is_some_and(|before| before.owner.is_some() || is_owned) {
            return Err(ApiError::conflict("Another task drain is already active"));
        }
        let drain = Drain::new(asked.ttl_ms.map(Duration::from_millis), is_owned);
        let told = drain.told();
        let mut details = told.clone();
        if is_owned {
            details["purpose"] = json!("idle");
        }
        let (by, action) = (board_user_id(&actor), "instance.task_drain.started");
        let store = &state.store;
        store.log_in_all_companies(&by, action, &details).await?;
        state.drain.set(Some(drain));
        Ok(Json(told))
    })
    .await
}

async fn stop(
    State(state): State<AppState>,
    actor: Actor,
    Query(asked): Query<HashMap<String, String>>,
) -> Answer {
    actor.require_instance_admin()?;
    to_the_end(async move {
        let _turn = state.drain.turn.lock().await;
        let before = state.drain.drain();
        let owner = before.as_ref().and_then(|before| before.owner);
        if asked.get("ownerId").cloned() != owner.map(|owner| owner.to_string()) {
            return Err(ApiError::conflict("Task drain ownership changed"));
        }
        let told = json!({ "wasActive": before.is_some() });
        let (by, action) = (board_user_id(&actor), "instance.task_drain.stopped");
        let store = &state.store;
        store.log_in_all_companies(&by, action, &told).await?;
        // Who starts runs looks again in a moment.
        state.drain.set(None);
        Ok(Json(told))
    })
    .await
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::World;

    fn admin() -> Actor {
        Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn begin(w: &World, body: Value) -> Answer {
        start(State(w.state.clone()), admin(), Some(Json(body))).await
    }

    async fn end(w: &World, owner: Option<&Value>) -> Answer {
        let owner = owner.map(|owner| ("ownerId".to_owned(), owner.as_str().unwrap().to_owned()));
        let asked = Query(owner.into_iter().collect());
        stop(State(w.state.clone()), admin(), asked).await
    }

    fn code(answer: Answer) -> u16 {
        answer.map_or_else(|err| err.status().as_u16(), |_| 200)
    }

    #[tokio::test]
    async fn who_runs_the_server_holds_work_back_and_lets_it_go_on() {
        let w = World::new().await;
        let told = begin(&w, json!({ "ttlMs": null })).await.unwrap().0;
        assert!(told["startedAt"].is_string() && told["expiresAt"].is_null());
        assert_eq!(w.state.drain.status()["draining"], json!(true));
        // To say it again gives it another end.
        let told = begin(&w, json!({ "ttlMs": 60_000 })).await.unwrap().0;
        assert_eq!(w.state.drain.status()["expiresAt"], told["expiresAt"]);
        assert_eq!(end(&w, None).await.unwrap().0, json!({ "wasActive": true }));
        assert_eq!(
            end(&w, None).await.unwrap().0,
            json!({ "wasActive": false })
        );
        let filed: Vec<String> = sqlx::query_scalar(
            "SELECT action FROM activity_log WHERE entity_type = 'instance_settings' \
             AND entity_id = 'default' ORDER BY action",
        )
        .fetch_all(w.state.store.pool())
        .await
        .unwrap();
        let (started, stopped) = ("instance.task_drain.started", "instance.task_drain.stopped");
        assert_eq!(filed, [started, started, stopped, stopped]);
    }

    #[tokio::test]
    async fn only_its_owner_ends_an_idle_one() {
        let w = World::new().await;
        let idle = json!({ "purpose": "idle", "ttlMs": 60_000 });
        let told = begin(&w, idle.clone()).await.unwrap().0;
        assert_eq!(code(begin(&w, json!({})).await), 409);
        assert_eq!(code(begin(&w, idle.clone()).await), 409);
        assert_eq!(code(end(&w, None).await), 409);
        assert_eq!(code(end(&w, Some(&json!("else"))).await), 409);
        assert_eq!(code(end(&w, Some(&told["ownerId"])).await), 200);
        // It is not his any more.
        assert_eq!(code(end(&w, Some(&told["ownerId"])).await), 409);
        let _ = begin(&w, json!({})).await.unwrap();
        assert_eq!(code(begin(&w, idle).await), 409);
        for bad in [
            json!({ "ttlMs": 0 }),
            json!({ "ttlMs": LONGEST + 1 }),
            json!({ "purpose": "idle" }),
            json!({ "purpose": "idle", "ttlMs": 4_999 }),
            json!({ "purpose": "else" }),
            json!({ "purpose": null }),
            json!({ "until": 1 }),
        ] {
            assert_eq!(code(begin(&w, bad.clone()).await), 422, "{bad}");
        }
    }

    #[tokio::test]
    async fn members_see_it_and_do_not_change_it() {
        let w = World::new().await;
        let ann = w.limited_key(None, None).await;
        let at = "/api/instance/task-drain";
        let status = format!("{at}/status");
        for (method, path) in [("POST", at), ("DELETE", at), ("POST", &*status)] {
            let told = asks(&w, Some(&ann), (method, path), json!({})).await;
            assert_eq!(told.0, 403, "{method} {path}: {}", told.1);
        }
        let see = |query: &[(&str, &str)], actor: Actor| {
            let query = query
                .iter()
                .map(|(key, on)| (key.to_string(), on.to_string()));
            status_of(&w, actor, query.collect())
        };
        assert_eq!(code(see(&[], w.ann.clone()).await), 200);
        let report = [("upgradeReadiness", "1")];
        assert_eq!(code(see(&report, w.ann.clone()).await), 403);
        assert_eq!(code(see(&report, admin()).await), 501);
        assert_eq!(code(see(&[], Actor::None).await), 401);
    }

    async fn status_of(w: &World, actor: Actor, query: HashMap<String, String>) -> Answer {
        status(State(w.state.clone()), actor, Query(query)).await
    }
}
