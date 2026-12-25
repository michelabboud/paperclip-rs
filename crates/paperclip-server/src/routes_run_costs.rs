//! Book again what a run cost, when that failed (P70; TS `routes/costs.ts`,
//! `/accounting/retry` and `/costs/retry-accounting`). Plan:
//! `docs/plans/parity/p70-booking-runs.md`.

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_privacy::log_change;
use crate::services::run_costs;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/companies/{cid}/accounting/retry", post(book_again))
        .route(
            "/api/companies/{cid}/costs/retry-accounting",
            post(book_again),
        )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Again {
    run_id: Uuid,
}

async fn book_again(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<Uuid>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    actor.require_company(company)?;
    let Again { run_id: run } = parsed(body)?;
    if !state.store.has_run(company, run).await? {
        return Err(ApiError::not_found("Accounting run not found"));
    }
    let (action, entity) = ("accounting.retry_requested", ("heartbeat_run", run));
    log_change(&state, &actor, company, action, entity, &json!({})).await?;
    let is_booked = run_costs::book(&state.store, run).await?;
    Ok(Json(json!({ "accounted": is_booked })))
}

#[cfg(test)]
mod tests {
    use sqlx::Row;

    use super::*;
    use crate::routes_issues::create_cost_event;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::World;

    impl World {
        /// A run that is over and told what it used.
        async fn used(&self, task: Option<Uuid>, usage: &Value) -> Uuid {
            let run = self.failed_run(self.writer, task).await.parse().unwrap();
            self.state.store.keep_usage(run, usage).await.unwrap();
            run
        }

        async fn books(&self, run: Uuid) -> bool {
            run_costs::book(&self.state.store, run).await.unwrap()
        }

        /// Of each cost of a run: money, tokens, how it is paid, task, project.
        async fn costs(
            &self,
            run: Uuid,
        ) -> Vec<(i64, i64, String, Option<String>, Option<String>)> {
            let sql = "SELECT amount_sub_cents, input_tokens, billing_type, issue_id, project_id \
                 FROM cost_events WHERE heartbeat_run_id = ? ORDER BY idempotency_key";
            let rows = sqlx::query(sql).bind(run.to_string());
            let rows = rows.fetch_all(self.state.store.pool()).await.unwrap();
            let read = |row: &sqlx::any::AnyRow| {
                (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4))
            };
            rows.iter().map(read).collect()
        }

        async fn number(&self, sql: &'static str) -> i64 {
            let pool = self.state.store.pool();
            sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
        }
    }

    const SPENT: &str = "SELECT spent_sub_cents FROM companies";

    #[tokio::test]
    async fn a_run_is_booked_once_and_in_one_step() {
        let w = World::new().await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let usage = json!({
            "provider": "anthropic", "biller": "anthropic", "billingType": "metered_api",
            "model": "m", "inputTokens": 7, "outputTokens": 2, "costUsd": 0.5,
            "ledgerScope": { "issueId": task, "projectId": w.project },
        });
        let run = w.used(Some(task), &usage).await;
        let health = w.state.store.accounting_health(w.company).await.unwrap();
        assert_eq!(health["pendingRunCount"], 1);
        assert!(w.books(run).await);
        assert!(!w.books(run).await);
        let (task, project) = (Some(task.to_string()), Some(w.project.to_string()));
        let how = "metered_api".to_owned();
        assert_eq!(w.costs(run).await, [(500_000_000, 7, how, task, project)]);
        assert_eq!(w.number(SPENT).await, 500_000_000);
        // Those who look the books through find nothing wrong.
        let store = &w.state.store;
        assert_eq!(
            store.accounting_health(w.company).await.unwrap()["pendingRunCount"],
            0
        );
        let found = store.inspect_accounting(w.company).await.unwrap();
        assert_eq!(found["findings"], json!([]));
        // What comes later does not change it.
        store
            .keep_usage(run, &json!({ "costUsd": 9 }))
            .await
            .unwrap();
        assert!(!w.books(run).await);
    }

    #[tokio::test]
    async fn two_who_book_a_run_book_it_once() {
        let w = World::new().await;
        let usage = json!({ "costUsd": 1, "billingType": "metered_api" });
        let run = w.used(None, &usage).await;
        let (one, two) = tokio::join!(w.books(run), w.books(run));
        assert_ne!(one, two);
        assert_eq!(w.costs(run).await.len(), 1);
        assert_eq!(w.number(SPENT).await, 1_000_000_000);
    }

    #[tokio::test]
    async fn a_run_that_somebody_else_ended_is_booked() {
        let w = World::new().await;
        let run = w.failed_run(w.writer, None).await.parse().unwrap();
        w.run("UPDATE heartbeat_runs SET status = 'cancelled'", &[])
            .await;
        let usage = json!({ "costUsd": 1, "billingType": "metered_api" });
        run_costs::keep_and_book(&w.state.store, run, &usage).await;
        assert_eq!(w.costs(run).await.len(), 1);
        run_costs::keep_and_book(&w.state.store, run, &usage).await;
        assert_eq!(w.number(SPENT).await, 1_000_000_000);
    }

    #[tokio::test]
    async fn what_was_left_is_booked_by_itself() {
        let w = World::new().await;
        let run = w.used(None, &json!({ "costUsd": 1 })).await;
        let stop = tokio_util::sync::CancellationToken::new();
        let watch = tokio::spawn(run_costs::watch(w.state.store.clone(), stop.clone()));
        let booked = async {
            while w.costs(run).await.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let limit = std::time::Duration::from_secs(20);
        tokio::time::timeout(limit, booked).await.unwrap();
        stop.cancel();
        watch.await.unwrap();
    }

    #[tokio::test]
    async fn only_who_may_write_in_the_company_books_again() {
        let w = World::new().await;
        let run = w.used(None, &json!({ "costUsd": 1 })).await;
        let again = |actor: Actor, company: Uuid| {
            let state = State(w.state.clone());
            let body = Json(json!({ "runId": run }));
            book_again(state, actor, Path(company), body)
        };
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: "unknown".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        for actor in [w.viewer(), agent] {
            let refused = again(actor, w.company).await.unwrap_err();
            assert_eq!(refused.status(), 403);
        }
        // Of another company it is not known, though the run is there.
        let other = w.state.store.create_company("Other", "OTH").await.unwrap();
        assert!(!w.state.store.has_run(other.id, run).await.unwrap());
        assert!(again(w.ann.clone(), other.id).await.is_err());
        assert!(w.costs(run).await.is_empty());
    }

    #[tokio::test]
    async fn nobody_takes_the_key_of_a_run() {
        let w = World::new().await;
        let ann = w.limited_key(None, None).await;
        let run = w.used(None, &json!({ "costUsd": 1 })).await;
        let at = format!("/api/companies/{}/cost-events", w.company);
        for key in [format!("heartbeat:{run}:final"), format!("run:{run}")] {
            let cost = json!({ "amountCents": 1, "idempotencyKey": key });
            assert_eq!(asks(&w, Some(&ann), ("POST", &at), cost).await.0, 422);
        }
        let many = json!({ "amountCents": 1, "inputTokens": i64::MAX });
        assert_eq!(asks(&w, Some(&ann), ("POST", &at), many).await.0, 422);
        assert!(w.books(run).await);
        assert_eq!(w.costs(run).await.len(), 1);
    }

    #[tokio::test]
    async fn an_agent_records_costs_for_its_own_work_only() {
        let w = World::new().await;
        let (own, given, other) = (
            w.task("Own", "in_progress", &w.ann, false).await,
            w.task("Given", "todo", &w.ann, false).await,
            w.task("Other", "todo", &w.ann, false).await,
        );
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &given.to_string()],
        )
        .await;
        let run = w.failed_run(w.writer, Some(own)).await;
        let works = |run: Option<&str>| Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: "unknown".to_owned(),
            run_id: run.map(|run| run.parse().unwrap()),
            relayed_human_user_id: None,
        };
        let (in_run, without) = (works(Some(&run)), works(None));
        let (project, elsewhere) = (w.project, Uuid::now_v7());
        for (actor, place, status) in [
            (&in_run, json!({}), 201),
            (&in_run, json!({ "issueId": own }), 201),
            (
                &in_run,
                json!({ "issueId": own, "projectId": project }),
                201,
            ),
            (&in_run, json!({ "projectId": project }), 201),
            (&in_run, json!({ "issueId": given }), 201),
            (&in_run, json!({ "issueId": other }), 403),
            (&in_run, json!({ "issueId": elsewhere }), 403),
            (
                &in_run,
                json!({ "issueId": own, "projectId": elsewhere }),
                403,
            ),
            (&in_run, json!({ "projectId": elsewhere }), 403),
            (&without, json!({}), 201),
            (
                &without,
                json!({ "issueId": given, "projectId": project }),
                201,
            ),
            (&without, json!({ "issueId": own }), 403),
            (&without, json!({ "projectId": project }), 403),
            (
                &w.ann,
                json!({ "agentId": w.writer, "issueId": other, "projectId": project }),
                201,
            ),
        ] {
            let mut cost = place.clone();
            cost["amountCents"] = json!(1);
            let (state, at) = (State(w.state.clone()), Path(w.company.to_string()));
            let body = Json(serde_json::from_value(cost).unwrap());
            let done = create_cost_event(state, actor.clone(), at, body).await;
            let got = done.map_or_else(|refused| refused.status(), |done| done.status());
            assert_eq!(got, status, "{place}");
        }
    }

    #[tokio::test]
    async fn a_plan_costs_nothing_and_what_is_gone_takes_no_cost_with_it() {
        let w = World::new().await;
        let gone = Uuid::new_v4();
        let usage = json!({
            "billingType": "subscription_included", "costUsd": 3, "inputTokens": 5,
            "ledgerScope": { "issueId": gone, "projectId": gone },
        });
        let run = w.used(None, &usage).await;
        assert!(w.books(run).await);
        let how = "subscription_included".to_owned();
        assert_eq!(w.costs(run).await, [(0, 5, how, None, None)]);
        assert_eq!(w.number(SPENT).await, 0);
        let found = w.state.store.inspect_accounting(w.company).await.unwrap();
        assert_eq!(found["findings"], json!([]));
    }

    #[tokio::test]
    async fn what_failed_is_kept_and_booked_when_somebody_asks() {
        let w = World::new().await;
        let ann = w.limited_key(None, None).await;
        let run = w
            .used(None, &json!({ "costUsd": 1, "billingType": "metered_api" }))
            .await;
        w.run("UPDATE heartbeat_runs SET usage_json = '{'", &[])
            .await;
        let at = format!("/api/companies/{}/accounting/retry", w.company);
        let body = json!({ "runId": run });
        let failed = asks(&w, Some(&ann), ("POST", &at), body.clone()).await;
        assert_eq!(failed.0, 500, "{}", failed.1);
        let health = w.state.store.accounting_health(w.company).await.unwrap();
        assert_eq!(health["items"][0]["attempts"], 1);
        assert!(health["items"][0]["lastError"].is_string());
        // The server does not try it all the time.
        let store = &w.state.store;
        let now = paperclip_domain::now();
        assert!(store.runs_to_book(now).await.unwrap().is_empty());
        let later = now + time::Duration::minutes(2);
        assert_eq!(store.runs_to_book(later).await.unwrap(), [run]);
        w.run(
            "UPDATE heartbeat_runs SET usage_json = '{\"costUsd\":1}'",
            &[],
        )
        .await;
        let at = format!("/api/companies/{}/costs/retry-accounting", w.company);
        let booked = asks(&w, Some(&ann), ("POST", &at), body.clone()).await;
        assert_eq!((booked.0, &booked.1["accounted"]), (200, &json!(true)));
        let again = asks(&w, Some(&ann), ("POST", &at), body).await;
        assert_eq!((again.0, &again.1["accounted"]), (200, &json!(false)));
        let asked = "SELECT COUNT(*) FROM activity_log WHERE action = 'accounting.retry_requested'";
        assert_eq!(w.number(asked).await, 3);
        let other = json!({ "runId": Uuid::new_v4() });
        assert_eq!(asks(&w, Some(&ann), ("POST", &at), other).await.0, 404);
        assert_eq!(asks(&w, None, ("POST", &at), json!({})).await.0, 401);
    }
}
