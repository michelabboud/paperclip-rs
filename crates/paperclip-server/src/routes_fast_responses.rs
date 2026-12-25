//! The model that writes short acknowledgements (W4-23; TS
//! `routes/fast-responses.ts`). Plan:
//! `docs/plans/parity/w4-23-fast-responses.md`.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::fast_responses::{FastSettings, NewFastSettings};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::config::{Config, FAST_RESPONSES_HIDDEN};
use crate::error::ApiError;
use crate::routes_ai_connections::{canonical_uuid, visible_accounts};
use crate::routes_decision_model::{manager_of, past, person_of};
use crate::routes_privacy::note_change;
use crate::services::fast_responses as fast;
use crate::services::model_http::NoCatalog;
use crate::services::shared_account::refused;
use crate::services::text_models::models_of;
use crate::services::text_provider::Route;

type Answer = Result<Json<Value>, ApiError>;

const MOST_MODEL: usize = 256;

pub fn routes() -> Router<AppState> {
    let path = "/api/companies/{companyId}/fast-response";
    Router::new()
        .route(path, get(settings).put(configure))
        .route(&format!("{path}/models"), get(models))
        .route(&format!("{path}/availability"), get(available))
        .route(&format!("{path}/test"), post(test))
        .route(&format!("{path}/history"), get(history))
}

/// Who runs the instance chooses the model, not the company.
pub(crate) fn is_operators(config: &Config) -> bool {
    config.cloud_managed || config.general_hidden_fields.contains(FAST_RESPONSES_HIDDEN)
}

/// A person who may change it or spend money on it.
async fn editor_of(
    state: &AppState,
    actor: &Actor,
    company: &str,
) -> Result<(Uuid, String), ApiError> {
    person_of(state, actor, company).await?;
    if is_operators(&state.config) {
        let words = match state.config.cloud_managed {
            true => "Fast responses are managed by Paperclip Cloud on this instance",
            false => {
                "Fast response configuration is managed by the hosting operator on this instance"
            }
        };
        let code = "settings_operator_managed";
        let details = json!({ "code": code });
        return Err(ApiError::detailed(
            StatusCode::FORBIDDEN,
            words,
            code,
            details,
        ));
    }
    manager_of(state, actor, company).await
}

fn settings_json(company: Uuid, settings: Option<&FastSettings>) -> Value {
    let Some(settings) = settings else {
        return json!({
            "companyId": company, "enabled": false, "allowSponsored": true,
            "connectionId": null, "grantId": null, "provider": null, "model": null,
        });
    };
    json!({
        "companyId": company,
        "enabled": settings.enabled,
        "allowSponsored": settings.allow_sponsored,
        "connectionId": settings.account.map(|account| account.0),
        "grantId": settings.account.map(|account| account.1),
        "provider": settings.provider,
        "model": settings.model,
        "updatedAt": settings.updated_at,
    })
}

/// The shared connections with a key of the provider.
async fn choices(state: &AppState, company: Uuid, person: &str) -> Result<Vec<Value>, ApiError> {
    let mut choices = visible_accounts(&state.store, company, person).await?;
    choices.retain(|one| one["ownership"] == "shared" && one["method"] == "api_key");
    Ok(choices)
}

async fn settings(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
) -> Answer {
    let (company, found) = person_of(&state, &actor, &company).await?;
    let is_operators = is_operators(&state.config);
    if is_operators || !found.manager {
        let mut nothing = json!({ "canManage": false, "settings": null, "choices": [] });
        if state.config.cloud_managed {
            nothing["managedByCloud"] = json!(true);
        }
        return Ok(Json(nothing));
    }
    let settings = state.store.fast_settings(company).await?;
    Ok(Json(json!({
        "canManage": true,
        "settings": settings_json(company, settings.as_ref()),
        "choices": choices(&state, company, &found.person).await?,
    })))
}

struct Wanted {
    enabled: bool,
    account: Option<(Uuid, Uuid)>,
    model: Option<String>,
    allow_sponsored: bool,
}

fn wanted(body: &Value) -> Result<Wanted, ApiError> {
    const KNOWN: [&str; 5] = [
        "enabled",
        "connectionId",
        "grantId",
        "model",
        "allowSponsored",
    ];
    let invalid = |name: &str| ApiError::validation(format!("{name} is not valid"));
    let body = body.as_object().ok_or_else(|| invalid("body"))?;
    if let Some(odd) = body.keys().find(|key| !KNOWN.contains(&key.as_str())) {
        return Err(invalid(odd));
    }
    let id = |name: &str| match body.get(name) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => canonical_uuid(id).map(Some).ok_or_else(|| invalid(name)),
        _ => Err(invalid(name)),
    };
    let enabled = body.get("enabled").and_then(Value::as_bool);
    let enabled = enabled.ok_or_else(|| invalid("enabled"))?;
    let allow_sponsored = match body.get("allowSponsored") {
        None => true,
        Some(allow) => allow.as_bool().ok_or_else(|| invalid("allowSponsored"))?,
    };
    let model = match body.get("model") {
        Some(Value::Null) => None,
        Some(Value::String(model)) => {
            let model = model.trim();
            if model.is_empty() || model.encode_utf16().count() > MOST_MODEL {
                return Err(invalid("model"));
            }
            Some(model.to_owned())
        }
        _ => return Err(invalid("model")),
    };
    let (connection, grant) = (id("connectionId")?, id("grantId")?);
    let is_whole = connection.is_some() && model.is_some();
    if connection.is_some() != grant.is_some() || (enabled && !is_whole) {
        return Err(ApiError::validation(
            "Choose a connection and model before enabling fast responses",
        ));
    }
    Ok(Wanted {
        enabled,
        account: connection.zip(grant),
        model,
        allow_sponsored,
    })
}

async fn configure(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let (company, person) = editor_of(&state, &actor, &company).await?;
    let wanted = wanted(&body)?;
    let store = &state.store;
    let old = store.fast_settings(company).await?;
    // It can always be turned off, also when its connection is broken.
    let is_off = !wanted.enabled && old.is_some_and(|old| old.account == wanted.account);
    let provider = match wanted.account {
        _ if is_off => None,
        None => Some(None),
        Some(account) => {
            let found = fast::usable(store, (company, &person), account).await?;
            let (_, route) = found.map_err(refused)?;
            Some(Some(route.provider))
        }
    };
    let new = NewFastSettings {
        enabled: wanted.enabled,
        account: wanted.account,
        provider: provider.as_ref().map(Option::as_deref),
        model: wanted.model.as_deref(),
        allow_sponsored: wanted.allow_sponsored,
    };
    store.save_fast_settings(company, &new).await?;
    let settings = store.fast_settings(company).await?;
    let shown = settings_json(company, settings.as_ref());
    let on = ("company", company);
    let action = "fast_response.configured";
    note_change(&state, &actor, company, action, on, &shown).await;
    Ok(Json(shown))
}

async fn models(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    let (company, person) = editor_of(&state, &actor, &company).await?;
    let choices = choices(&state, company, &person).await?;
    let wanted = query.get("connectionId").map_or("", String::as_str);
    let choice = choices.iter().find(|one| one["id"] == wanted);
    let choice = choice.ok_or_else(|| ApiError::forbidden("Forbidden"))?;
    let route = Route {
        provider: choice["provider"].as_str().unwrap_or_default().to_owned(),
        routing: choice.get("routing").filter(|one| !one.is_null()).cloned(),
    };
    if let Some(models) = models_of(&route) {
        return Ok(Json(Value::Array(models)));
    }
    // Anybody may read that list, so no credential goes with it.
    let models = state.model_http.clone().catalog().await;
    models.map(|all| Json(Value::Array(all))).map_err(|why| {
        let (status, code) = match why {
            NoCatalog::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "openrouter_catalog_unavailable",
            ),
            NoCatalog::Refused => (StatusCode::BAD_GATEWAY, "openrouter_catalog_error"),
        };
        let words = "Could not load OpenRouter models. Retry or enter a model ID manually.";
        ApiError::detailed(status, words, code, json!({ "code": code }))
    })
}

async fn available(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
) -> Answer {
    let (company, found) = person_of(&state, &actor, &company).await?;
    let why = fast::availability(&state, (company, &found.person)).await?;
    Ok(Json(match why {
        None => json!({ "available": true }),
        Some(why) => json!({ "available": false, "reason": why }),
    }))
}

/// Write what is always written here. The caller cannot say what for.
async fn test(State(state): State<AppState>, actor: Actor, Path(company): Path<String>) -> Answer {
    let (company, person) = editor_of(&state, &actor, &company).await?;
    fast::test(&state, &actor, (company, &person))
        .await
        .map(Json)
}

async fn history(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    let past = past(&state, &actor, &company, &query).await?;
    let store = &state.store;
    let found = store.fast_history(past.company, past.range(), past.limit, &past.scope);
    Ok(Json(json!(found.await?)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::routes_ai_connections::tests::{create_state, person, post, session_board, shared};
    use crate::services::model_http::tests::Canned;
    use crate::services::model_http::{
        CatalogFuture, Lost, ModelCall, ModelFuture, ModelHttp, Reply,
    };
    use std::sync::Arc;

    const ACK: &str = "I will look at the border around the settings panel.";

    pub(crate) struct Office {
        pub state: AppState,
        pub fake: Arc<Canned>,
        pub company: Uuid,
        pub owner: Actor,
        connection: String,
        grant: String,
    }

    impl Office {
        pub(crate) async fn new(reply: Result<Reply, Lost>) -> Self {
            let (mut state, _keys, company) = create_state(Ok(())).await;
            let fake = Canned::new(reply);
            state.model_http = fake.clone();
            let owner = person(&state, company, "o@example.com", "owner").await;
            let owner = session_board(owner, company);
            let mut body = shared("sk-shared");
            body["allAgents"] = json!(true);
            let saved = post(&state, owner.clone(), company, body).await;
            let saved = saved.unwrap();
            let id = |name: &str| saved[name].as_str().unwrap().to_owned();
            let office = Self {
                connection: id("connectionId"),
                grant: id("grantId"),
                state,
                fake,
                company,
                owner,
            };
            office.flag(true).await;
            office
        }

        pub(crate) async fn flag(&self, on: bool) {
            let on = json!({ "enableFastResponses": on });
            let _ = self
                .state
                .store
                .set_instance_experimental(&on)
                .await
                .unwrap();
        }

        fn at(&self) -> (State<AppState>, Path<String>) {
            (State(self.state.clone()), Path(self.company.to_string()))
        }

        pub(crate) fn chosen(&self, enabled: bool) -> Value {
            json!({ "enabled": enabled, "connectionId": self.connection, "grantId": self.grant,
                    "model": " gpt-6-luna " })
        }

        async fn shown(&self, actor: &Actor) -> Value {
            let (state, path) = self.at();
            settings(state, actor.clone(), path).await.unwrap().0
        }

        pub(crate) async fn set(&self, actor: &Actor, body: Value) -> Result<Value, ApiError> {
            let (state, path) = self.at();
            let done = configure(state, actor.clone(), path, Json(body)).await;
            done.map(|Json(found)| found)
        }

        async fn listed(&self, connection: &str) -> Result<Value, ApiError> {
            let (state, path) = self.at();
            let query = HashMap::from([("connectionId".to_owned(), connection.to_owned())]);
            let done = models(state, self.owner.clone(), path, Query(query)).await;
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

        /// An agent, and a task for it.
        async fn task(&self) -> (Uuid, Uuid) {
            let store = &self.state.store;
            let kind = "process".parse().unwrap();
            let role = paperclip_domain::AgentRole::Engineer;
            let agent = store
                .create_agent(self.company, "Ada", role, &kind, &json!({}), None, false)
                .await
                .unwrap()
                .id;
            let new = paperclip_db::NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Settings".to_owned(),
                description: Some("Fix the border".to_owned()),
                priority: paperclip_domain::IssuePriority::Medium,
                assignee_agent_id: Some(agent),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            };
            let task = store.create_issue(self.company, new).await.unwrap().id;
            self.sql("UPDATE issues SET visibility = 'open', status = 'todo'")
                .await;
            (agent, task)
        }

        async fn said(&self, task: Uuid, text: &str) -> Uuid {
            let owner = crate::routes_issues::board_user_id(&self.owner);
            let store = &self.state.store;
            let said = store.create_comment(
                self.company,
                task,
                None,
                Some(&owner),
                None,
                text,
                None,
                None,
            );
            said.await.unwrap()
        }

        /// The owner wakes the agent, and what that starts is done.
        async fn wake(&self, agent: Uuid, body: Value) {
            let state = State(self.state.clone());
            let path = Path(agent.to_string());
            let body = Some(Json(body));
            let done = crate::routes_core::agent_wakeup(state, self.owner.clone(), path, body);
            assert_eq!(done.await.unwrap().0, StatusCode::ACCEPTED);
            let jobs = &self.state.workspace_jobs;
            jobs.close();
            jobs.wait().await;
            jobs.reopen();
        }

        async fn is_told(&self, task: Uuid) -> bool {
            let found = fast::guidance(&self.state.store, self.company, task).await;
            found.unwrap().is_some()
        }

        /// What stands on the task, by its origin.
        async fn stands(&self, task: Uuid, origin: &str) -> Vec<Value> {
            let mut all = self.state.store.list_comments(task).await.unwrap();
            all.retain(|one| one["origin"] == origin);
            all
        }

        pub(crate) async fn sql(&self, sql: &'static str) {
            sqlx::query(sql)
                .execute(self.state.store.pool())
                .await
                .unwrap();
        }

        pub(crate) async fn one(&self, sql: &'static str) -> String {
            sqlx::query_scalar(sql)
                .fetch_one(self.state.store.pool())
                .await
                .unwrap()
        }
    }

    /// Something happens while the model writes.
    struct Meanwhile(paperclip_db::Store, &'static str);

    impl ModelHttp for Meanwhile {
        fn send(self: Arc<Self>, _: ModelCall) -> ModelFuture {
            Box::pin(async move {
                sqlx::query(self.1).execute(self.0.pool()).await.unwrap();
                says(ACK)
            })
        }

        fn catalog(self: Arc<Self>) -> CatalogFuture {
            Box::pin(async { Err(NoCatalog::Unavailable) })
        }
    }

    pub(crate) fn says(text: &str) -> Result<Reply, Lost> {
        Ok(Reply {
            status: 200,
            request_id: None,
            body: json!({ "id": "r-1", "usage": { "input_tokens": 100, "output_tokens": 10 },
                "output": [{ "type": "message",
                             "content": [{ "type": "output_text", "text": text }] }] }),
        })
    }

    #[tokio::test]
    async fn a_manager_chooses_a_model_and_tests_it() {
        let o = Office::new(says(ACK)).await;
        let found = o.shown(&o.owner).await;
        assert_eq!(found["settings"]["enabled"], false);
        assert_eq!(found["settings"]["allowSponsored"], true);
        assert_eq!(found["choices"][0]["id"], o.connection);
        assert_eq!(o.why_not(&o.owner).await, "disabled");

        let listed = o.listed(&o.connection).await.unwrap();
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .any(|one| one["id"] == "gpt-6-luna")
        );
        assert_eq!(o.listed("other").await.unwrap_err().status().as_u16(), 403);

        let saved = o.set(&o.owner, o.chosen(true)).await.unwrap();
        assert_eq!(saved["model"], "gpt-6-luna");
        assert_eq!(saved["provider"], "openai");
        assert_eq!(o.why_not(&o.owner).await, Value::Null);
        assert_eq!(o.fake.count(), 0);

        let done = o.try_it(&o.owner).await.unwrap();
        assert_eq!(done["status"], "succeeded");
        assert_eq!(done["text"], ACK);
        // 100 tokens at 100 and 10 at 500, of which a cent has 10,000,000.
        assert_eq!(done["usage"]["costCents"], "0.0015000");
        {
            let seen = o.fake.seen.lock().unwrap();
            let key = Some(("authorization", "Bearer sk-shared".to_owned()));
            assert_eq!(seen[0].credential, key);
            assert_eq!(seen[0].body["model"], "gpt-6-luna");
            assert!(seen[0].timeout <= std::time::Duration::from_secs(3));
        }
        let past = o.past().await;
        assert_eq!(past.len(), 1);
        assert_eq!(past[0]["id"], done["invocationId"]);
        assert_eq!(past[0]["feature"], "settings.test");
        assert_eq!(past[0]["publicationStatus"], "test");
        assert_eq!(past[0]["status"], "succeeded");
        assert_eq!(past[0]["userName"], "P");
        assert_eq!(past[0]["costCents"], "0.0015000");
        let booked = o
            .one("SELECT usage_kind || ' ' || provider || ' ' || biller || ' ' || CAST(amount_sub_cents AS TEXT) FROM cost_events")
            .await;
        assert_eq!(booked, "fast_response openai openai 15000");
        let state = o.one("SELECT state FROM budget_reservations").await;
        assert_eq!(state, "settled");
    }

    #[tokio::test]
    async fn only_a_manager_sees_changes_or_tests_it() {
        let o = Office::new(says(ACK)).await;
        let member = person(&o.state, o.company, "m@example.com", "member").await;
        let member = session_board(member, o.company);
        let nothing = json!({ "canManage": false, "settings": null, "choices": [] });
        assert_eq!(o.shown(&member).await, nothing);
        for done in [
            o.set(&member, o.chosen(true)).await,
            o.try_it(&member).await,
        ] {
            assert_eq!(done.unwrap_err().status().as_u16(), 403);
        }
        for (name, value) in [
            ("model", Value::Null),
            ("model", json!(" ")),
            ("model", json!("a".repeat(257))),
            ("grantId", Value::Null),
            ("enabled", json!("yes")),
            ("allowSponsored", Value::Null),
            ("more", json!(1)),
        ] {
            let mut body = o.chosen(true);
            body[name] = value;
            let done = o.set(&o.owner, body).await;
            assert_eq!(done.unwrap_err().status().as_u16(), 422, "{name}");
        }
        assert_eq!(o.fake.count(), 0);
    }

    #[tokio::test]
    async fn who_runs_the_instance_can_keep_it() {
        for is_cloud in [true, false] {
            let mut o = Office::new(says(ACK)).await;
            let config = &mut o.state.config;
            if is_cloud {
                config.cloud_managed = true;
            } else {
                let hidden = FAST_RESPONSES_HIDDEN.to_owned();
                config.general_hidden_fields.insert(hidden);
            }
            let shown = o.shown(&o.owner).await;
            assert_eq!(shown["canManage"], false);
            assert_eq!(shown["managedByCloud"] == true, is_cloud);
            for done in [
                o.set(&o.owner, o.chosen(true)).await,
                o.listed(&o.connection).await,
                o.try_it(&o.owner).await,
            ] {
                assert_eq!(done.unwrap_err().status().as_u16(), 403);
            }
        }
    }

    #[tokio::test]
    async fn nothing_is_sent_when_something_is_wrong() {
        let o = Office::new(says(ACK)).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        o.flag(false).await;
        assert_eq!(o.why_not(&o.owner).await, "disabled");
        assert_eq!(o.try_it(&o.owner).await.unwrap()["reason"], "disabled");
        o.flag(true).await;
        for (broken, mended, why) in [
            (
                "UPDATE connection_grants SET status = 'revoked'",
                "UPDATE connection_grants SET status = 'active'",
                "connection_unavailable",
            ),
            (
                "UPDATE company_secrets SET status = 'disabled'",
                "UPDATE company_secrets SET status = 'active'",
                "connection_unavailable",
            ),
            (
                "UPDATE companies SET status = 'paused'",
                "UPDATE companies SET status = 'active'",
                "not_admitted",
            ),
        ] {
            o.sql(broken).await;
            let done = o.try_it(&o.owner).await.unwrap();
            assert_eq!(done["reason"], why, "{broken}");
            o.sql(mended).await;
        }
        assert_eq!(o.fake.count(), 0);
        let past = o.past().await;
        assert_eq!(past.len(), 4);
        for one in &past {
            assert_eq!(one["status"], "skipped");
            assert_eq!(one["publicationStatus"], "suppressed");
            assert_eq!(one["costStatus"], Value::Null);
        }
    }

    #[tokio::test]
    async fn a_broken_connection_can_be_turned_off_but_not_chosen() {
        let o = Office::new(says(ACK)).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        o.sql("UPDATE connection_grants SET status = 'revoked'")
            .await;
        let done = o.set(&o.owner, o.chosen(true)).await;
        assert_eq!(done.unwrap_err().status().as_u16(), 422);
        let off = o.set(&o.owner, o.chosen(false)).await.unwrap();
        assert_eq!(off["enabled"], false);
        assert_eq!(off["provider"], "openai");
        let none = json!({ "enabled": false, "connectionId": null, "grantId": null,
                           "model": null });
        let none = o.set(&o.owner, none).await.unwrap();
        assert_eq!([&none["provider"], &none["model"]], [&Value::Null; 2]);
    }

    #[tokio::test]
    async fn a_comment_is_acknowledged_once_in_the_name_of_the_agent() {
        let o = Office::new(says(ACK)).await;
        let (agent, task) = o.task().await;
        assert!(!o.is_told(task).await);
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        // One can come while the agent already works.
        assert!(o.is_told(task).await);
        o.said(task, "It is about the settings").await;
        o.sql("UPDATE issue_comments SET created_at = '2020-01-01T00:00:00.000Z'")
            .await;
        let said = o
            .said(task, "Fix it with password=hunter2hunter2 please")
            .await;
        let wake = json!({ "issueId": task, "commentId": said });
        o.wake(agent, wake.clone()).await;

        let shown = o.stands(task, "fast_response").await;
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["body"], ACK);
        assert_eq!(shown[0]["authorAgentId"], json!(agent));
        assert_eq!(shown[0]["fastResponseSourceCommentId"], json!(said));
        {
            let seen = o.fake.seen.lock().unwrap();
            let sent = seen[0].body["input"][1]["content"][0]["text"].as_str();
            let sent: Value = serde_json::from_str(sent.unwrap()).unwrap();
            assert_eq!(sent["agent"], "Ada");
            assert_eq!(sent["title"], "Settings");
            assert_eq!(sent["state"], "queued");
            assert_eq!(sent["recent"], json!(["It is about the settings"]));
            let message = sent["message"].as_str().unwrap();
            assert!(message.starts_with("Fix it"), "{message}");
            assert!(!message.contains("hunter2"), "{message}");
        }
        let past = o.past().await;
        assert_eq!(past[0]["feature"], "message");
        assert_eq!(past[0]["publicationStatus"], "published");
        assert_eq!(past[0]["status"], "succeeded");
        assert_eq!(past[0]["issueId"], json!(task));
        assert_eq!(past[0]["agentId"], json!(agent));
        let booked = o.one("SELECT agent_id || issue_id FROM cost_events").await;
        assert_eq!(booked, format!("{agent}{task}"));

        o.wake(agent, wake).await;
        assert_eq!(o.fake.count(), 1);
        o.flag(false).await;
        assert!(o.is_told(task).await);
    }

    #[tokio::test]
    async fn a_connection_is_only_used_for_agents_that_have_it() {
        let o = Office::new(says(ACK)).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        let (agent, task) = o.task().await;
        o.sql(
            "UPDATE tool_connection_installs SET target_type = 'agent', \
               target_id = '00000000-0000-7000-8000-000000000000'",
        )
        .await;
        let said = o.said(task, "Go on").await;
        o.wake(agent, json!({ "issueId": task, "commentId": said }))
            .await;
        assert_eq!(o.fake.count(), 0);
        assert_eq!(o.past().await[0]["errorCode"], "connection_unavailable");
        o.sql("UPDATE heartbeat_runs SET status = 'succeeded'")
            .await;
        o.sql("UPDATE tool_connection_installs SET target_id = (SELECT id FROM agents)")
            .await;
        let said = o.said(task, "And now").await;
        o.wake(agent, json!({ "issueId": task, "commentId": said }))
            .await;
        assert_eq!(o.stands(task, "fast_response").await.len(), 1);
    }

    #[tokio::test]
    async fn what_is_in_quarantine_is_not_sent_and_marks_the_text() {
        let trust = r#"{"preset":"low_trust_review","disposition":"quarantined"}"#;
        let o = Office::new(says(ACK)).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        let (agent, task) = o.task().await;
        let pool = o.state.store.pool();
        let marked = sqlx::query("UPDATE issues SET source_trust = ?").bind(trust);
        marked.execute(pool).await.unwrap();
        o.wake(agent, json!({ "issueId": task })).await;
        {
            let seen = o.fake.seen.lock().unwrap();
            let sent = seen[0].body["input"][1]["content"][0]["text"].as_str();
            let sent: Value = serde_json::from_str(sent.unwrap()).unwrap();
            for name in ["title", "message"] {
                let text = sent[name].as_str().unwrap();
                assert!(text.starts_with("[Quarantined"), "{text}");
                assert!(
                    !text.contains("border") && !text.contains("Settings"),
                    "{text}"
                );
            }
        }
        let mark = o.one("SELECT source_trust FROM issue_comments").await;
        assert_eq!(mark, trust);
    }

    #[tokio::test]
    async fn a_task_is_acknowledged_when_its_agent_is_first_woken() {
        let o = Office::new(says(ACK)).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        let (agent, task) = o.task().await;
        o.wake(agent, json!({ "issueId": task })).await;
        let shown = o.stands(task, "fast_response").await;
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["fastResponseSourceCommentId"], Value::Null);
        o.sql("UPDATE heartbeat_runs SET status = 'succeeded'")
            .await;
        o.wake(agent, json!({ "issueId": task })).await;
        assert_eq!(o.fake.count(), 1);
    }

    #[tokio::test]
    async fn some_things_are_not_acknowledged() {
        for (text, meanwhile) in [
            ("/clear", "SELECT 1"),
            (" \n/clear", "SELECT 1"),
            ("Go on", "UPDATE company_fast_responses SET enabled = 0"),
            (
                "Go on",
                "UPDATE issue_comments SET updated_at = '2999-01-01T00:00:00.000Z'",
            ),
        ] {
            let o = Office::new(says(ACK)).await;
            o.set(&o.owner, o.chosen(true)).await.unwrap();
            let (agent, task) = o.task().await;
            let said = o.said(task, text).await;
            o.sql(meanwhile).await;
            o.wake(agent, json!({ "issueId": task, "commentId": said }))
                .await;
            assert_eq!(o.fake.count(), 0, "{text} {meanwhile}");
            assert!(o.past().await.is_empty(), "{text} {meanwhile}");
        }
        // Another run is at the task already, and reads the comment later.
        let o = Office::new(says(ACK)).await;
        let (agent, task) = o.task().await;
        o.wake(agent, json!({ "issueId": task })).await;
        o.sql(
            "UPDATE heartbeat_runs SET status = 'running', created_at = '2020-01-01T00:00:00.000Z'",
        )
        .await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        let said = o.said(task, "Go on").await;
        o.wake(agent, json!({ "issueId": task, "commentId": said }))
            .await;
        assert_eq!(o.fake.count(), 0);
    }

    #[tokio::test]
    async fn what_comes_too_late_is_paid_for_but_not_shown() {
        for meanwhile in [
            "UPDATE issues SET status = 'done'",
            "UPDATE heartbeat_runs SET status = 'cancelled'",
            "UPDATE agents SET status = 'paused'",
            "UPDATE company_fast_responses SET enabled = 0",
            "UPDATE instance_settings SET experimental_json = '{}'",
            "DELETE FROM tool_connection_installs",
            "UPDATE issue_comments SET deleted_at = '2026-01-01T00:00:00.000Z'",
            "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, author_type, \
               body, created_at, updated_at) \
             SELECT 'c', company_id, id, assignee_agent_id, 'agent', 'Done', \
               '2999-01-01T00:00:00.000Z', '2999-01-01T00:00:00.000Z' FROM issues",
        ] {
            let mut o = Office::new(says(ACK)).await;
            o.set(&o.owner, o.chosen(true)).await.unwrap();
            let store = o.state.store.clone();
            o.state.model_http = Arc::new(Meanwhile(store, meanwhile));
            let (agent, task) = o.task().await;
            let said = o.said(task, "Go on").await;
            o.wake(agent, json!({ "issueId": task, "commentId": said }))
                .await;
            assert!(o.stands(task, "fast_response").await.is_empty());
            let past = o.past().await;
            assert_eq!(past[0]["status"], "succeeded", "{meanwhile}");
            assert_eq!(past[0]["publicationStatus"], "suppressed", "{meanwhile}");
            assert_eq!(past[0]["costCents"], "0.0015000", "{meanwhile}");
        }
    }

    #[tokio::test]
    async fn a_server_that_wants_no_key_is_asked_without_one() {
        let o = Office::new(says(ACK)).await;
        let own = json!({ "provider": "openai", "method": "api_key", "name": "Local",
            "ownership": "shared", "routing": { "kind": "local", "protocol": "responses",
            "baseUrl": "http://localhost:11434/v1", "auth": "none" } });
        let own = post(&o.state, o.owner.clone(), o.company, own).await;
        let own = own.unwrap();
        let mut body = o.chosen(true);
        body["connectionId"] = own["connectionId"].clone();
        body["grantId"] = own["grantId"].clone();
        o.set(&o.owner, body).await.unwrap();
        let done = o.try_it(&o.owner).await.unwrap();
        assert_eq!(done["status"], "succeeded", "{done}");
        // Nobody says what it costs.
        assert_eq!(done["usage"]["costStatus"], "unpriced");
        {
            let seen = o.fake.seen.lock().unwrap();
            assert_eq!(seen[0].credential, None);
            assert_eq!(seen[0].url, "http://localhost:11434/v1/responses");
        }
        assert_eq!(o.past().await[0]["provider"], "local");
        // Its settings are part of what may not change.
        o.sql("UPDATE tool_connections SET enabled = 0").await;
        let done = o.try_it(&o.owner).await.unwrap();
        assert_eq!(done["reason"], "connection_unavailable");
    }

    #[tokio::test]
    async fn a_text_that_cannot_be_shown_costs_too() {
        let o = Office::new(says("Which border?")).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        let done = o.try_it(&o.owner).await.unwrap();
        assert_eq!(done["status"], "failed");
        assert_eq!(done["reason"], "invalid_output");
        let past = o.past().await;
        assert_eq!(past[0]["status"], "failed");
        assert_eq!(past[0]["publicationStatus"], "suppressed");
        assert_eq!(past[0]["costCents"], "0.0015000");
    }

    #[tokio::test]
    async fn what_was_cut_off_is_closed_once() {
        let o = Office::new(Err(Lost::TimedOut)).await;
        o.set(&o.owner, o.chosen(true)).await.unwrap();
        assert_eq!(o.try_it(&o.owner).await.unwrap()["reason"], "timeout");
        assert_eq!(o.past().await[0]["status"], "unknown");
        assert_eq!(o.one("SELECT state FROM budget_reservations").await, "held");
        o.sql("DELETE FROM budget_reservations").await;
        o.sql("UPDATE fast_response_requests SET status = 'running', cost_event_id = NULL")
            .await;
        o.sql("DELETE FROM cost_events").await;
        let store = &o.state.store;
        let (long, none) = (time::Duration::hours(1), time::Duration::seconds(-10));
        assert_eq!(fast::close_forgotten(store, long).await.unwrap(), 0);
        assert_eq!(fast::close_forgotten(store, none).await.unwrap(), 1);
        assert_eq!(fast::close_forgotten(store, none).await.unwrap(), 0);
        assert_eq!(o.past().await[0]["errorCode"], "interrupted");
        // One that was never sent has no cost.
        o.sql("UPDATE fast_response_requests SET status = 'pending', cost_event_id = NULL")
            .await;
        assert_eq!(fast::close_forgotten(store, none).await.unwrap(), 0);
        let past = o.past().await;
        assert_eq!(past[0]["status"], "skipped");
        assert_eq!(past[0]["errorCode"], "expired");
        assert_eq!(o.fake.count(), 1);
    }
}
