//! What plans cost, who pays for which, and how much of them is used up (P73;
//! TS `routes/costs.ts`, `/costs/subscriptions` and `/costs/quota-windows`).
//! Plan: `docs/plans/parity/p73-subscriptions.md`.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use paperclip_db::StoreError;
use paperclip_db::provider_costs::from_cents;
use paperclip_db::subscriptions::{PlanPrice, PlanReader, PlanRefusal};
use paperclip_domain::now;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_ai_connections::ai_guard;
use crate::routes_issues::{board_user_id, parse_cost_report_range};
use crate::services::{plan_limits, subscriptions};

const CURRENCIES: [&str; 6] = ["USD", "EUR", "GBP", "CAD", "AUD", "CHF"];
const LONGEST_NAME: usize = 100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/companies/{cid}/costs/subscriptions", get(report))
        .route(
            "/api/companies/{cid}/costs/subscriptions/refresh",
            post(refresh),
        )
        .route(
            "/api/companies/{cid}/costs/subscriptions/{plan}",
            patch(set_price),
        )
        .route(
            "/api/companies/{cid}/costs/subscriptions/{plan}/link",
            post(link),
        )
        .route("/api/companies/{cid}/costs/quota-windows", get(limits))
}

/// Who asks, and whether they belong to the company. Who runs the server can
/// look at each company, but works with the accounts of none.
async fn reader(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<(PlanReader, bool), ApiError> {
    actor.require_board()?;
    actor.require_company(company)?;
    let is_limited = matches!(
        actor,
        Actor::Board {
            restricted_key: true,
            ..
        }
    );
    match ai_guard(&state.store, actor, company, false).await {
        Ok(who) => {
            let reader = PlanReader {
                user: who.person,
                can_manage: who.manager,
                is_viewer: who.viewer,
            };
            Ok((reader, true))
        }
        Err(ApiError::Forbidden(_)) if !is_limited => {
            let reader = PlanReader {
                user: board_user_id(actor),
                can_manage: false,
                is_viewer: false,
            };
            Ok((reader, false))
        }
        Err(err) => Err(err),
    }
}

fn may_change(who: &PlanReader) -> Result<(), ApiError> {
    if who.is_viewer {
        return Err(ApiError::forbidden(
            "Viewers cannot refresh or change subscription accounts",
        ));
    }
    Ok(())
}

async fn report(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<Uuid>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let (who, _) = reader(&state, &actor, company).await?;
    let at = now();
    let (from, to) = parse_cost_report_range(&query, at)?;
    let period = (from.as_deref(), to.as_deref());
    Ok(Json(
        state.store.plan_report(company, &who, period, at).await?,
    ))
}

async fn refresh(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let (who, is_member) = reader(&state, &actor, company).await?;
    may_change(&who)?;
    if is_member {
        subscriptions::look_up(&state, &actor, company, &who.user)?;
    }
    Ok((StatusCode::ACCEPTED, Json(json!({ "status": "accepted" }))))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Priced {
    expected_revision: u32,
    plan: String,
    /// It has to be there. Null is a price that nobody knows.
    amount_cents: Value,
    currency: String,
    cadence: String,
    status: String,
}

impl Priced {
    fn read(self) -> Result<(i64, PlanPrice), ApiError> {
        let wrong = |what: &str| Err(ApiError::validation(format!("{what} is not valid")));
        let plan = self.plan.trim().to_owned();
        if !(1..=LONGEST_NAME).contains(&plan.chars().count()) {
            return wrong("plan");
        }
        let sub_cents = match &self.amount_cents {
            Value::Null => None,
            said => match from_cents(said) {
                None => return wrong("amountCents"),
                sum => sum,
            },
        };
        if !CURRENCIES.contains(&self.currency.as_str()) {
            return wrong("currency");
        }
        if !["month", "year"].contains(&self.cadence.as_str()) {
            return wrong("cadence");
        }
        if !["active", "ended", "excluded"].contains(&self.status.as_str()) {
            return wrong("status");
        }
        let price = PlanPrice {
            plan: paperclip_domain::redaction::redact_text(&plan),
            sub_cents,
            currency: self.currency,
            is_yearly: self.cadence == "year",
            status: self.status,
        };
        Ok((self.expected_revision.into(), price))
    }
}

fn refused(refusal: PlanRefusal) -> ApiError {
    match refusal {
        PlanRefusal::Forbidden(why) => ApiError::forbidden(why),
        PlanRefusal::Store(StoreError::NotFound(what)) => ApiError::not_found(what),
        PlanRefusal::Store(err) => err.into(),
    }
}

async fn set_price(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, plan)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (who, _) = reader(&state, &actor, company).await?;
    may_change(&who)?;
    let price = parsed::<Priced>(body)?.read()?;
    let set = state.store.set_plan_price((company, plan), price, &who);
    set.await.map(Json).map_err(refused)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Linked {
    target_id: Uuid,
    expected_revision: u32,
    target_revision: u32,
}

async fn link(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, plan)): Path<(Uuid, Uuid)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let (who, _) = reader(&state, &actor, company).await?;
    may_change(&who)?;
    let to: Linked = parsed(body)?;
    let source = (plan, to.expected_revision.into());
    let target = (to.target_id, to.target_revision.into());
    let linked = state.store.link_plans(company, source, target, &who).await;
    linked.map(Json).map_err(refused)
}

async fn limits(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<Uuid>,
) -> Result<Json<Vec<Value>>, ApiError> {
    let (who, is_member) = reader(&state, &actor, company).await?;
    let person = is_member.then_some(who.user.as_str());
    let told = plan_limits::all(&state, &actor, company, person).await?;
    Ok(Json(told))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use base64::Engine;
    use serde_json::Map;

    use super::*;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::World;
    use crate::services::ai_account_probe::{
        AiAccountReader, ProbeFailure, ProbeFuture, ProbeRequest,
    };

    /// Providers that say this of each account.
    #[derive(Default)]
    struct Providers {
        profile: Mutex<Value>,
        usage: Mutex<Value>,
        asked: Mutex<usize>,
        /// A token that ran out, and what is given for the next ones.
        ran_out: Mutex<String>,
        given: Mutex<Vec<Value>>,
        exchanged: Mutex<Vec<String>>,
        /// So long an exchange takes.
        takes: Mutex<std::time::Duration>,
    }

    impl AiAccountReader for Providers {
        fn renew(self: Arc<Self>, refresh_token: String) -> ProbeFuture {
            self.exchanged.lock().unwrap().push(refresh_token);
            let given = self.given.lock().unwrap().pop();
            let given = given.and_then(|given| given.as_object().cloned());
            let takes = *self.takes.lock().unwrap();
            Box::pin(async move {
                tokio::time::sleep(takes).await;
                given.ok_or(ProbeFailure::AuthenticationRequired)
            })
        }

        fn read(self: Arc<Self>, request: ProbeRequest) -> ProbeFuture {
            *self.asked.lock().unwrap() += 1;
            let token = format!("Bearer {}", self.ran_out.lock().unwrap());
            if request.headers.iter().any(|(_, value)| *value == token) {
                return Box::pin(async { Err(ProbeFailure::AuthenticationRequired) });
            }
            let is_profile = request.url.ends_with("/profile");
            let told = if is_profile {
                &self.profile
            } else {
                &self.usage
            };
            let told: Option<Map<_, _>> = told.lock().unwrap().as_object().cloned();
            Box::pin(async move { told.ok_or(ProbeFailure::ProviderUnavailable) })
        }
    }

    /// Ann and Ben, who each have a plan of Claude.
    struct Plans {
        w: World,
        ann: String,
        ben: String,
        providers: Arc<Providers>,
    }

    fn profile(seat: &str, tier: &str) -> Value {
        json!({
            "account": { "uuid": seat },
            "organization": {
                "uuid": "org", "organization_type": "claude_max", "rate_limit_tier": tier,
            },
        })
    }

    impl Plans {
        async fn new() -> Self {
            let mut w = World::new().await;
            let admin = "UPDATE company_memberships SET membership_role = 'admin'";
            w.run(admin, &[]).await;
            let providers = Arc::new(Providers::default());
            w.state.ai_account_reader = providers.clone();
            w.state.ai_key_verifier = Arc::new(crate::routes_ai_connections::tests::FakeVerifier {
                outcome: Ok(()),
                seen: Mutex::default(),
            });
            let ann = w.limited_key(None, None).await;
            let ben = "UPDATE board_api_keys SET user_id = ? WHERE key_hash = ?";
            let key = w.limited_key(None, None).await;
            let hash = crate::auth::sha256_hex(&key);
            w.run(ben, &[&board_user_id(&w.ben), &hash]).await;
            let plans = Self {
                w,
                ann,
                ben: key,
                providers,
            };
            *plans.providers.profile.lock().unwrap() = profile("seat", "default_claude_max_5x");
            plans
        }

        async fn asks(&self, key: &str, method: &str, at: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/{at}", self.w.company);
            asks(&self.w, Some(key), (method, &at), body).await
        }

        /// Sign in to a plan. There is no way for that yet but a key.
        async fn connects(&self, key: &str, name: &str, ownership: &str, provider: &str) {
            let made = json!({
                "provider": provider, "method": "api_key", "name": name, "ownership": ownership,
                "apiKey": format!("token-{name}"),
            });
            let made = self.asks(key, "POST", "ai-connections", made).await;
            assert_eq!(made.0, 201, "{}", made.1);
            let plan = "UPDATE tool_connections SET config = \
                 REPLACE(config, '\"method\":\"api_key\"', '\"method\":\"subscription\"')";
            self.w.run(plan, &[]).await;
        }

        /// Have the plans looked up, and wait for that.
        async fn looks(&self, key: &str) {
            let looked = self.asks(key, "POST", "costs/subscriptions/refresh", json!({}));
            let looked = looked.await;
            assert_eq!(looked.0, 202, "{}", looked.1);
            for _ in 0..500 {
                if self.w.state.plan_looks.is_idle() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the plans are looked up for ever");
        }

        async fn told(&self, key: &str) -> Value {
            let told = self
                .asks(key, "GET", "costs/subscriptions", json!({}))
                .await;
            assert_eq!(told.0, 200, "{}", told.1);
            told.1
        }
    }

    fn price(revision: i64, change: Value) -> Value {
        let mut price = json!({
            "expectedRevision": revision, "plan": "Mine", "amountCents": "1200",
            "currency": "EUR", "cadence": "year", "status": "active",
        });
        for (key, value) in change.as_object().unwrap() {
            price[key] = value.clone();
        }
        price
    }

    #[tokio::test]
    async fn a_plan_is_found_and_priced() {
        let p = Plans::new().await;
        p.connects(&p.ann, "work", "personal", "anthropic").await;
        assert_eq!(p.told(&p.ann).await["accounts"], json!([]));
        p.looks(&p.ann).await;
        let told = p.told(&p.ann).await;
        let account = &told["accounts"][0];
        assert_eq!(account["identityVerified"], true, "{told}");
        assert_eq!(account["name"], "work");
        assert_eq!(account["price"]["plan"], "Claude Max 5x");
        assert_eq!(account["price"]["monthlyCents"], "10000.0000000");
        assert_eq!(told["monthlyTotals"][0]["estimatedCount"], 1);
        // It is asked again only after hours.
        let asked = *p.providers.asked.lock().unwrap();
        p.looks(&p.ann).await;
        assert_eq!(*p.providers.asked.lock().unwrap(), asked);

        // Ben looks after connections, but this one is Ann's.
        let ben = p.told(&p.ben).await;
        assert_eq!(ben["accounts"], json!([]), "{ben}");
        let at = format!("costs/subscriptions/{}", account["id"].as_str().unwrap());
        let revision = account["price"]["revision"].as_i64().unwrap();
        let sets = |key: &str, change: Value| {
            let (key, at, p) = (key.to_owned(), at.clone(), &p);
            async move { p.asks(&key, "PATCH", &at, price(revision, change)).await }
        };
        assert_eq!(sets(&p.ben, json!({})).await.0, 403);
        for bad in [
            json!({ "plan": " " }),
            json!({ "amountCents": "-1" }),
            json!({ "currency": "XXX" }),
            json!({ "cadence": "week" }),
            json!({ "status": "gone" }),
            json!({ "more": 1 }),
        ] {
            assert_eq!(sets(&p.ann, bad.clone()).await.0, 422, "{bad}");
        }
        let set = sets(&p.ann, json!({})).await;
        assert_eq!((set.0, &set.1["revision"]), (200, &json!(revision + 1)));
        assert_eq!(sets(&p.ann, json!({})).await.0, 409);
        let told = p.told(&p.ann).await;
        assert_eq!(told["monthlyTotals"][0]["currency"], "EUR");
        assert_eq!(told["monthlyTotals"][0]["amountCents"], "100.0000000");
        assert_eq!(told["monthlyTotals"][0]["estimatedCount"], 0);
    }

    #[tokio::test]
    async fn one_seat_is_paid_once() {
        let p = Plans::new().await;
        p.connects(&p.ann, "one", "personal", "anthropic").await;
        p.connects(&p.ben, "two", "personal", "anthropic").await;
        p.looks(&p.ann).await;
        p.looks(&p.ben).await;
        let told = p.told(&p.ann).await;
        assert_eq!(told["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(told["activeCount"], 1);
        // Both own it. The first of the two old ones is part of it now.
        assert_eq!(p.told(&p.ben).await["accounts"][0]["canEdit"], true);
        let count = "SELECT COUNT(*) FROM ai_subscriptions WHERE merged_into_id IS NOT NULL";
        let pool = p.w.state.store.pool();
        let merged: i64 = sqlx::query_scalar(count).fetch_one(pool).await.unwrap();
        assert_eq!(merged, 1);
    }

    #[tokio::test]
    async fn two_plans_are_linked_by_who_may_change_both() {
        let p = Plans::new().await;
        // The provider says nothing, so nobody knows that they are one.
        *p.providers.profile.lock().unwrap() = Value::Null;
        p.connects(&p.ann, "one", "personal", "anthropic").await;
        p.connects(&p.ann, "two", "personal", "anthropic").await;
        p.connects(&p.ben, "his", "personal", "anthropic").await;
        p.looks(&p.ann).await;
        p.looks(&p.ben).await;
        let told = p.told(&p.ann).await;
        assert_eq!(told["accounts"].as_array().unwrap().len(), 2, "{told}");
        assert_eq!(told["accounts"][0]["refreshStatus"], "unavailable");
        assert_eq!(told["unknownPriceCount"], 2);
        let id = |told: &Value, at: usize| told["accounts"][at]["id"].as_str().unwrap().to_owned();
        let (one, two, his) = (id(&told, 0), id(&told, 1), id(&p.told(&p.ben).await, 0));
        // What ran on the first one before.
        let run = "INSERT INTO cost_events (id, company_id, agent_id, provider, model, billing_type, \
             input_tokens, amount_sub_cents, subscription_id, occurred_at, created_at) \
             VALUES (?, ?, ?, 'anthropic', 'm', 'subscription_included', 7, 0, ?, \
               strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 second'), '2026-12-25T00:00:00.000Z')";
        let writer = p.w.writer.to_string();
        for of in [one.as_str(), his.as_str(), "gone"] {
            let id = Uuid::new_v4().to_string();
            let company = p.w.company.to_string();
            p.w.run(run, &[&id, &company, &writer, of]).await;
        }
        let links = |from: &str, to: &str, revision: i64| {
            let body = json!({
                "targetId": to, "expectedRevision": revision, "targetRevision": 0,
            });
            let (at, p) = (format!("costs/subscriptions/{from}/link"), &p);
            async move { p.asks(&p.ann, "POST", &at, body).await.0 }
        };
        assert_eq!(links(&one, &his, 0).await, 403);
        assert_eq!(links(&one, &one, 0).await, 409);
        assert_eq!(links(&one, &Uuid::new_v4().to_string(), 0).await, 404);
        assert_eq!(links(&one, &two, 1).await, 409);
        assert_eq!(links(&one, &two, 0).await, 200);
        assert_eq!(links(&one, &two, 1).await, 409);
        let told = p.asks(&p.ann, "GET", "costs/subscriptions?period=all", json!({}));
        let told = told.await.1;
        assert_eq!(told["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(told["accounts"][0]["usage"]["inputTokens"], 7);
        assert_eq!(told["accounts"][0]["agents"][0]["name"], "Summarizer");
        assert_eq!(told["subscription"]["inputTokens"], 21);
        // Ben's is known, though Ann does not see it.
        assert_eq!(told["unattributedSubscription"]["inputTokens"], 7);
    }

    #[tokio::test]
    async fn an_account_of_openai_is_known_by_the_token_it_took() {
        let p = Plans::new().await;
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let says = json!({ "https://api.openai.com/auth": {
            "chatgpt_account_id": "space", "chatgpt_user_id": "seat",
        } });
        let token = format!("a.{}.b", engine.encode(says.to_string()));
        *p.providers.usage.lock().unwrap() = json!({
            "plan_type": "plus", "rate_limit": { "primary_window": { "used_percent": 5 } },
        });
        let of = |account: &str| {
            let auth = json!({ "tokens": { "access_token": token, "account_id": account } });
            auth.to_string()
        };
        let (mine, other) = (of("space"), of("other"));
        let state = &p.w.state;
        let mine = subscriptions::identify(state, p.w.company, "openai", &mine).await;
        let mine = mine.unwrap();
        assert!(mine.is_verified);
        assert_eq!(mine.plan.as_deref(), Some("plus"));
        // It works for another workspace than it says.
        let other = subscriptions::identify(state, p.w.company, "openai", &other).await;
        assert!(!other.unwrap().is_verified);
    }

    #[tokio::test]
    async fn limits_are_only_of_plans_somebody_may_use() {
        let p = Plans::new().await;
        let told = p
            .asks(&p.ann, "GET", "costs/quota-windows", json!({}))
            .await
            .1;
        assert_eq!(told[0]["errorFamily"], "credentials_unavailable");
        p.connects(&p.ann, "hers", "personal", "anthropic").await;
        *p.providers.usage.lock().unwrap() = json!({ "five_hour": { "utilization": 12 } });
        let told = p
            .asks(&p.ann, "GET", "costs/quota-windows", json!({}))
            .await
            .1;
        assert_eq!(told[0]["windows"][0]["usedPercent"], 12.0, "{told}");
        assert_eq!(told[0]["accountLabel"], "hers");
        // Asked again soon, it is the same answer.
        let asked = *p.providers.asked.lock().unwrap();
        p.asks(&p.ann, "GET", "costs/quota-windows", json!({}))
            .await;
        assert_eq!(*p.providers.asked.lock().unwrap(), asked);
        let ben = p
            .asks(&p.ben, "GET", "costs/quota-windows", json!({}))
            .await
            .1;
        assert_eq!(ben.as_array().unwrap().len(), 2, "{ben}");
        assert!(!ben.to_string().contains("hers"));
    }

    /// A plan of ChatGPT that ran out.
    async fn ran_out() -> Plans {
        let p = Plans::new().await;
        p.connects(&p.ann, "hers", "personal", "openai").await;
        // Only one that has a folder of its own is used.
        let isolated = "UPDATE tool_connections SET config = \
             json_set(config, '$.aiIsolatedSubscription', json('true'))";
        p.w.run(isolated, &[]).await;
        let auth = json!({ "tokens": {
            "access_token": "old", "refresh_token": "once", "account_id": "space",
        } });
        let provider = crate::services::secrets::global_provider(&p.w.state.config).unwrap();
        let company = p.w.company.to_string();
        let sealed = provider.encrypt(&company, &auth.to_string()).unwrap();
        p.w.run("UPDATE company_secrets SET ciphertext = ?", &[&sealed])
            .await;
        *p.providers.ran_out.lock().unwrap() = "old".to_owned();
        *p.providers.usage.lock().unwrap() = json!({
            "rate_limit": { "primary_window": { "used_percent": 5 } },
        });
        p
    }

    async fn limits_of(p: &Plans) -> Value {
        let told = p
            .asks(&p.ann, "GET", "costs/quota-windows", json!({}))
            .await;
        told.1[0].clone()
    }

    async fn saved_by(p: &Plans) -> Value {
        let sealed: String = sqlx::query_scalar("SELECT ciphertext FROM company_secrets")
            .fetch_one(p.w.state.store.pool())
            .await
            .unwrap();
        let provider = crate::services::secrets::global_provider(&p.w.state.config).unwrap();
        let saved = provider.decrypt(&p.w.company.to_string(), &sealed).unwrap();
        serde_json::from_str(&saved).unwrap()
    }

    #[tokio::test]
    async fn the_server_ends_after_a_renewal_that_nobody_waits_for() {
        let p = ran_out().await;
        let given = json!({ "access_token": "new", "refresh_token": "next" });
        p.providers.given.lock().unwrap().push(given);
        *p.providers.takes.lock().unwrap() = std::time::Duration::from_secs(2);
        let has_begun = async {
            while p.providers.exchanged.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            told = limits_of(&p) => panic!("it should still wait: {told}"),
            () = has_begun => {}
        }
        assert_eq!(saved_by(&p).await["tokens"]["refresh_token"], "once");
        crate::services::github_renewal::finish().await;
        assert_eq!(saved_by(&p).await["tokens"]["refresh_token"], "next");
    }

    #[tokio::test]
    async fn a_sign_in_that_ran_out_is_renewed_and_kept() {
        let p = ran_out().await;
        let given = json!({ "access_token": "new", "refresh_token": "next" });
        p.providers.given.lock().unwrap().push(given);
        let (told, too) = tokio::join!(limits_of(&p), limits_of(&p));
        for told in [&told, &too] {
            assert_eq!(told["windows"][0]["usedPercent"], 5.0, "{told}");
        }
        assert_eq!(*p.providers.exchanged.lock().unwrap(), ["once"]);
        assert_eq!(limits_of(&p).await["accountKey"], told["accountKey"]);
        assert_eq!(
            saved_by(&p).await["tokens"],
            json!({ "access_token": "new", "refresh_token": "next", "account_id": "space" })
        );
    }

    #[tokio::test]
    async fn a_sign_in_is_not_taken_from_a_run() {
        let p = ran_out().await;
        let company = p.w.company.to_string();
        let run = "INSERT INTO heartbeat_runs (id, company_id, agent_id, status, created_at, \
                   updated_at, context_snapshot) VALUES (?, ?, ?, 'running', ?, ?, ?)";
        let at = "2026-01-01T00:00:00Z";
        let grant: String = sqlx::query_scalar("SELECT id FROM connection_grants")
            .fetch_one(p.w.state.store.pool())
            .await
            .unwrap();
        let about = json!({ "aiConnection": { "grantId": grant } }).to_string();
        let (id, writer) = (Uuid::new_v4().to_string(), p.w.writer.to_string());
        p.w.run(run, &[&id, &company, &writer, at, at, &about])
            .await;
        assert_eq!(limits_of(&p).await["errorFamily"], "provider_unavailable");
        assert!(p.providers.exchanged.lock().unwrap().is_empty());
        // It was called off, and its program ends just now.
        let end = "UPDATE heartbeat_runs SET status = 'cancelled'";
        p.w.run(end, &[]).await;
        let lent = crate::services::plan_renewal::Lent::of(&grant);
        p.w.state.plan_limits.forget();
        assert_eq!(limits_of(&p).await["errorFamily"], "provider_unavailable");
        drop(lent);
        // One that broke off may have left a newer one.
        let end = "UPDATE heartbeat_runs SET status = 'failed', finished_at = ?";
        let just_now = paperclip_db::fmt_time(paperclip_domain::now());
        p.w.run(end, &[&just_now]).await;
        p.w.state.plan_limits.forget();
        assert_eq!(limits_of(&p).await["errorFamily"], "provider_unavailable");
        assert!(p.providers.exchanged.lock().unwrap().is_empty());
        // It is over, but nobody can renew this one.
        p.w.run("UPDATE heartbeat_runs SET status = 'succeeded'", &[])
            .await;
        p.w.state.plan_limits.forget();
        assert_eq!(
            limits_of(&p).await["errorFamily"],
            "authentication_required"
        );
        assert_eq!(p.providers.exchanged.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn viewers_look_and_change_nothing() {
        let p = Plans::new().await;
        let viewer = "UPDATE company_memberships SET membership_role = 'viewer'";
        p.w.run(viewer, &[]).await;
        let told = p.told(&p.ben).await;
        assert_eq!(told["canRefresh"], false);
        let looked = p.asks(&p.ben, "POST", "costs/subscriptions/refresh", json!({}));
        assert_eq!(looked.await.0, 403);
        let at = format!("costs/subscriptions/{}", Uuid::new_v4());
        assert_eq!(
            p.asks(&p.ben, "PATCH", &at, price(0, json!({}))).await.0,
            403
        );
        let at = format!("/api/companies/{}/costs/subscriptions", p.w.company);
        assert_eq!(asks(&p.w, None, ("GET", &at), json!({})).await.0, 401);
    }
}
