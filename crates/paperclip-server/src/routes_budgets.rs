//! The budgets of a company, its agents and its projects (P92; TS
//! `routes/costs.ts`). Plan: `docs/plans/parity/p92-budgets-that-hold.md`.

use axum::extract::{Path, State};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use paperclip_db::StoreError;
use paperclip_db::budgets::{Answer, BudgetChange, LIFETIME, MONTHLY, Scope};
use paperclip_db::provider_costs::from_cents;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_issues::board_user_id;
use crate::services::authorization::require_read_scope;

type Answered = Result<Json<Value>, ApiError>;

/// The most that a budget can be, in cents.
const MOST: i64 = 2_147_483_647;
/// What the short routes called a month before.
const MONTH: &str = "month";
/// Said for a project that the reader may not see.
const HIDDEN: &str = "Private project";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/companies/{cid}/budgets", patch(set_for_company))
        .route("/api/companies/{cid}/budgets/overview", get(overview))
        .route("/api/companies/{cid}/budgets/policies", post(set))
        .route(
            "/api/companies/{cid}/budget-incidents/{incident}/resolve",
            post(answer),
        )
}

fn invalid(why: &str) -> ApiError {
    ApiError::validation(why)
}

/// What is wrong with an amount is for whoever sent it.
fn refused(err: StoreError) -> ApiError {
    match err {
        StoreError::InvalidData(_, why) => ApiError::validation(why),
        other => ApiError::from(other),
    }
}

fn is_board_of(actor: &Actor, company: Uuid) -> Result<(), ApiError> {
    actor.require_board()?;
    actor.require_company(company)
}

/// An amount in cents that a budget can have.
pub(crate) fn amount(cents: i64) -> Result<i64, ApiError> {
    let is_one = (0..=MOST).contains(&cents);
    is_one
        .then_some(cents)
        .ok_or_else(|| invalid("The amount must be a number of cents from 0 to 2147483647"))
}

/// The monthly budget in a body, under its name here or in the original.
pub(crate) fn monthly(body: &Value) -> Result<i64, ApiError> {
    let said = ["budgetMonthlyCents", "monthlyCents"].map(|key| &body[key]);
    let said = said.into_iter().find(|said| !said.is_null());
    let cents = said.and_then(Value::as_i64);
    amount(cents.ok_or_else(|| invalid("budgetMonthlyCents must be a whole number of cents"))?)
}

/// Set how much somebody may spend in a month. Zero is no limit.
pub(crate) async fn limit_month(
    state: &AppState,
    company: Uuid,
    (scope, id): (Scope, Uuid),
    cents: i64,
    by: Option<&str>,
) -> Result<(), ApiError> {
    let change = BudgetChange {
        cents: Some(amount(cents)?),
        is_active: Some(cents > 0),
        ..BudgetChange::default()
    };
    let of = (scope, id, MONTHLY);
    let done = state.store.set_budget(company, of, &change, by);
    done.await.map_err(refused)?;
    Ok(())
}

async fn set_for_company(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<Uuid>,
    Json(body): Json<Value>,
) -> Answered {
    is_board_of(&actor, company)?;
    let cents = monthly(&body)?;
    let by = board_user_id(&actor);
    limit_month(&state, company, (Scope::Company, company), cents, Some(&by)).await?;
    let company = state.store.get_company(company).await?;
    let company = serde_json::to_value(&company)
        .map_err(|err| ApiError::internal(format!("company serialize: {err}")))?;
    Ok(Json(company))
}

async fn overview(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<Uuid>,
) -> Answered {
    is_board_of(&actor, company)?;
    let scope = require_read_scope(&actor)?;
    let mut all = state.store.budget_overview(company).await?;
    let projects = state.store.project_names(company, &scope).await?;
    for list in ["policies", "activeIncidents"] {
        for one in all[list].as_array_mut().into_iter().flatten() {
            let id = one["scopeId"].as_str().unwrap_or_default();
            if one["scopeType"] == "project" && !projects.contains_key(id) {
                one["scopeName"] = json!(HIDDEN);
            }
        }
    }
    Ok(Json(all))
}

/// Whoever may not see a project does not learn that it is there.
async fn may_see(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (scope, id): (Scope, &str),
) -> Result<bool, ApiError> {
    if scope != Scope::Project {
        return Ok(true);
    }
    let reads = require_read_scope(actor)?;
    let projects = state.store.project_names(company, &reads).await?;
    Ok(projects.contains_key(id))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wanted {
    scope_type: String,
    scope_id: Uuid,
    metric: Option<String>,
    window_kind: Option<String>,
    amount: Option<i64>,
    amount_cents: Option<i64>,
    reservation_cents: Option<Value>,
    warn_percent: Option<i64>,
    hard_stop_enabled: Option<bool>,
    unpriced_usage_policy: Option<String>,
    notify_enabled: Option<bool>,
    is_active: Option<bool>,
}

impl Wanted {
    fn change(&self) -> Result<BudgetChange, ApiError> {
        let held = self.reservation_cents.as_ref().map(|said| {
            from_cents(said).ok_or_else(|| invalid("reservationCents must be an amount of cents"))
        });
        if self.warn_percent.is_some_and(|at| !(1..=99).contains(&at)) {
            return Err(invalid("warnPercent must be from 1 to 99"));
        }
        let allows_unpriced = match self.unpriced_usage_policy.as_deref() {
            None => None,
            Some("allow") => Some(true),
            Some("block") => Some(false),
            Some(_) => return Err(invalid("unpricedUsagePolicy must be block or allow")),
        };
        Ok(BudgetChange {
            cents: self.amount.or(self.amount_cents).map(amount).transpose()?,
            held_for_each: held.transpose()?,
            warn_percent: self.warn_percent,
            stops: self.hard_stop_enabled,
            warns: self.notify_enabled,
            is_active: self.is_active,
            allows_unpriced,
        })
    }
}

pub(crate) async fn set(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<Uuid>,
    Json(body): Json<Value>,
) -> Answered {
    is_board_of(&actor, company)?;
    let wanted: Wanted = parsed(body)?;
    let scope = Scope::named(&wanted.scope_type)
        .ok_or_else(|| invalid("scopeType must be company, agent or project"))?;
    if wanted
        .metric
        .as_deref()
        .is_some_and(|metric| metric != "billed_cents")
    {
        return Err(invalid("metric must be billed_cents"));
    }
    let window = match wanted.window_kind.as_deref() {
        None | Some(MONTHLY | MONTH) => MONTHLY,
        Some(LIFETIME) => LIFETIME,
        Some(_) => {
            let why = "windowKind must be calendar_month_utc or lifetime";
            return Err(invalid(why));
        }
    };
    let change = wanted.change()?;
    let id = wanted.scope_id;
    if !may_see(&state, &actor, company, (scope, &id.to_string())).await? {
        return Err(ApiError::not_found("budget project"));
    }
    let by = board_user_id(&actor);
    let done = state
        .store
        .set_budget(company, (scope, id, window), &change, Some(&by));
    Ok(Json(done.await.map_err(refused)?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Said {
    action: String,
    amount: Option<i64>,
    decision_note: Option<String>,
}

async fn answer(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, incident)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> Answered {
    is_board_of(&actor, company)?;
    let said: Said = parsed(body)?;
    let answer = match (said.action.as_str(), said.amount) {
        ("keep_paused", _) => Answer::KeepPaused,
        ("raise_budget_and_resume", Some(cents)) => Answer::Raise(amount(cents)?),
        ("raise_budget_and_resume", None) => {
            return Err(invalid("amount is required when raising a budget"));
        }
        _ => {
            let why = "action must be keep_paused or raise_budget_and_resume";
            return Err(invalid(why));
        }
    };
    let not_found = || ApiError::not_found("Budget incident not found");
    let of = state.store.incident_scope(company, incident).await?;
    let (scope, id) = of.ok_or_else(not_found)?;
    if let Some(scope) = Scope::named(&scope)
        && !may_see(&state, &actor, company, (scope, &id)).await?
    {
        return Err(not_found());
    }
    let by = board_user_id(&actor);
    let by = (by.as_str(), said.decision_note.as_deref());
    let done = state.store.answer_incident(company, incident, answer, by);
    Ok(Json(done.await.map_err(refused)?))
}

#[cfg(test)]
mod tests {
    use paperclip_adapters::Registry;
    use paperclip_db::budgets::Admission;
    use paperclip_db::fmt_time;
    use paperclip_domain::{
        AgentStatus, HeartbeatRun, HeartbeatRunStatus, SUB_CENTS_PER_CENT, now,
    };

    use super::*;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::heartbeat::run_once;
    use crate::services::run_costs;

    impl World {
        /// Set a budget of so many cents, as Ann.
        async fn budget(&self, (scope, id): (&str, Uuid), cents: i64, more: Value) -> Value {
            let mut body = json!({ "scopeType": scope, "scopeId": id, "amount": cents });
            for (key, value) in more.as_object().unwrap() {
                body[key] = value.clone();
            }
            let state = State(self.state.clone());
            let done = set(state, self.ann.clone(), Path(self.company), Json(body)).await;
            done.unwrap().0
        }

        /// So many cents were spent by the agent, on the project if it says so.
        async fn spends(&self, cents: i64, on_project: bool) {
            let ids = [Uuid::now_v7(), self.company, self.writer, self.project];
            let ids = ids.map(|id| id.to_string());
            let (amount, at) = ((cents * SUB_CENTS_PER_CENT).to_string(), fmt_time(now()));
            self.run(
                "INSERT INTO cost_events (id, company_id, agent_id, project_id, provider, model, \
                   cost_status, amount_sub_cents, occurred_at, created_at) \
                 VALUES (?, ?, ?, NULLIF(?, ''), 'p', 'm', 'reported', CAST(? AS BIGINT), ?, ?)",
                &[
                    &ids[0],
                    &ids[1],
                    &ids[2],
                    if on_project { &ids[3] } else { "" },
                    &amount,
                    &at,
                    &at,
                ],
            )
            .await;
        }

        /// A run that works.
        async fn working(&self, task: Option<Uuid>) -> HeartbeatRun {
            let run = self.failed_run(self.writer, task).await;
            self.run(
                "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
                &[&run],
            )
            .await;
            let id = run.parse().unwrap();
            self.state.store.get_run(id).await.unwrap()
        }

        async fn admits(&self, run: &HeartbeatRun) -> Admission {
            self.state.store.admit_run(run, now()).await.unwrap()
        }

        async fn all_budgets(&self) -> Value {
            let state = State(self.state.clone());
            let all = overview(state, self.ann.clone(), Path(self.company)).await;
            all.unwrap().0
        }

        async fn answers(&self, incident: Uuid, body: Value) -> Answered {
            let (state, at) = (State(self.state.clone()), Path((self.company, incident)));
            answer(state, self.ann.clone(), at, Json(body)).await
        }

        async fn status_of_agent(&self) -> AgentStatus {
            let agent = self.state.store.get_agent(self.writer).await;
            agent.unwrap().status
        }

        async fn judged(&self) {
            run_costs::judge(&self.state.store, self.company).await;
        }
    }

    #[tokio::test]
    async fn each_budget_holds_for_what_it_is_for() {
        let w = World::new().await;
        let task = w.task("Work", "todo", &w.ann, false).await;
        for (of, on_task, off_task) in [
            (("company", w.company), false, false),
            (("agent", w.writer), false, false),
            (("project", w.project), false, true),
        ] {
            for window in [MONTHLY, LIFETIME] {
                let more = json!({ "windowKind": window });
                w.budget(of, 5, more.clone()).await;
                let (one, other) = (w.working(Some(task)).await, w.working(None).await);
                assert_eq!(w.admits(&one).await, Admission::Yes, "{of:?}");
                w.spends(5, true).await;
                for (run, may) in [(&one, on_task), (&other, off_task)] {
                    let is_yes = w.admits(run).await == Admission::Yes;
                    assert_eq!(is_yes, may, "{of:?} {window}");
                }
                // One that only warns does not stop, and neither does none.
                w.budget(
                    of,
                    5,
                    json!({ "windowKind": window, "hardStopEnabled": false }),
                )
                .await;
                assert_eq!(w.admits(&one).await, Admission::Yes);
                w.budget(of, 0, more).await;
                w.run("DELETE FROM cost_events", &[]).await;
                w.run("DELETE FROM budget_reservations", &[]).await;
            }
        }
    }

    #[tokio::test]
    async fn what_one_run_holds_another_waits_for() {
        let w = World::new().await;
        let more = json!({ "reservationCents": "3.5" });
        let set = w.budget(("agent", w.writer), 5, more).await;
        assert_eq!(set["reservationCents"], "3.5000000");
        let (one, other) = (w.working(None).await, w.working(None).await);
        assert_eq!(w.admits(&one).await, Admission::Yes);
        // Asked again it holds nothing twice.
        assert_eq!(w.admits(&one).await, Admission::Yes);
        assert_eq!(w.admits(&other).await, Admission::Later);
        // Over, but not booked yet.
        let store = &w.state.store;
        w.run(
            "UPDATE heartbeat_runs SET status = 'failed' WHERE id = ?",
            &[&one.id.to_string()],
        )
        .await;
        let usage = json!({ "costUsd": 0.01, "billingType": "metered_api" });
        store.keep_usage(one.id, &usage).await.unwrap();
        assert_eq!(w.admits(&other).await, Admission::Later);
        // Its cost is of the month in which it ran, long ago.
        assert!(run_costs::book(store, one.id).await.unwrap());
        assert_eq!(w.admits(&other).await, Admission::Yes);
        // Nobody else is there, so what is left has to do.
        w.run("DELETE FROM budget_reservations", &[]).await;
        w.spends(3, false).await;
        assert_eq!(w.admits(&other).await, Admission::Yes);
        let all = w.all_budgets().await;
        let held = all["policies"][0]["heldAmountExact"].as_str().unwrap();
        assert_eq!(held, "2.0000000");
        // It ends without having used anything.
        w.end_runs().await;
        w.run("UPDATE heartbeat_runs SET cost_accounting_pending = 0", &[])
            .await;
        assert_eq!(store.let_go_of_leftovers().await.unwrap(), 1);
        assert_eq!(store.let_go_of_leftovers().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn two_at_once_do_not_take_the_same_money() {
        let w = World::new().await;
        w.budget(("company", w.company), 5, json!({ "reservationCents": 5 }))
            .await;
        let (one, other) = (w.working(None).await, w.working(None).await);
        let (one, other) = tokio::join!(w.admits(&one), w.admits(&other));
        assert_ne!(one, other);
        assert!([one, other].contains(&Admission::Later));
    }

    #[tokio::test]
    async fn a_run_that_has_to_wait_begins_later() {
        let w = World::new().await;
        let store = &w.state.store;
        w.budget(("agent", w.writer), 5, json!({ "reservationCents": 5 }))
            .await;
        let before = w.working(None).await;
        assert_eq!(w.admits(&before).await, Admission::Yes);
        let task = w.task("Work", "todo", &w.ann, false).await;
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &task.to_string()],
        )
        .await;
        let why = json!({ "issueId": task, "wakeReason": "issue_assigned" });
        let queued = store.enqueue_wakeup(
            w.company,
            w.writer,
            Some(task),
            "assignment",
            None,
            &why,
            None,
            None,
            None,
        );
        queued.await.unwrap();
        let done = run_once(store, &Registry::new(), w.writer, None, None).await;
        let done = done.unwrap().unwrap();
        assert!(done.budget_blocked);
        assert_eq!(done.run.status, HeartbeatRunStatus::Cancelled);
        let next: Vec<(String, String)> = sqlx::query_as(
            "SELECT status, retry_of_run_id FROM heartbeat_runs WHERE retry_of_run_id IS NOT NULL",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        let next = next
            .iter()
            .map(|(status, of)| (status.as_str(), of.clone()));
        let next: Vec<_> = next.collect();
        assert_eq!(next, [("scheduled_retry", done.run.id.to_string())]);
        // Nobody has to answer for that.
        assert_eq!(w.all_budgets().await["activeIncidents"], json!([]));
    }

    #[tokio::test]
    async fn a_budget_warns_then_stops_and_a_raise_lets_go_on() {
        let w = World::new().await;
        w.budget(("agent", w.writer), 10, json!({})).await;
        w.spends(8, false).await;
        w.judged().await;
        w.judged().await;
        let all = w.all_budgets().await;
        let open = all["activeIncidents"].as_array().unwrap();
        assert_eq!(open.len(), 1, "{all}");
        assert_eq!(open[0]["thresholdType"], "soft");
        assert_eq!(all["policies"][0]["status"], "warning");
        assert_eq!(w.status_of_agent().await, AgentStatus::Idle);

        w.spends(2, false).await;
        w.judged().await;
        w.judged().await;
        let all = w.all_budgets().await;
        let open = all["activeIncidents"].as_array().unwrap();
        assert_eq!(open.len(), 1, "{all}");
        assert_eq!(open[0]["thresholdType"], "hard");
        assert_eq!(open[0]["scopeName"], "Summarizer");
        assert_eq!(all["pausedAgentCount"], 1);
        assert_eq!(all["pendingApprovalCount"], 1);
        assert_eq!(w.status_of_agent().await, AgentStatus::Paused);

        let incident = id_in(&open[0]["id"]);
        let raise = |cents: Value| json!({ "action": "raise_budget_and_resume", "amount": cents });
        for (body, status) in [
            (raise(json!(10)), 422),
            (raise(Value::Null), 422),
            (raise(json!(-1)), 422),
            (json!({ "action": "forget" }), 422),
            (json!({}), 422),
        ] {
            let done = w.answers(incident, body.clone()).await;
            assert_eq!(status_of(done), status, "{body}");
        }
        assert_eq!(status_of(w.answers(w.company, raise(json!(20))).await), 404);
        let done = w.answers(incident, raise(json!(20))).await.unwrap().0;
        assert_eq!(done["status"], "resolved");
        assert_eq!(done["approvalStatus"], "approved");
        assert_eq!(w.status_of_agent().await, AgentStatus::Idle);
        let agent = w.state.store.get_agent(w.writer).await.unwrap();
        assert_eq!(agent.budget_monthly_cents, 20);
        assert_eq!(status_of(w.answers(incident, raise(json!(30))).await), 409);
    }

    #[tokio::test]
    async fn nobody_is_asked_about_an_agent_that_is_gone() {
        let w = World::new().await;
        w.budget(("agent", w.writer), 10, json!({})).await;
        w.run("UPDATE agents SET status = 'terminated'", &[]).await;
        w.spends(10, false).await;
        w.judged().await;
        let all = w.all_budgets().await;
        assert_eq!(all["activeIncidents"], json!([]));
        assert_eq!(all["pendingApprovalCount"], 0);
    }

    #[tokio::test]
    async fn who_keeps_it_paused_is_not_asked_again() {
        let w = World::new().await;
        w.budget(("agent", w.writer), 10, json!({})).await;
        w.spends(10, false).await;
        w.judged().await;
        let all = w.all_budgets().await;
        let open = &all["activeIncidents"][0];
        // It is no question of yes or no.
        let key = w.limited_key(None, None).await;
        let approval = open["approvalId"].as_str().unwrap();
        let at = format!("/api/approvals/{approval}/approve");
        let got = asks(&w, Some(&key), ("POST", &at), json!({})).await;
        assert_eq!(got.0, 409, "{}", got.1);
        let at = format!("/api/approvals/{approval}/reject");
        let got = asks(&w, Some(&key), ("POST", &at), json!({})).await;
        assert_eq!(got.0, 200, "{}", got.1);
        w.judged().await;
        let all = w.all_budgets().await;
        assert_eq!(all["activeIncidents"], json!([]));
        assert_eq!(w.status_of_agent().await, AgentStatus::Paused);
        // The next month it goes on by itself.
        let later = now() + time::Duration::days(32);
        let judged = w.state.store.judge_budgets(w.company, later).await;
        judged.unwrap();
        assert_eq!(w.status_of_agent().await, AgentStatus::Idle);
    }

    #[tokio::test]
    async fn a_pause_by_hand_stays() {
        let w = World::new().await;
        w.run(
            "UPDATE agents SET status = 'paused', pause_reason = 'manual'",
            &[],
        )
        .await;
        w.budget(("agent", w.writer), 10, json!({})).await;
        w.spends(10, false).await;
        w.judged().await;
        w.budget(("agent", w.writer), 20, json!({})).await;
        assert_eq!(w.status_of_agent().await, AgentStatus::Paused);
    }

    #[tokio::test]
    async fn usage_without_a_price_stops_unless_it_is_allowed() {
        let w = World::new().await;
        w.budget(("agent", w.writer), 10, json!({})).await;
        w.spends(0, false).await;
        w.run(
            "UPDATE cost_events SET cost_status = 'unpriced', billing_type = 'unknown', \
             input_tokens = 5",
            &[],
        )
        .await;
        let run = w.working(None).await;
        let Admission::Over(block) = w.admits(&run).await else {
            panic!("it may not begin");
        };
        assert!(block.reason.contains("no reliable price"), "{block:?}");
        // More money does not help.
        let all = w.all_budgets().await;
        let incident = id_in(&all["activeIncidents"][0]["id"]);
        let raise = json!({ "action": "raise_budget_and_resume", "amount": 20 });
        assert_eq!(status_of(w.answers(incident, raise).await), 422);
        let allow = json!({ "unpricedUsagePolicy": "allow" });
        w.budget(("agent", w.writer), 10, allow).await;
        assert_eq!(w.admits(&run).await, Admission::Yes);
        assert_eq!(w.status_of_agent().await, AgentStatus::Idle);
    }

    #[tokio::test]
    async fn a_limit_that_only_the_agent_says_holds_for_all_its_runs() {
        let w = World::new().await;
        w.run("UPDATE agents SET budget_monthly_cents = 5", &[])
            .await;
        w.spends(5, false).await;
        let run = w.working(None).await;
        assert!(matches!(w.admits(&run).await, Admission::Over(_)));
        let all = w.all_budgets().await;
        assert_eq!(all["policies"][0]["amount"], 5);
        assert_eq!(all["policies"][0]["unpricedUsagePolicy"], "block");
    }

    #[tokio::test]
    async fn only_the_board_of_the_company_sets_what_is_of_it() {
        let w = World::new().await;
        let (state, body) = (
            || State(w.state.clone()),
            |more: Value| {
                let mut body = json!({ "scopeType": "agent", "scopeId": w.writer, "amount": 1 });
                for (key, value) in more.as_object().unwrap() {
                    body[key] = value.clone();
                }
                Json(body)
            },
        );
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: "unknown".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let done = set(state(), agent, Path(w.company), body(json!({}))).await;
        assert_eq!(status_of(done), 403);
        let other = w.state.store.create_company("Other", "OTH").await.unwrap();
        let done = set(state(), w.ann.clone(), Path(other.id), body(json!({}))).await;
        assert_eq!(status_of(done), 404);
        let done = set(state(), w.viewer(), Path(w.company), body(json!({}))).await;
        assert_eq!(status_of(done), 403);
        for (more, status) in [
            (json!({ "scopeId": Uuid::now_v7() }), 404),
            (json!({ "scopeType": "project" }), 404),
            (json!({ "scopeType": "planet" }), 422),
            (json!({ "metric": "tokens" }), 422),
            (json!({ "windowKind": "week" }), 422),
            (json!({ "amount": -1 }), 422),
            (json!({ "amount": MOST + 1 }), 422),
            (json!({ "amount": null }), 422),
            (json!({ "reservationCents": -1 }), 422),
            (json!({ "warnPercent": 100 }), 422),
            (json!({ "unpricedUsagePolicy": "maybe" }), 422),
            (json!({ "windowKind": MONTH }), 200),
        ] {
            let done = set(state(), w.ann.clone(), Path(w.company), body(more.clone())).await;
            assert_eq!(status_of(done), status, "{more}");
        }
    }

    #[tokio::test]
    async fn a_monthly_budget_has_two_names_and_is_the_same_everywhere() {
        let w = World::new().await;
        let key = w.limited_key(None, None).await;
        for (path, scope) in [
            (format!("/api/companies/{}/budgets", w.company), "company"),
            (format!("/api/agents/{}/budgets", w.writer), "agent"),
        ] {
            for (name, cents) in [("monthlyCents", 7), ("budgetMonthlyCents", 9)] {
                let body = json!({ name: cents });
                let got = asks(&w, Some(&key), ("PATCH", &path), body).await;
                assert_eq!(got.0, 200, "{}", got.1);
                assert_eq!(got.1["budgetMonthlyCents"], cents);
                let all = w.all_budgets().await;
                let all = all["policies"].as_array().unwrap();
                let of: Vec<_> = all.iter().filter(|one| one["scopeType"] == scope).collect();
                assert_eq!(of.len(), 1);
                assert_eq!(of[0]["amount"], cents);
                assert_eq!(of[0]["unpricedUsagePolicy"], "block");
            }
            let got = asks(&w, Some(&key), ("PATCH", &path), json!({})).await;
            assert_eq!(got.0, 422);
        }
    }

    impl World {
        /// A run for a task that is given to the agent, which waits.
        async fn waiting(&self, task: Uuid) -> Uuid {
            let ids = [self.writer.to_string(), task.to_string()];
            self.run(
                "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
                &[&ids[0], &ids[1]],
            )
            .await;
            let why = json!({ "issueId": task, "wakeReason": "issue_assigned" });
            let (company, writer) = (self.company, self.writer);
            let store = &self.state.store;
            let queued = store.enqueue_wakeup(
                company,
                writer,
                Some(task),
                "assignment",
                None,
                &why,
                None,
                None,
                None,
            );
            queued.await.unwrap().id
        }

        /// The runs that follow this one, and why they were woken.
        async fn after(&self, run: Uuid) -> Vec<(String, String)> {
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT status, scheduled_retry_reason, context_snapshot \
                 FROM heartbeat_runs WHERE retry_of_run_id = ?",
            )
            .bind(run.to_string())
            .fetch_all(self.state.store.pool())
            .await
            .unwrap();
            let read = |(status, lane, context): (String, String, String)| {
                let context: Value = serde_json::from_str(&context).unwrap();
                let why = context["wakeReason"].as_str().unwrap().to_owned();
                assert!(lane.starts_with("budget_resume"), "{lane}");
                (status, why)
            };
            rows.into_iter().map(read).collect()
        }

        /// The program of a run is there.
        async fn launched(&self, run: Uuid) {
            let store = &self.state.store;
            let filed = store.append_run_event(run, "spawn", None, None, None, None);
            filed.await.unwrap();
        }

        async fn status_of_run(&self, run: Uuid) -> HeartbeatRunStatus {
            self.state.store.get_run(run).await.unwrap().status
        }
    }

    #[tokio::test]
    async fn at_the_limit_all_that_works_stops_and_a_raise_lets_each_task_go_on_once() {
        let w = World::new().await;
        let store = &w.state.store;
        w.budget(("agent", w.writer), 10, json!({})).await;
        let mut runs = Vec::new();
        for title in ["One", "Two", "Closed since"] {
            let task = w.task(title, "in_progress", &w.ann, false).await;
            let run = w.waiting(task).await;
            runs.push((task, run));
        }
        // The first one began.
        let begun = store.claim_next_run(w.writer).await.unwrap().unwrap();
        assert_eq!(begun.id, runs[0].1);
        assert_eq!(w.admits(&begun).await, Admission::Yes);
        w.launched(begun.id).await;
        w.spends(10, false).await;
        w.judged().await;
        for (_, run) in &runs {
            assert_eq!(w.status_of_run(*run).await, HeartbeatRunStatus::Cancelled);
            assert!(w.after(*run).await.is_empty());
        }
        w.run(
            "UPDATE issues SET status = 'done' WHERE id = ?",
            &[&runs[2].0.to_string()],
        )
        .await;
        let all = w.all_budgets().await;
        let incident = id_in(&all["activeIncidents"][0]["id"]);
        let raise = json!({ "action": "raise_budget_and_resume", "amount": 20 });
        let _ = w.answers(incident, raise).await.unwrap();
        let next = |why: &str| vec![("scheduled_retry".to_owned(), why.to_owned())];
        assert_eq!(w.after(runs[0].1).await, next("budget_resume_retry"));
        // One that never began does what it was woken for.
        assert_eq!(w.after(runs[1].1).await, next("issue_assigned"));
        assert!(w.after(runs[2].1).await.is_empty());
        assert_eq!(store.begin_due_retries(now()).await.unwrap(), 2);
        // Once more nothing is repeated.
        w.budget(("agent", w.writer), 30, json!({})).await;
        assert_eq!(w.after(runs[0].1).await.len(), 1);
    }

    #[tokio::test]
    async fn who_speaks_to_an_agent_without_money_does_not_end_its_task() {
        let w = World::new().await;
        let store = &w.state.store;
        w.budget(("agent", w.writer), 10, json!({})).await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let first = w.waiting(task).await;
        store.claim_next_run(w.writer).await.unwrap().unwrap();
        w.launched(first).await;
        w.spends(10, false).await;
        w.judged().await;
        assert_eq!(w.status_of_agent().await, AgentStatus::Paused);
        let second = w.waiting(task).await;
        let done = run_once(store, &Registry::new(), w.writer, None, None).await;
        let done = done.unwrap().unwrap();
        assert_eq!(done.run.id, second);
        assert!(done.budget_blocked);
        assert_eq!(done.run.status, HeartbeatRunStatus::Cancelled);
        assert_eq!(done.run.error.as_deref(), Some("budget_exceeded"));
        w.budget(("agent", w.writer), 20, json!({})).await;
        // The newer one says more, and one is enough.
        assert_eq!(w.after(second).await.len(), 1);
        assert!(w.after(first).await.is_empty());
    }

    #[tokio::test]
    async fn a_run_that_was_taken_back_before_it_began_is_in_nobodys_way() {
        let w = World::new().await;
        let store = &w.state.store;
        w.budget(("agent", w.writer), 10, json!({})).await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let first = w.waiting(task).await;
        w.spends(10, false).await;
        w.judged().await;
        let second = w.waiting(task).await;
        store.claim_next_run(w.writer).await.unwrap().unwrap();
        w.run(
            "UPDATE heartbeat_runs SET status = 'cancelled' WHERE id = ?",
            &[&second.to_string()],
        )
        .await;
        w.budget(("agent", w.writer), 20, json!({})).await;
        assert_eq!(w.after(first).await.len(), 1);
    }

    #[tokio::test]
    async fn a_raise_starts_only_what_the_server_starts_and_what_is_not_done() {
        let w = World::new().await;
        let store = &w.state.store;
        for (what, change) in [
            (
                "of a program outside",
                "UPDATE heartbeat_runs SET invocation_source = 'checkout'",
            ),
            (
                "nobody starts it",
                r#"UPDATE agents SET runtime_config = '{"heartbeat":{"wakeOnDemand":false}}'"#,
            ),
        ] {
            let before = "UPDATE agents SET runtime_config = '{}'";
            w.run(before, &[]).await;
            w.run("DELETE FROM cost_events", &[]).await;
            w.budget(("agent", w.writer), 10, json!({})).await;
            let task = w.task(what, "in_progress", &w.ann, false).await;
            let run = w.waiting(task).await;
            w.run(change, &[]).await;
            w.spends(10, false).await;
            w.judged().await;
            let stopped = HeartbeatRunStatus::Cancelled;
            assert_eq!(w.status_of_run(run).await, stopped, "{what}");
            w.budget(("agent", w.writer), 20, json!({})).await;
            assert!(w.after(run).await.is_empty(), "{what}");
        }
        // Its program was done in that moment.
        w.run("UPDATE agents SET runtime_config = '{}'", &[]).await;
        w.run("DELETE FROM cost_events", &[]).await;
        w.budget(("agent", w.writer), 10, json!({})).await;
        let task = w.task("Done", "in_progress", &w.ann, false).await;
        let id = w.waiting(task).await;
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap();
        assert_eq!(run.id, id);
        let ids = [id.to_string(), task.to_string()];
        w.run(
            "UPDATE issues SET checkout_run_id = ?, execution_run_id = ? WHERE id = ?",
            &[&ids[0], &ids[0], &ids[1]],
        )
        .await;
        let (run, _) = store.admit_heartbeat_execution(&run).await.unwrap();
        w.launched(id).await;
        w.spends(10, false).await;
        w.judged().await;
        let end = paperclip_db::RunSettlement {
            exit_code: Some(0),
            ..Default::default()
        };
        let done = HeartbeatRunStatus::Succeeded;
        let settled = store.settle_heartbeat_execution(&run, done, &end).await;
        assert_eq!(settled.unwrap().status, HeartbeatRunStatus::Cancelled);
        w.budget(("agent", w.writer), 20, json!({})).await;
        assert!(w.after(id).await.is_empty());
    }

    #[tokio::test]
    async fn a_budget_that_is_set_lower_stops_what_works() {
        let w = World::new().await;
        w.budget(("agent", w.writer), 20, json!({})).await;
        w.spends(10, false).await;
        let run = w.working(None).await;
        w.judged().await;
        let works = HeartbeatRunStatus::Running;
        assert_eq!(w.status_of_run(run.id).await, works);
        w.budget(("agent", w.writer), 10, json!({})).await;
        let stopped = HeartbeatRunStatus::Cancelled;
        assert_eq!(w.status_of_run(run.id).await, stopped);
    }

    #[tokio::test]
    async fn a_task_goes_on_only_when_no_other_budget_stops_it() {
        let w = World::new().await;
        w.budget(("agent", w.writer), 10, json!({})).await;
        w.budget(("project", w.project), 10, json!({})).await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let run = w.waiting(task).await;
        w.spends(10, true).await;
        w.judged().await;
        assert_eq!(w.status_of_run(run).await, HeartbeatRunStatus::Cancelled);
        w.budget(("agent", w.writer), 20, json!({})).await;
        assert!(w.after(run).await.is_empty());
        w.budget(("project", w.project), 20, json!({})).await;
        assert_eq!(w.after(run).await.len(), 1);
    }

    #[tokio::test]
    async fn a_budget_of_one_project_does_not_stop_others() {
        let w = World::new().await;
        w.budget(("project", w.project), 10, json!({})).await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let (on_it, elsewhere) = (w.working(Some(task)).await, w.working(None).await);
        w.spends(10, true).await;
        w.judged().await;
        let stopped = HeartbeatRunStatus::Cancelled;
        assert_eq!(w.status_of_run(on_it.id).await, stopped);
        let works = HeartbeatRunStatus::Running;
        assert_eq!(w.status_of_run(elsewhere.id).await, works);
        assert_eq!(w.status_of_agent().await, AgentStatus::Idle);
    }

    #[tokio::test]
    async fn what_a_run_says_it_costs_counts_while_it_works() {
        let w = World::new().await;
        let store = &w.state.store;
        w.budget(("agent", w.writer), 10, json!({})).await;
        let run = w.working(None).await;
        assert_eq!(w.admits(&run).await, Admission::Yes);
        let says = async |usage: Value| run_costs::count_so_far(store, run.id, &usage).await;
        says(json!({ "costUsd": 0.05 })).await;
        // Less than before is no news, and neither is the cost of a session.
        says(json!({ "costUsd": 0.01 })).await;
        says(json!({ "costUsd": 9, "usageBasis": "session" })).await;
        let all = w.all_budgets().await;
        assert_eq!(all["policies"][0]["liveAmountExact"], "5.0000000");
        assert_eq!(all["policies"][0]["observedAmount"], 5.0);
        says(json!({ "costUsd": 0.1 })).await;
        w.judged().await;
        let stopped = HeartbeatRunStatus::Cancelled;
        assert_eq!(w.status_of_run(run.id).await, stopped);
        // It still counts until it is booked, which is never forgotten.
        assert_eq!(store.let_go_of_leftovers().await.unwrap(), 0);
        w.judged().await;
        assert_eq!(w.status_of_agent().await, AgentStatus::Paused);
        assert!(store.costs_left_behind(now()).await.unwrap().is_empty());
        let later = now() + time::Duration::hours(1);
        let left = store.costs_left_behind(later).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!((left[0].0, left[0].1), (run.id, 10 * SUB_CENTS_PER_CENT));
        let usage = json!({ "costUsd": 0.1, "billingType": "metered_api" });
        run_costs::keep_and_book(store, run.id, &usage).await;
        let all = w.all_budgets().await;
        assert_eq!(all["policies"][0]["observedAmount"], 10.0);
        assert_eq!(all["policies"][0]["liveAmountExact"], "0.0000000");
        assert_eq!(w.status_of_agent().await, AgentStatus::Paused);
        assert!(store.costs_left_behind(later).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn whoever_pauses_an_agent_that_a_budget_paused_means_it() {
        let w = World::new().await;
        w.budget(("agent", w.writer), 10, json!({})).await;
        w.spends(10, false).await;
        w.judged().await;
        assert_eq!(w.status_of_agent().await, AgentStatus::Paused);
        let key = w.limited_key(None, None).await;
        let at = format!("/api/agents/{}/pause", w.writer);
        let got = asks(&w, Some(&key), ("POST", &at), json!({})).await;
        assert_eq!(got.0, 200, "{}", got.1);
        w.budget(("agent", w.writer), 20, json!({})).await;
        assert_eq!(w.status_of_agent().await, AgentStatus::Paused);
    }

    #[tokio::test]
    async fn the_budget_of_a_private_project_is_for_those_who_see_it() {
        let w = World::new().await;
        w.budget(("project", w.project), 10, json!({})).await;
        w.spends(10, true).await;
        w.judged().await;
        let all = w.all_budgets().await;
        let open = all["activeIncidents"][0].clone();
        assert_eq!(all["policies"][0]["scopeName"], "Rocket");
        w.run("UPDATE projects SET visibility = 'private'", &[])
            .await;
        let all = w.all_budgets().await;
        assert_eq!(all["policies"][0]["scopeName"], HIDDEN);
        assert_eq!(all["activeIncidents"][0]["scopeName"], HIDDEN);
        let body = json!({ "scopeType": "project", "scopeId": w.project, "amount": 99 });
        let state = State(w.state.clone());
        let done = set(state, w.ann.clone(), Path(w.company), Json(body)).await;
        assert_eq!(status_of(done), 404);
        let keep = json!({ "action": "keep_paused" });
        let done = w.answers(id_in(&open["id"]), keep).await;
        assert_eq!(status_of(done), 404);
        // Nor by way of the question about it.
        let key = w.limited_key(None, None).await;
        let approval = open["approvalId"].as_str().unwrap();
        let at = format!("/api/approvals/{approval}/reject");
        let got = asks(&w, Some(&key), ("POST", &at), json!({})).await;
        assert_eq!(got.0, 404, "{}", got.1);
        let still = w.state.store.list_open_budget_incidents(w.company).await;
        assert_eq!(still.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn who_waits_for_money_looks_again_when_some_is_free() {
        let w = World::new().await;
        let store = &w.state.store;
        w.budget(("agent", w.writer), 5, json!({ "reservationCents": 5 }))
            .await;
        let (one, other) = (w.working(None).await, w.working(None).await);
        assert_eq!(w.admits(&one).await, Admission::Yes);
        assert_eq!(w.admits(&other).await, Admission::Later);
        store.wait_for_money(other.id).await.unwrap();
        assert_eq!(store.begin_due_retries(now()).await.unwrap(), 0);
        w.run(
            "UPDATE heartbeat_runs SET status = 'failed' WHERE id = ?",
            &[&one.id.to_string()],
        )
        .await;
        let usage = json!({ "costUsd": 0.01, "billingType": "metered_api" });
        run_costs::keep_and_book(store, one.id, &usage).await;
        assert_eq!(store.begin_due_retries(now()).await.unwrap(), 1);
    }
}
