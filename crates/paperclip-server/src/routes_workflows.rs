//! Templates for the work on cases (W4-36, W4-03; TS `routes/workflows.ts`).
//! They belong to the company, and are there while cases are turned on.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, ETAG};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::StoreError;
use paperclip_db::workflows::WorkflowWriter;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_cases::{actor_values, assert_enabled, body_object, reject_only_keys};
use crate::services::trust_preset::agent_has_standard_trust;

const NAME_MAX: usize = 200;
const PROMPT_MAX: usize = 200_000;
const PAGE: i64 = 50;
const PAGE_MAX: i64 = 100;
const OFFSET_MAX: i64 = 100_000;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/workflows", get(list).post(create))
        .route("/api/workflows/{id}", get(read).patch(change))
}

type Asked<T> = Result<Query<T>, QueryRejection>;
type Sent = Result<Json<Value>, JsonRejection>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<String>,
    offset: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadQuery {
    snapshot: Option<String>,
}

/// In this order, as its hash is what a reader holds on to.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shown {
    id: Uuid,
    company_id: Uuid,
    name: String,
    prompt: String,
    created_by_agent_id: Option<Uuid>,
    created_by_user_id: Option<String>,
    created_at: String,
    updated_at: String,
}

fn no_workflow() -> ApiError {
    ApiError::not_found("Workflow not found")
}

async fn company_of(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    assert_enabled(state).await?;
    let company = Uuid::parse_str(cid).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    state.store.get_company(company).await?;
    Ok(company)
}

/// The company of a template that `actor` may know of.
async fn workflow_at(state: &AppState, actor: &Actor, id: &str) -> Result<(Uuid, Uuid), ApiError> {
    assert_enabled(state).await?;
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let id = Uuid::parse_str(id).map_err(|_| no_workflow())?;
    let company = state.store.workflow_company(id).await?;
    let company = company.filter(|company| actor.can_access_company(*company));
    Ok((company.ok_or_else(no_workflow)?, id))
}

/// A whole number of a query, within its bounds.
fn number(raw: Option<String>, least: i64, most: i64, default: i64) -> Option<i64> {
    let Some(raw) = raw else {
        return Some(default);
    };
    let number = raw.parse().ok()?;
    (least..=most).contains(&number).then_some(number)
}

/// The name and the text, as far as they were sent.
fn parse_body(body: Sent) -> Result<(Option<String>, Option<String>), ApiError> {
    let Json(body) = body.map_err(|_| ApiError::bad_request("Invalid JSON body"))?;
    let map = body_object(&body)?;
    reject_only_keys(&body, &["name", "prompt"])?;
    let word = |key: &str| match map.get(key) {
        None => Ok(None),
        Some(Value::String(word)) => Ok(Some(word.clone())),
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a string"
        ))),
    };
    let name = word("name")?.map(|name| name.trim().to_owned());
    if let Some(name) = &name
        && !(1..=NAME_MAX).contains(&name.chars().count())
    {
        return Err(ApiError::validation(format!(
            "field name must be a string of 1 to {NAME_MAX} characters"
        )));
    }
    let prompt = word("prompt")?;
    if let Some(prompt) = &prompt {
        if prompt.trim().is_empty() {
            return Err(ApiError::validation(
                "Workflow document text must not be blank",
            ));
        }
        if prompt.chars().count() > PROMPT_MAX {
            return Err(ApiError::validation(format!(
                "field prompt must be at most {PROMPT_MAX} characters"
            )));
        }
    }
    Ok((name, prompt))
}

/// Who writes. An agent has to be trusted with cases of the company.
async fn writer(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<WorkflowWriter, ApiError> {
    // Those who may only look are held back here.
    actor.require_company(company)?;
    let (_, user, agent) = actor_values(actor);
    let run = actor.run_id();
    if let Some(agent) = agent
        && !agent_has_standard_trust(&state.store, company, agent, run).await?
    {
        return Err(ApiError::forbidden(
            "Low-trust work cannot write workflow templates",
        ));
    }
    Ok(WorkflowWriter { agent, run, user })
}

fn save_error(err: StoreError) -> ApiError {
    match err {
        StoreError::NotFound(_) => no_workflow(),
        // Of a run that was stopped meanwhile.
        StoreError::Conflict(message) => ApiError::forbidden(message),
        other => other.into(),
    }
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    query: Asked<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let company = company_of(&state, &actor, &cid).await?;
    let wrong = || ApiError::bad_request("Invalid workflow list query");
    let Query(query) = query.map_err(|_| wrong())?;
    let limit = number(query.limit, 1, PAGE_MAX, PAGE).ok_or_else(wrong)?;
    let offset = number(query.offset, 0, OFFSET_MAX, 0).ok_or_else(wrong)?;
    let all = state.store.workflows(company, limit, offset).await?;
    Ok(Json(Value::Array(all)))
}

async fn create(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Sent,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company = company_of(&state, &actor, &cid).await?;
    let (Some(name), Some(prompt)) = parse_body(body)? else {
        return Err(ApiError::validation("fields name and prompt are required"));
    };
    let by = writer(&state, &actor, company).await?;
    let saved = state
        .store
        .save_workflow(company, None, Some(&name), Some(&prompt), &by);
    let saved = saved.await.map_err(save_error)?;
    Ok((StatusCode::CREATED, Json(saved)))
}

/// One template. Whoever reads it in parts sends back the hash, and is told
/// when it has changed since.
async fn read(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    query: Asked<ReadQuery>,
) -> Result<Response, ApiError> {
    let (company, id) = workflow_at(&state, &actor, &id).await?;
    let wrong = || ApiError::bad_request("Invalid workflow snapshot");
    let Query(query) = query.map_err(|_| wrong())?;
    if let Some(snapshot) = &query.snapshot {
        let hex = |c: char| matches!(c, '0'..='9' | 'a'..='f');
        if snapshot.len() != 64 || !snapshot.chars().all(hex) {
            return Err(wrong());
        }
    }
    let saved = state.store.workflow(company, id).await?;
    let shown: Shown = serde_json::from_value(saved.ok_or_else(no_workflow)?)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let body = serde_json::to_string(&shown).map_err(|err| ApiError::internal(err.to_string()))?;
    let hash = sha256_hex(&body);
    if query.snapshot.is_some_and(|snapshot| snapshot != hash) {
        return Err(ApiError::conflict(
            "Workflow changed; restart read_workflow at offset zero without snapshot",
        ));
    }
    let headers = [
        (CONTENT_TYPE, "application/json".to_owned()),
        (ETAG, format!("\"{hash}\"")),
    ];
    Ok((headers, body).into_response())
}

async fn change(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Sent,
) -> Result<Json<Value>, ApiError> {
    let (company, id) = workflow_at(&state, &actor, &id).await?;
    let (name, prompt) = parse_body(body)?;
    if name.is_none() && prompt.is_none() {
        return Err(ApiError::validation("Provide name or prompt"));
    }
    let by = writer(&state, &actor, company).await?;
    let saved =
        state
            .store
            .save_workflow(company, Some(id), name.as_deref(), prompt.as_deref(), &by);
    Ok(Json(saved.await.map_err(save_error)?))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    type Seen = Result<(String, Value), ApiError>;

    impl World {
        async fn with_cases() -> Self {
            let world = Self::new().await;
            let on = json!({ "enableCases": true });
            world
                .state
                .store
                .set_instance_experimental(&on)
                .await
                .unwrap();
            world
        }

        async fn template(&self, by: &Actor, body: Value) -> Result<Value, ApiError> {
            let company = Path(self.company.to_string());
            let made = create(
                State(self.state.clone()),
                by.clone(),
                company,
                Ok(Json(body)),
            );
            made.await.map(|(_, Json(made))| made)
        }

        async fn reword(&self, by: &Actor, id: Uuid, body: Value) -> Result<Value, ApiError> {
            let id = Path(id.to_string());
            let made = change(State(self.state.clone()), by.clone(), id, Ok(Json(body)));
            made.await.map(|Json(made)| made)
        }

        async fn look(&self, by: &Actor, id: Uuid, snapshot: Option<&str>) -> Seen {
            let query = Query(ReadQuery {
                snapshot: snapshot.map(str::to_owned),
            });
            let id = Path(id.to_string());
            let seen = read(State(self.state.clone()), by.clone(), id, Ok(query)).await?;
            let tag = seen.headers()[ETAG].to_str().unwrap().trim_matches('"');
            let tag = tag.to_owned();
            let body = axum::body::to_bytes(seen.into_body(), usize::MAX).await;
            Ok((tag, serde_json::from_slice(&body.unwrap()).unwrap()))
        }

        async fn page(&self, by: &Actor, limit: &str, offset: &str) -> Result<Value, ApiError> {
            let query = Query(ListQuery {
                limit: Some(limit.to_owned()),
                offset: Some(offset.to_owned()),
            });
            let company = Path(self.company.to_string());
            let all = list(State(self.state.clone()), by.clone(), company, Ok(query));
            all.await.map(|Json(all)| all)
        }

        fn agent_of(&self, company_id: Uuid) -> Actor {
            Actor::Agent {
                agent_id: self.writer,
                company_id,
                responsible_user_id: String::new(),
                run_id: None,
                relayed_human_user_id: None,
            }
        }
    }

    #[tokio::test]
    async fn neither_viewers_nor_low_trust_agents_write_one() {
        let w = World::with_cases().await;
        let body = json!({ "name": "Release", "prompt": "Do" });
        assert_eq!(status_of(w.template(&w.viewer(), body.clone()).await), 403);
        w.distrust().await;
        let agent = w.agent_of(w.company);
        assert_eq!(status_of(w.template(&agent, body).await), 403);
        let all = w.page(&w.ann, "10", "0").await.unwrap();
        assert!(!all.to_string().contains("Release"));
    }

    #[tokio::test]
    async fn templates_are_listed_by_name_without_their_text() {
        let w = World::with_cases().await;
        for name in [" Ship it ", "Ask first", "Look around"] {
            let body = json!({ "name": name, "prompt": "Do\n" });
            let made = w.template(&w.ann, body).await.unwrap();
            assert!(made.get("prompt").is_none());
        }
        let all = w.page(&w.ben, "2", "1").await.unwrap();
        let names: Vec<_> = all
            .as_array()
            .unwrap()
            .iter()
            .map(|one| &one["name"])
            .collect();
        assert_eq!(names, ["Look around", "Ship it"]);
        assert!(!all.to_string().contains("prompt"));
        for (limit, offset) in [("0", "0"), ("101", "0"), ("x", "0"), ("1", "-1")] {
            assert_eq!(status_of(w.page(&w.ben, limit, offset).await), 400);
        }
    }

    #[tokio::test]
    async fn a_reader_is_told_when_a_template_changed() {
        let w = World::with_cases().await;
        let body = json!({ "name": "Ship", "prompt": "  Test, then ship.\n" });
        let made = w.template(&w.ann, body).await.unwrap();
        let id = id_in(&made["id"]);
        let (tag, seen) = w.look(&w.ben, id, None).await.unwrap();
        assert_eq!(seen["prompt"], "  Test, then ship.\n");
        assert_eq!(seen["createdByAgentId"], Value::Null);
        assert!(seen["createdByUserId"].is_string());
        assert_eq!(w.look(&w.ben, id, Some(&tag)).await.unwrap().0, tag);
        assert_eq!(status_of(w.look(&w.ben, id, Some("ABC")).await), 400);
        w.reword(&w.ben, id, json!({ "prompt": "Ship." }))
            .await
            .unwrap();
        assert_eq!(status_of(w.look(&w.ben, id, Some(&tag)).await), 409);
        let (_, seen) = w.look(&w.ben, id, None).await.unwrap();
        assert_eq!(
            (&seen["name"], &seen["prompt"]),
            (&json!("Ship"), &json!("Ship."))
        );
    }

    #[tokio::test]
    async fn only_whole_templates_are_saved() {
        let w = World::with_cases().await;
        let good = json!({ "name": "Ship", "prompt": "Ship." });
        let id = id_in(&w.template(&w.ann, good).await.unwrap()["id"]);
        for bad in [
            json!([]),
            json!({ "name": "Ship" }),
            json!({ "name": " ", "prompt": "Ship." }),
            json!({ "name": "a".repeat(201), "prompt": "Ship." }),
            json!({ "name": "Ship", "prompt": " \n" }),
            json!({ "name": "Ship", "prompt": 1 }),
            json!({ "name": "Ship", "prompt": "Ship.", "id": id }),
        ] {
            assert_eq!(status_of(w.template(&w.ann, bad).await), 422);
        }
        assert_eq!(status_of(w.reword(&w.ann, id, json!({})).await), 422);
    }

    #[tokio::test]
    async fn templates_stay_in_their_company() {
        let w = World::with_cases().await;
        let good = json!({ "name": "Ship", "prompt": "Ship." });
        let own = w.agent_of(w.company);
        let made = w.template(&own, good.clone()).await.unwrap();
        let id = id_in(&made["id"]);
        let (_, seen) = w.look(&own, id, None).await.unwrap();
        assert_eq!(id_in(&seen["createdByAgentId"]), w.writer);
        assert_eq!(seen["createdByUserId"], Value::Null);

        let other = w.state.store.create_company("Other", "OTH").await.unwrap();
        let stranger = w.agent_of(other.id);
        assert_eq!(status_of(w.look(&stranger, id, None).await), 404);
        assert_eq!(status_of(w.reword(&stranger, id, good.clone()).await), 404);
        assert_eq!(status_of(w.page(&stranger, "1", "0").await), 404);
        assert_eq!(status_of(w.template(&stranger, good.clone()).await), 404);
        assert_eq!(status_of(w.look(&Actor::None, id, None).await), 401);
        assert_eq!(status_of(w.look(&w.ann, Uuid::now_v7(), None).await), 404);

        let off = json!({ "enableCases": false });
        w.state.store.set_instance_experimental(&off).await.unwrap();
        assert_eq!(status_of(w.look(&w.ann, id, None).await), 404);
        assert_eq!(status_of(w.template(&w.ann, good).await), 404);
    }

    #[tokio::test]
    async fn a_run_that_was_cancelled_writes_no_template() {
        let w = World::with_cases().await;
        let good = json!({ "name": "Ship", "prompt": "Ship." });
        let task = w.task("Write it down", "todo", &w.ann, false).await;
        let (run, now) = (Uuid::now_v7(), "2026-01-01T00:00:00.000Z");
        let (company, agent) = (w.company.to_string(), w.writer.to_string());
        w.run(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
             status, created_at, updated_at) VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?)",
            &[
                &run.to_string(),
                &company,
                &agent,
                &task.to_string(),
                now,
                now,
            ],
        )
        .await;
        let works = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: String::new(),
            run_id: Some(run),
            relayed_human_user_id: None,
        };
        assert!(w.template(&works, good.clone()).await.is_ok());
        w.run("UPDATE heartbeat_runs SET status = 'cancelled'", &[])
            .await;
        assert_eq!(status_of(w.template(&works, good).await), 403);
        let all = w.page(&w.ann, "9", "0").await.unwrap();
        assert_eq!(all.as_array().unwrap().len(), 1);
    }
}
