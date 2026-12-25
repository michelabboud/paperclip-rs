//! Two short paragraphs for who is responsible (W4-32; TS
//! `routes/responsibility-summaries.ts`): where all stands, and what affects
//! the number of one. Plan: `docs/plans/parity/w4-32-responsibility-summaries.md`.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use paperclip_db::summary_calls::SummaryAsk;
use serde_json::Value;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_responsibility::{
    assert_enabled, dashboard_owner, detail_of, id_of, load_responsibility, overview_of,
    parse_company,
};
use crate::services::authorization::require_read_scope;
use crate::services::responsibility_summaries::{About, PROMPT_VERSION, shown};
use crate::services::summary_facts::{affecting_the_number, where_things_stand};

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{company_id}/responsibilities/summary",
            get(of_all),
        )
        .route("/api/responsibilities/{id}/summary", get(of_one))
}

/// Where things stand.
async fn of_all(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    assert_enabled(&state).await?;
    let company = parse_company(&company)?;
    actor.require_company(company)?;
    let asked = query.get("ownerUserId").map(String::as_str);
    let owner = dashboard_owner(&state, &actor, company, asked).await?;
    let rows = state.store.list_responsibilities(company, &owner, false);
    let rows = rows.await?;
    let overview = overview_of(&state, &actor, (company, &owner), &rows).await?;
    let about = About {
        key: format!("owner:{company}:{owner}"),
        ask: SummaryAsk {
            company,
            feature: "where_things_stand",
            responsibility: None,
            owner,
            person: String::new(),
            prompt_version: PROMPT_VERSION,
        },
        built: where_things_stand(&overview, paperclip_domain::now()),
        scope: require_read_scope(&actor)?,
    };
    Ok(Json(shown(&state, &actor, about).await))
}

/// What is affecting the number.
async fn of_one(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    let detail = detail_of(&state, &actor, &loaded).await?;
    let agents = state.store.names_of_agents(loaded.company_id).await?;
    let (company, id) = (loaded.company_id, id_of(&loaded.row)?);
    let about = About {
        key: format!("responsibility:{company}:{id}"),
        ask: SummaryAsk {
            company,
            feature: "what_is_affecting_the_number",
            responsibility: Some(id),
            owner: loaded.owner,
            person: String::new(),
            prompt_version: PROMPT_VERSION,
        },
        built: affecting_the_number(&detail, &agents, paperclip_domain::now()),
        scope: require_read_scope(&actor)?,
    };
    Ok(Json(shown(&state, &actor, about).await))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use time::Duration;
    use uuid::Uuid;

    use super::*;
    use crate::routes_ai_connections::tests::{person, session_board};
    use crate::routes_fast_responses::tests::{Office, says};

    const BETTER: &str = "Support has no reading yet, so read its number first.";

    /// The owner is responsible for one thing that is not measured.
    async fn office(reply: &str) -> (Office, Uuid) {
        let o = Office::new(says(reply)).await;
        let on = json!({ "enableResponsibilities": true });
        o.state.store.set_instance_experimental(&on).await.unwrap();
        let Actor::Board { user_id, .. } = &o.owner else {
            unreachable!("the owner is a person");
        };
        let (new, owner) = (
            json!({ "title": "Support", "status": "active" }),
            user_id.to_string(),
        );
        let made = o.state.store.create_responsibility(o.company, &owner, &new);
        let id = made.await.unwrap()["id"].as_str().unwrap().parse().unwrap();
        (o, id)
    }

    async fn all(o: &Office, actor: &Actor) -> Value {
        let path = Path(o.company.to_string());
        let found = of_all(
            State(o.state.clone()),
            actor.clone(),
            path,
            Query(HashMap::new()),
        );
        found.await.unwrap().0
    }

    async fn one(o: &Office, id: Uuid) -> Value {
        let found = of_one(
            State(o.state.clone()),
            o.owner.clone(),
            Path(id.to_string()),
        );
        found.await.unwrap().0
    }

    /// What runs beside the answers is done.
    async fn done(o: &Office) {
        let jobs = &o.state.workspace_jobs;
        jobs.close();
        jobs.wait().await;
        jobs.reopen();
    }

    fn says_it(shown: &Value, source: &str, is_refreshing: bool) {
        assert_eq!(shown["source"], source, "{shown}");
        assert_eq!(shown["refreshing"], is_refreshing, "{shown}");
        assert!(!shown["text"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_a_model_the_facts_are_told_plainly() {
        let (o, id) = office(BETTER).await;
        let shown = all(&o, &o.owner).await;
        says_it(&shown, "computed", false);
        assert_eq!(
            shown["text"],
            "Support, your one active responsibility, has no reading against its target yet, \
             so it cannot be judged."
        );
        let shown = one(&o, id).await;
        says_it(&shown, "computed", false);
        assert_eq!(
            shown["text"],
            "Not measured: no metric is set. \
             Nothing is filed under it yet, so no work here is moving the number."
        );
        done(&o).await;
        assert_eq!(o.fake.count(), 0);
    }

    #[tokio::test]
    async fn a_model_writes_for_the_next_request() {
        let (o, id) = office(BETTER).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        says_it(&all(&o, &o.owner).await, "computed", true);
        done(&o).await;
        let shown = all(&o, &o.owner).await;
        says_it(&shown, "model", false);
        assert_eq!(shown["text"], BETTER);
        assert_eq!(o.fake.count(), 1);
        {
            let seen = o.fake.seen.lock().unwrap();
            let told = seen[0].body["input"][1]["content"][0]["text"].as_str();
            assert!(told.unwrap().contains("\"name\":\"Support\""));
        }
        let booked = "SELECT e.usage_kind || ' ' || s.feature || ' ' || s.status || ' ' || \
               CAST(e.amount_sub_cents AS TEXT) || ' ' || b.state \
             FROM responsibility_summary_invocations s \
             JOIN cost_events e ON e.id = s.cost_event_id \
             JOIN budget_reservations b ON b.responsibility_summary_invocation_id = s.id";
        assert_eq!(
            o.one(booked).await,
            "responsibility_summary where_things_stand succeeded 15000 settled"
        );

        // Each has its own. What changed is written again, but not at once.
        says_it(&one(&o, id).await, "computed", true);
        done(&o).await;
        assert_eq!(o.fake.count(), 2);
        o.sql("UPDATE responsibilities SET title = 'Help'").await;
        let shown = all(&o, &o.owner).await;
        says_it(&shown, "model", true);
        assert_eq!(shown["text"], BETTER);
        // It would say the wrong status.
        o.sql("UPDATE responsibilities SET health_override = 'behind'")
            .await;
        says_it(&all(&o, &o.owner).await, "computed", true);
        done(&o).await;
        assert_eq!(o.fake.count(), 2);
    }

    #[tokio::test]
    async fn what_cannot_be_shown_is_paid_for_and_not_tried_again() {
        let (o, _) = office("- One\n- Two").await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        says_it(&all(&o, &o.owner).await, "computed", true);
        done(&o).await;
        says_it(&all(&o, &o.owner).await, "computed", false);
        done(&o).await;
        assert_eq!(o.fake.count(), 1);
        let cost = o.one("SELECT CAST(COUNT(*) AS TEXT) FROM cost_events");
        assert_eq!(cost.await, "1");
    }

    #[tokio::test]
    async fn nothing_is_sent_for_who_may_not_spend() {
        let (mut o, _) = office(BETTER).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        // A key that may only read.
        let mut reader = o.owner.clone();
        if let Actor::Board { read_only, .. } = &mut reader {
            *read_only = true;
        }
        says_it(&all(&o, &reader).await, "computed", false);
        o.flag(false).await;
        says_it(&all(&o, &o.owner).await, "computed", false);
        o.flag(true).await;
        // Who runs the instance keeps the model.
        o.state.config.cloud_managed = true;
        says_it(&all(&o, &o.owner).await, "computed", false);
        o.state.config.cloud_managed = false;
        o.sql("UPDATE connection_grants SET status = 'revoked'")
            .await;
        says_it(&all(&o, &o.owner).await, "computed", false);
        done(&o).await;
        assert_eq!(o.fake.count(), 0);
        // Another person sees nothing of it.
        let other = person(&o.state, o.company, "x@example.com", "member").await;
        let other = session_board(other, o.company);
        let shown = all(&o, &other).await;
        assert!(!shown["text"].as_str().unwrap().contains("Support"));
    }

    #[tokio::test]
    async fn a_call_that_was_cut_off_is_closed_with_an_unknown_cost() {
        let (o, _) = office(BETTER).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        all(&o, &o.owner).await;
        done(&o).await;
        o.sql("DELETE FROM budget_reservations").await;
        o.sql("UPDATE responsibility_summary_invocations SET status = 'running', cost_event_id = NULL")
            .await;
        o.sql("DELETE FROM cost_events").await;
        let store = &o.state.store;
        let close = async |older| store.close_forgotten_summaries(older).await.unwrap();
        assert_eq!(close(Duration::hours(1)).await, 0);
        assert_eq!(close(Duration::seconds(-10)).await, 1);
        assert_eq!(close(Duration::seconds(-10)).await, 0);
        let left = "SELECT s.status || ' ' || s.error_code || ' ' || e.cost_status \
             FROM responsibility_summary_invocations s JOIN cost_events e ON e.id = s.cost_event_id";
        assert_eq!(o.one(left).await, "unknown interrupted unpriced");
    }
}
