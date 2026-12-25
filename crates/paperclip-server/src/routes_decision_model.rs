//! The model that answers small questions for the server (W4-25; TS
//! `routes/decision-models.ts`). Plan:
//! `docs/plans/parity/w4-25-decision-model.md`.

use std::collections::{BTreeSet, HashMap};

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::decision_model::{DecisionSettings, NewDecisionSettings};
use paperclip_db::resource_visibility::ReadScope;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_ai_connections::{
    AiPrincipal, active_role, ai_guard, canonical_uuid, company_path_uuid, stampable,
    visible_accounts,
};
use crate::routes_issues::{parse_cost_limit, parse_cost_report_range};
use crate::routes_privacy::note_change;
use crate::services::authorization::require_read_scope;
use crate::services::decision_model::{TEST_FEATURE, TEST_REQUEST, availability, decide, usable};
use crate::services::decision_provider::DecisionProvider;
use crate::services::shared_account::{Unavailable, refused};
use crate::services::trust_preset::agent_has_standard_trust;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> Router<AppState> {
    let path = "/api/companies/{companyId}/decision-model";
    Router::new()
        .route(path, get(settings).put(configure))
        .route(&format!("{path}/availability"), get(available))
        .route(&format!("{path}/test"), post(test))
        .route(&format!("{path}/history"), get(history))
}

/// A person of the company, never an agent.
pub(crate) async fn person_of(
    state: &AppState,
    actor: &Actor,
    company: &str,
) -> Result<(Uuid, AiPrincipal), ApiError> {
    let company = company_path_uuid(company)?;
    actor.require_company(company)?;
    actor.require_board()?;
    let person = ai_guard(&state.store, actor, company, false).await?;
    Ok((company, person))
}

/// A person who may manage connections. Asking costs the company money.
pub(crate) async fn manager_of(
    state: &AppState,
    actor: &Actor,
    company: &str,
) -> Result<(Uuid, String), ApiError> {
    let (company, found) = person_of(state, actor, company).await?;
    if !found.manager {
        return Err(ApiError::forbidden(
            "Manage connections permission is required",
        ));
    }
    Ok((company, found.person))
}

fn settings_json(company: Uuid, settings: Option<&DecisionSettings>) -> Value {
    let Some(settings) = settings else {
        return json!({
            "companyId": company, "enabled": false, "allowBackground": true,
            "connectionId": null, "grantId": null, "provider": null, "model": null,
        });
    };
    json!({
        "companyId": company,
        "enabled": settings.enabled,
        "allowBackground": settings.allow_background,
        "connectionId": settings.account.map(|account| account.0),
        "grantId": settings.account.map(|account| account.1),
        "provider": settings.provider,
        "model": settings.model,
        "updatedAt": settings.updated_at,
    })
}

async fn settings(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
) -> Answer {
    let (company, found) = person_of(&state, &actor, &company).await?;
    if !found.manager {
        let nothing = json!({ "canManage": false, "settings": null, "choices": [] });
        return Ok(Json(nothing));
    }
    let settings = state.store.decision_settings(company).await?;
    let mut choices = visible_accounts(&state.store, company, &found.person).await?;
    choices.retain_mut(|one| {
        let word = |name: &str| one[name].as_str().unwrap_or_default();
        let provider = DecisionProvider::of(word("provider"), word("method"), one.get("routing"));
        let provider = provider.filter(|_| one["ownership"] == "shared");
        if let Some(provider) = provider {
            one["decisionModel"] = json!(provider.model());
        }
        provider.is_some()
    });
    Ok(Json(json!({
        "canManage": true,
        "settings": settings_json(company, settings.as_ref()),
        "choices": choices,
    })))
}

struct Wanted {
    enabled: bool,
    account: Option<(Uuid, Uuid)>,
    allow_background: Option<bool>,
}

fn wanted(body: &Value) -> Result<Wanted, ApiError> {
    let invalid = |name: &str| ApiError::validation(format!("{name} is not valid"));
    let id = |name: &str| match body.get(name) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => canonical_uuid(id).map(Some).ok_or_else(|| invalid(name)),
        _ => Err(invalid(name)),
    };
    let enabled = body["enabled"]
        .as_bool()
        .ok_or_else(|| invalid("enabled"))?;
    let allow_background = match body.get("allowBackground") {
        None => None,
        Some(allow) => Some(allow.as_bool().ok_or_else(|| invalid("allowBackground"))?),
    };
    let (connection, grant) = (id("connectionId")?, id("grantId")?);
    if connection.is_some() != grant.is_some() || (enabled && connection.is_none()) {
        return Err(ApiError::validation(
            "Select a connection before enabling decisions",
        ));
    }
    Ok(Wanted {
        enabled,
        account: connection.zip(grant),
        allow_background,
    })
}

async fn configure(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let (company, person) = manager_of(&state, &actor, &company).await?;
    let wanted = wanted(&body)?;
    let store = &state.store;
    // It can always be turned off, also when its connection is broken.
    let is_off = match wanted.account.filter(|_| !wanted.enabled) {
        Some(account) => {
            let off = store.turn_off_decisions(company, account, wanted.allow_background);
            off.await?
        }
        None => false,
    };
    if !is_off {
        let model = match wanted.account {
            Some(account) => {
                let (_, provider) = usable(store, (company, &person), account)
                    .await?
                    .map_err(refused)?;
                Some((provider.id(), provider.model()))
            }
            None => None,
        };
        let new = NewDecisionSettings {
            enabled: wanted.enabled,
            allow_background: wanted.allow_background,
            account: wanted.account,
            model,
        };
        store.save_decision_settings(company, &new).await?;
    }
    let settings = store.decision_settings(company).await?;
    let shown = settings_json(company, settings.as_ref());
    let on = ("company", company);
    note_change(
        &state,
        &actor,
        company,
        "decision_model.configured",
        on,
        &shown,
    )
    .await;
    Ok(Json(shown))
}

/// Whether an agent can ask in its run, for the person that it works for.
async fn available_to(
    state: &AppState,
    actor: &Actor,
    (company, agent, run): (Uuid, Uuid, Option<Uuid>),
) -> Result<Option<Unavailable>, ApiError> {
    let store = &state.store;
    let denied = Ok(Some(Unavailable::AccessDenied));
    // Whether it is on comes first, as in TS.
    let on = store.decision_settings(company).await?;
    let on = on.filter(|settings| settings.account.is_some());
    match on {
        None => return Ok(Some(Unavailable::NotConfigured)),
        Some(settings) if !settings.enabled => return Ok(Some(Unavailable::Disabled)),
        Some(_) => {}
    }
    let Some(run) = run else {
        return denied;
    };
    let found = store.get_run_context(company, run).await?;
    let found = found.filter(|found| found.agent_id == agent && found.status == "running");
    let Some(found) = found else {
        return denied;
    };
    let person = found.responsible_user_id.filter(|person| stampable(person));
    let Some(person) = person else {
        return Ok(Some(Unavailable::ResponsibleUserMissing));
    };
    if active_role(store, company, &person).await?.is_none() {
        return denied;
    }
    let may = match found.issue_id {
        Some(issue) => {
            let scope = require_read_scope(actor)?;
            let ids = BTreeSet::from([issue]);
            let readable = store.readable_issue_ids(company, &scope, &ids).await?;
            readable.contains(&issue)
        }
        None => agent_has_standard_trust(store, company, agent, Some(run)).await?,
    };
    if !may {
        return denied;
    }
    if let Some(why) = availability(store, company, &person).await? {
        return Ok(Some(why));
    }
    // The connection is also to be given to the agent, or to all.
    let connection = store.decision_settings(company).await?;
    let connection = connection.and_then(|settings| settings.account);
    let Some((connection, _)) = connection else {
        return Ok(Some(Unavailable::NotConfigured));
    };
    let given = store.list_installs_for_agent_scope(company, agent).await?;
    let is_given = given.iter().any(|one| one.connection_id == connection);
    Ok((!is_given).then_some(Unavailable::AccessDenied))
}

async fn available(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
) -> Answer {
    let why = match &actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => {
            let company = company_path_uuid(&company)?;
            actor.require_company(company)?;
            available_to(&state, &actor, (company, *agent_id, *run_id)).await?
        }
        _ => {
            let (company, found) = person_of(&state, &actor, &company).await?;
            availability(&state.store, company, &found.person).await?
        }
    };
    Ok(Json(match why {
        None => json!({ "available": true }),
        Some(why) => json!({ "available": false, "reason": why.code() }),
    }))
}

/// Ask what is always asked here. The caller cannot say what, with which
/// model or for whom.
async fn test(State(state): State<AppState>, actor: Actor, Path(company): Path<String>) -> Answer {
    let (company, person) = manager_of(&state, &actor, &company).await?;
    let whose = (company, person.as_str());
    let done = decide(&state, &actor, whose, TEST_FEATURE, &TEST_REQUEST);
    done.await.map(Json)
}

/// Which part of a history is asked for, and who asks.
pub(crate) struct Past {
    pub(crate) company: Uuid,
    from: Option<String>,
    to: Option<String>,
    pub(crate) limit: usize,
    pub(crate) scope: ReadScope,
}

impl Past {
    pub(crate) fn range(&self) -> (Option<&str>, Option<&str>) {
        (self.from.as_deref(), self.to.as_deref())
    }
}

/// People of the company may see what was asked, and agents that it trusts.
pub(crate) async fn past(
    state: &AppState,
    actor: &Actor,
    company: &str,
    query: &HashMap<String, String>,
) -> Result<Past, ApiError> {
    let company = match actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => {
            let company = company_path_uuid(company)?;
            actor.require_company(company)?;
            if !agent_has_standard_trust(&state.store, company, *agent_id, *run_id).await? {
                return Err(ApiError::forbidden("Forbidden"));
            }
            company
        }
        _ => person_of(state, actor, company).await?.0,
    };
    // Unlike in the reports of costs, no bounds are all that there is, as in TS.
    let is_bound = ["period", "from", "to"]
        .iter()
        .any(|key| query.contains_key(*key));
    let (from, to) = match is_bound {
        true => parse_cost_report_range(query, paperclip_domain::now())?,
        false => (None, None),
    };
    Ok(Past {
        company,
        from,
        to,
        limit: parse_cost_limit(query)?,
        scope: require_read_scope(actor)?,
    })
}

async fn history(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    let past = past(&state, &actor, &company, &query).await?;
    let store = &state.store;
    let found = store.decision_history(past.company, past.range(), past.limit, &past.scope);
    Ok(Json(json!(found.await?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_ai_connections::tests::{create_state, person, post, session_board, shared};
    use crate::services::decision_model::close_forgotten;
    use crate::services::decision_provider::tests::from_openai;
    use crate::services::model_http::tests::Canned;
    use crate::services::model_http::{Lost, Reply};
    use paperclip_db::budgets::{BudgetChange, LIFETIME, Scope};
    use std::sync::Arc;

    struct Office {
        state: AppState,
        fake: Arc<Canned>,
        company: Uuid,
        owner: Actor,
        connection: String,
        grant: String,
    }

    impl Office {
        async fn new(reply: Result<Reply, Lost>) -> Self {
            let (mut state, _keys, company) = create_state(Ok(())).await;
            let fake = Canned::new(reply);
            state.model_http = fake.clone();
            let owner = person(&state, company, "o@example.com", "owner").await;
            let owner = session_board(owner, company);
            let saved = post(&state, owner.clone(), company, shared("sk-shared")).await;
            let saved = saved.unwrap();
            let id = |name: &str| saved[name].as_str().unwrap().to_owned();
            Self {
                connection: id("connectionId"),
                grant: id("grantId"),
                state,
                fake,
                company,
                owner,
            }
        }

        fn at(&self) -> (State<AppState>, Path<String>) {
            (State(self.state.clone()), Path(self.company.to_string()))
        }

        fn chosen(&self, enabled: bool) -> Value {
            json!({ "enabled": enabled, "connectionId": self.connection, "grantId": self.grant })
        }

        async fn set(&self, actor: &Actor, body: Value) -> Result<Value, ApiError> {
            let (state, path) = self.at();
            let done = configure(state, actor.clone(), path, Json(body)).await;
            done.map(|Json(found)| found)
        }

        async fn try_it(&self, actor: &Actor) -> Result<Value, ApiError> {
            let (state, path) = self.at();
            let done = test(state, actor.clone(), path).await;
            done.map(|Json(found)| found)
        }

        async fn why_not(&self, actor: &Actor) -> Value {
            let (state, path) = self.at();
            let found = available(state, actor.clone(), path).await;
            found.unwrap().0["reason"].clone()
        }

        async fn past(&self) -> Vec<Value> {
            let (state, path) = self.at();
            let found = history(state, self.owner.clone(), path, Query(HashMap::new())).await;
            found.unwrap().0.as_array().unwrap().clone()
        }

        async fn sql(&self, sql: &'static str) {
            sqlx::query(sql)
                .execute(self.state.store.pool())
                .await
                .unwrap();
        }

        async fn one(&self, sql: &'static str) -> String {
            sqlx::query_scalar(sql)
                .fetch_one(self.state.store.pool())
                .await
                .unwrap()
        }

        fn sent(&self) -> usize {
            self.fake.count()
        }
    }

    fn well() -> Result<Reply, Lost> {
        Ok(Reply {
            status: 200,
            request_id: Some("r-1".to_owned()),
            body: from_openai(),
        })
    }

    #[tokio::test]
    async fn a_manager_chooses_a_shared_connection_and_tests_it() {
        let o = Office::new(well()).await;
        let (state, path) = o.at();
        let found = settings(state, o.owner.clone(), path).await.unwrap().0;
        assert_eq!(found["settings"]["enabled"], false);
        assert_eq!(found["settings"]["allowBackground"], true);
        assert_eq!(found["choices"][0]["decisionModel"], "gpt-6-luna");
        assert_eq!(o.why_not(&o.owner).await, "not_configured");
        assert_eq!(
            o.try_it(&o.owner).await.unwrap(),
            json!({ "status": "unavailable", "reason": "not_configured" })
        );

        let mut body = o.chosen(true);
        body["allowBackground"] = json!(false);
        let saved = o.set(&o.owner, body).await.unwrap();
        assert_eq!(saved["model"], "gpt-6-luna");
        // It is kept when it is not named.
        let saved = o.set(&o.owner, o.chosen(true)).await.unwrap();
        assert_eq!(saved["allowBackground"], false);
        assert_eq!(o.why_not(&o.owner).await, Value::Null);
        assert_eq!(o.sent(), 0);

        let done = o.try_it(&o.owner).await.unwrap();
        assert_eq!(done["status"], "succeeded");
        assert_eq!(done["answers"]["team"]["choice"], "billing");
        assert_eq!(done["usage"]["costCents"], "0.0012300");
        let sent = o.fake.seen.lock().unwrap()[0].credential.clone();
        assert_eq!(sent, Some(("authorization", "Bearer sk-shared".to_owned())));

        let past = o.past().await;
        assert_eq!(past.len(), 1);
        assert_eq!(past[0]["id"], done["invocationId"]);
        // What was long ago is there too, unless a time is named.
        o.sql("UPDATE decision_invocations SET started_at = '2020-01-01T00:00:00.000Z'")
            .await;
        assert_eq!(o.past().await.len(), 1);
        for (key, value, count) in [
            ("period", "month", 0),
            ("from", "2019-01-01", 1),
            ("to", "2019-01-01", 0),
        ] {
            let (state, path) = o.at();
            let query = Query(HashMap::from([(key.to_owned(), value.to_owned())]));
            let found = history(state, o.owner.clone(), path, query).await;
            assert_eq!(found.unwrap().0.as_array().unwrap().len(), count, "{key}");
        }
        assert_eq!(past[0]["status"], "succeeded");
        assert_eq!(past[0]["feature"], TEST_FEATURE);
        assert_eq!(past[0]["userName"], "P");
        assert_eq!(past[0]["costCents"], "0.0012300");
        // The cost is booked for the person, and nothing of what was asked.
        let booked = o
            .one("SELECT usage_kind || ' ' || provider || ' ' || billing_type || ' ' || CAST(amount_sub_cents AS TEXT) FROM cost_events")
            .await;
        assert_eq!(booked, "decision openai metered_api 12300");
        let state = o.one("SELECT state FROM budget_reservations").await;
        assert_eq!(state, "settled");
    }

    #[tokio::test]
    async fn only_a_manager_sees_changes_or_tests_it() {
        let o = Office::new(well()).await;
        let member = person(&o.state, o.company, "m@example.com", "member").await;
        let member = session_board(member, o.company);
        let (state, path) = o.at();
        let found = settings(state, member.clone(), path).await.unwrap().0;
        assert_eq!(
            found,
            json!({ "canManage": false, "settings": null, "choices": [] })
        );
        for done in [
            o.set(&member, o.chosen(true)).await,
            o.try_it(&member).await,
        ] {
            assert_eq!(done.unwrap_err().status().as_u16(), 403);
        }
        for body in [
            json!({ "enabled": true, "connectionId": null, "grantId": null }),
            json!({ "enabled": false, "connectionId": o.connection, "grantId": null }),
            json!({ "enabled": false }),
            json!({ "enabled": "yes", "connectionId": null, "grantId": null }),
        ] {
            let done = o.set(&o.owner, body).await;
            assert_eq!(done.unwrap_err().status().as_u16(), 422);
        }
        // Others in the company can still ask whether it is there.
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        assert_eq!(o.why_not(&member).await, Value::Null);
    }

    #[tokio::test]
    async fn nothing_is_sent_when_something_is_wrong() {
        let o = Office::new(well()).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        for (broken, mended, why) in [
            (
                "UPDATE connection_grants SET status = 'revoked'",
                "UPDATE connection_grants SET status = 'active'",
                "connection_unavailable",
            ),
            (
                "UPDATE tool_connections SET enabled = 0",
                "UPDATE tool_connections SET enabled = 1",
                "connection_unavailable",
            ),
            (
                "UPDATE company_secrets SET status = 'disabled'",
                "UPDATE company_secrets SET status = 'active'",
                "connection_unavailable",
            ),
            (
                "UPDATE company_decision_models SET model = 'older'",
                "UPDATE company_decision_models SET model = 'gpt-6-luna'",
                "incompatible_connection",
            ),
            (
                "UPDATE companies SET status = 'paused'",
                "UPDATE companies SET status = 'active'",
                "budget_blocked",
            ),
        ] {
            o.sql(broken).await;
            let done = o.try_it(&o.owner).await.unwrap();
            assert_eq!(done["reason"], why, "{broken}");
            o.sql(mended).await;
        }
        assert_eq!(o.sent(), 0);
        assert!(o.past().await.is_empty());

        // The company has a limit, and the first question goes over it.
        let limit = BudgetChange {
            cents: Some(1),
            ..BudgetChange::default()
        };
        let of = (Scope::Company, o.company, LIFETIME);
        let limit = o.state.store.set_budget(o.company, of, &limit, None);
        limit.await.unwrap();
        assert_eq!(o.try_it(&o.owner).await.unwrap()["status"], "succeeded");
        o.sql("UPDATE cost_events SET amount_sub_cents = 10000000")
            .await;
        let done = o.try_it(&o.owner).await.unwrap();
        assert_eq!(done["reason"], "budget_blocked");
        assert_eq!(o.sent(), 1);
    }

    #[tokio::test]
    async fn a_broken_connection_can_be_turned_off_but_not_chosen() {
        let o = Office::new(well()).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        o.sql("UPDATE connection_grants SET status = 'revoked'")
            .await;
        let done = o.set(&o.owner, o.chosen(true)).await;
        assert_eq!(done.unwrap_err().status().as_u16(), 422);
        let off = o.set(&o.owner, o.chosen(false)).await.unwrap();
        assert_eq!(off["enabled"], false);
        assert_eq!(off["model"], "gpt-6-luna");
        assert_eq!(o.why_not(&o.owner).await, "disabled");
        let none = json!({ "enabled": false, "connectionId": null, "grantId": null });
        let none = o.set(&o.owner, none).await.unwrap();
        assert_eq!([&none["provider"], &none["model"]], [&Value::Null; 2]);
    }

    #[tokio::test]
    async fn a_cost_that_nobody_knows_stays_open() {
        let o = Office::new(Err(Lost::TimedOut)).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        let done = o.try_it(&o.owner).await.unwrap();
        assert_eq!(done["status"], "failed");
        assert_eq!(done["errorCode"], "timeout");
        assert_eq!(done["usage"]["costCents"], Value::Null);
        let past = o.past().await;
        assert_eq!(past[0]["status"], "unknown");
        assert_eq!(past[0]["costStatus"], "unpriced");
        assert_eq!(past[0]["costCents"], Value::Null);
        assert_eq!(o.one("SELECT state FROM budget_reservations").await, "held");
    }

    #[tokio::test]
    async fn a_question_that_was_cut_off_is_closed_once() {
        let o = Office::new(well()).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        o.try_it(&o.owner).await.unwrap();
        let store = &o.state.store;
        let ago = time::Duration::seconds(-1);
        assert_eq!(close_forgotten(store, ago).await.unwrap(), 0);
        o.sql("DELETE FROM budget_reservations").await;
        o.sql("UPDATE decision_invocations SET status = 'running', cost_event_id = NULL")
            .await;
        o.sql("DELETE FROM cost_events").await;
        let old = time::Duration::seconds(120);
        assert_eq!(close_forgotten(store, old).await.unwrap(), 0);
        assert_eq!(close_forgotten(store, ago).await.unwrap(), 1);
        assert_eq!(close_forgotten(store, ago).await.unwrap(), 0);
        let past = o.past().await;
        assert_eq!(past[0]["errorCode"], "interrupted");
        assert_eq!(past[0]["status"], "unknown");
        assert_eq!(o.sent(), 1);
    }
}
