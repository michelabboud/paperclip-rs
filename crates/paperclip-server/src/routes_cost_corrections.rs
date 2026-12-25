//! Correct a cost that was booked, and see how it was corrected (P71; TS
//! `routes/costs.ts`, `/accounting/events/:eventId/adjustments`). Plan:
//! `docs/plans/parity/p71-cost-corrections.md`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use paperclip_db::StoreError;
use serde_json::Value;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/companies/{cid}/accounting/events/{event}/adjustments",
        get(list).post(correct),
    )
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, event)): Path<(Uuid, Uuid)>,
) -> Result<Json<Vec<Value>>, ApiError> {
    actor.require_board()?;
    actor.require_company(company)?;
    Ok(Json(state.store.cost_corrections(company, event).await?))
}

/// Whether this is a part of the request, and not of what is stored.
fn is_asked(what: &str) -> bool {
    let parts = [
        "idempotencyKey",
        "expectedCents",
        "correctedCents",
        "invoiceLineId",
        "reason",
        "pricing",
    ];
    parts.contains(&what) || what.starts_with("lines.pricing.")
}

async fn correct(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, event)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    actor.require_board()?;
    actor.require_company(company)?;
    let by = board_user_id(&actor);
    let made = state.store.correct_cost((company, event), &body, &by).await;
    let made = made.map_err(|err| match err {
        StoreError::InvalidData(what, why) if is_asked(&what) => {
            let what = what.trim_start_matches("lines.");
            ApiError::validation(format!("Invalid correction: {what} {why}"))
        }
        StoreError::NotFound(what) => ApiError::not_found(what),
        other => ApiError::from(other),
    })?;
    Ok((StatusCode::CREATED, Json(made)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::World;

    /// A company with a key of Ann and a run that cost half a dollar.
    struct Books {
        w: World,
        ann: String,
        run: Uuid,
        event: Uuid,
    }

    impl Books {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let usage = json!({
                "provider": "anthropic", "billingType": "metered_api", "model": "m",
                "costUsd": 0.5, "inputTokens": 1,
            });
            let run = w.failed_run(w.writer, None).await.parse().unwrap();
            w.state.store.keep_usage(run, &usage).await.unwrap();
            assert!(w.state.store.book_run(run).await.unwrap());
            let event: String = sqlx::query_scalar("SELECT id FROM cost_events")
                .fetch_one(w.state.store.pool())
                .await
                .unwrap();
            let event = event.parse().unwrap();
            Self { w, ann, run, event }
        }

        async fn corrects(&self, change: Value) -> (u16, Value) {
            let mut body = json!({
                "idempotencyKey": "one", "expectedCents": "50", "correctedCents": "20",
                "reason": "The invoice says so", "pricing": { "source": "operator" },
            });
            for (key, value) in change.as_object().unwrap() {
                body[key] = value.clone();
            }
            asks(&self.w, Some(&self.ann), ("POST", &self.at()), body).await
        }

        fn at(&self) -> String {
            let (company, event) = (self.w.company, self.event);
            format!("/api/companies/{company}/accounting/events/{event}/adjustments")
        }

        async fn number(&self, sql: &'static str) -> i64 {
            let pool = self.w.state.store.pool();
            sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
        }

        /// An invoice with one line of these cents about the run. Returns the
        /// line.
        async fn invoice(&self, name: &str, cents: &str) -> Uuid {
            let line = json!({
                "externalId": "1", "amountCents": cents, "runId": self.run,
                "occurredAt": "2026-01-15T10:00:00Z",
            });
            let invoice = json!({
                "biller": "anthropic", "externalId": name, "currency": "USD", "lines": [line],
            });
            let store = &self.w.state.store;
            let made = store
                .import_billing_invoice(self.w.company, &invoice, "me")
                .await;
            let id = made.unwrap()["id"].as_str().unwrap().parse().unwrap();
            let read = store.reconcile_billing_invoice(self.w.company, id).await;
            let read = read.unwrap().unwrap();
            read["lines"][0]["id"].as_str().unwrap().parse().unwrap()
        }
    }

    const COST: &str = "SELECT amount_sub_cents FROM cost_events";
    const SPENT: &str = "SELECT spent_sub_cents FROM companies";

    #[tokio::test]
    async fn a_cost_is_corrected_once_and_its_past_is_kept() {
        let b = Books::new().await;
        let made = b.corrects(json!({})).await;
        assert_eq!(made.0, 201, "{}", made.1);
        assert_eq!(made.1["previousCents"], "50.0000000");
        assert_eq!(made.1["correctedCents"], "20.0000000");
        assert_eq!(
            (b.number(COST).await, b.number(SPENT).await),
            (200_000_000, 200_000_000)
        );
        // The same again is the same, and another under its key is not.
        let again = b.corrects(json!({})).await;
        assert_eq!((again.0, &again.1["id"]), (201, &made.1["id"]));
        assert_eq!(b.corrects(json!({ "correctedCents": "21" })).await.0, 409);
        // Who saw the old one has to look again.
        assert_eq!(b.corrects(json!({ "idempotencyKey": "two" })).await.0, 409);
        let more = json!({
            "idempotencyKey": "two", "expectedCents": 20, "correctedCents": 70.5,
            "pricing": { "source": "rate_card" },
        });
        assert_eq!(b.corrects(more).await.0, 201);
        assert_eq!(
            (b.number(COST).await, b.number(SPENT).await),
            (705_000_000, 705_000_000)
        );
        let all = asks(&b.w, Some(&b.ann), ("GET", &b.at()), json!({})).await;
        assert_eq!(all.1.as_array().unwrap().len(), 2);
        assert_eq!(all.1[0]["previousPricing"]["source"], "operator");
        let estimated = "SELECT COUNT(*) FROM cost_events WHERE cost_status = 'estimated'";
        assert_eq!(b.number(estimated).await, 1);
        // What the run said of itself still fits.
        let store = &b.w.state.store;
        let found = store.inspect_accounting(b.w.company).await.unwrap();
        assert_eq!(found["findings"], json!([]));
        let told = "SELECT COUNT(*) FROM activity_log WHERE action = 'accounting.charge_corrected'";
        assert_eq!(b.number(told).await, 2);
    }

    #[tokio::test]
    async fn only_the_line_about_a_cost_can_be_its_proof() {
        let b = Books::new().await;
        let line = b.invoice("a", "20").await;
        // It says another amount.
        let wrong = json!({ "invoiceLineId": line, "correctedCents": "30" });
        let told = b.corrects(wrong).await;
        assert_eq!(told.0, 422);
        assert!(
            told.1.to_string().contains("does not support"),
            "{}",
            told.1
        );
        assert_eq!(
            b.corrects(json!({ "invoiceLineId": Uuid::new_v4() }))
                .await
                .0,
            404
        );
        let made = b.corrects(json!({ "invoiceLineId": line })).await;
        assert_eq!((made.0, &made.1["invoiceLineId"]), (201, &json!(line)));
        let again = json!({
            "invoiceLineId": line, "idempotencyKey": "two", "expectedCents": "20",
        });
        assert_eq!(b.corrects(again).await.0, 409);
    }

    #[tokio::test]
    async fn only_who_may_write_corrects_and_keys_are_masked() {
        let b = Books::new().await;
        let agent = Actor::Agent {
            agent_id: b.w.writer,
            company_id: b.w.company,
            responsible_user_id: "unknown".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        for actor in [b.w.viewer(), agent] {
            let state = State(b.w.state.clone());
            let at = Path((b.w.company, b.event));
            let refused = correct(state, actor, at, Json(json!({}))).await;
            assert_eq!(refused.unwrap_err().status(), 403);
        }
        let key = format!("sk-ant-api03-{}", "a1B2".repeat(12));
        let made = b.corrects(json!({ "reason": format!("see {key}") })).await;
        assert_eq!(made.0, 201, "{}", made.1);
        assert!(!made.1.to_string().contains(&key), "{}", made.1);
        let agents = "SELECT spent_sub_cents FROM agents WHERE spent_sub_cents > 0";
        assert_eq!(b.number(agents).await, 200_000_000);
    }

    #[tokio::test]
    async fn a_cost_that_no_run_had_is_not_counted_as_spent() {
        let b = Books::new().await;
        b.w.run("UPDATE cost_events SET idempotency_key = 'mine'", &[])
            .await;
        assert_eq!(b.corrects(json!({})).await.0, 201);
        assert_eq!(b.number(COST).await, 200_000_000);
        assert_eq!(b.number(SPENT).await, 500_000_000);
    }

    #[tokio::test]
    async fn what_is_wrong_or_of_others_is_refused() {
        let b = Books::new().await;
        for bad in [
            json!({ "idempotencyKey": " " }),
            json!({ "reason": "" }),
            json!({ "reason": "x".repeat(1001) }),
            json!({ "correctedCents": "-1" }),
            json!({ "correctedCents": null }),
            json!({ "correctedCents": "10000000001" }),
            json!({ "pricing": null }),
            json!({ "pricing": { "source": "me" } }),
            json!({ "invoiceLineId": "x" }),
        ] {
            assert_eq!(b.corrects(bad.clone()).await.0, 422, "{bad}");
        }
        let other = Uuid::new_v4();
        let at = b.at().replace(&b.event.to_string(), &other.to_string());
        let body = json!({
            "idempotencyKey": "one", "expectedCents": "50", "correctedCents": "20",
            "reason": "x", "pricing": {},
        });
        let told = asks(&b.w, Some(&b.ann), ("POST", &at), body.clone()).await;
        assert_eq!(told.0, 404, "{}", told.1);
        let at = b.at().replace(&b.w.company.to_string(), &other.to_string());
        assert_eq!(
            asks(&b.w, Some(&b.ann), ("POST", &at), body.clone())
                .await
                .0,
            404
        );
        assert_eq!(
            asks(&b.w, Some(&b.ann), ("GET", &at), json!({})).await.0,
            404
        );
        assert_eq!(asks(&b.w, None, ("POST", &b.at()), body).await.0, 401);
        assert_eq!(b.number(COST).await, 500_000_000);
    }
}
