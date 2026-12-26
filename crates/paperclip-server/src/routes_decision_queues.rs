//! What waits for a person: queues, by when to decide, and what is laid aside
//! (W4-14, W4-15; TS `routes/decision-queues.ts`). Plan:
//! `docs/plans/parity/w4-14-decision-queues.md`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post};
use paperclip_db::StoreError;
use paperclip_db::decision_queues::{
    NewQueue, QueuePatch, Shelf, Source, SourceKind, SourceReader, SourceWriter, TriagePatch,
};
use paperclip_domain::{AgentStatus, now};
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Date, Duration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, EVERYBODY};
use crate::error::ApiError;
use crate::routes_attention::sees_joins;
use crate::routes_cases::actor_values;
use crate::routes_mcp4::fmt_time;
use crate::services::authorization::require_read_scope;
use crate::services::trust_preset::agent_has_standard_trust;

const MOST_KEY: usize = 80;
const MOST_TITLE: usize = 120;
const MOST_TEXT: usize = 2_000;
const MOST_SOURCE_ID: usize = 500;
const MOST_DAYS: i64 = 3_650;
/// Nothing is put off for longer.
const FIVE_YEARS: Duration = Duration::days(5 * 366);

type Answer = Result<Json<Value>, ApiError>;
type Told = Result<(StatusCode, Json<Value>), ApiError>;
type SourceAt = Path<(String, String, String)>;

pub fn routes() -> axum::Router<AppState> {
    let queue = "/api/companies/{cid}/decision-queues/{key}";
    let kept = "/api/companies/{cid}/decision-retention/{sourceKind}/{sourceId}";
    axum::Router::new()
        .route(
            "/api/companies/{cid}/decision-queue-seed-rules",
            get(list_seeds),
        )
        .route(
            "/api/companies/{cid}/decision-queues",
            get(list_queues).post(create_queue),
        )
        .route(queue, patch(change_queue))
        .route(&format!("{queue}/items"), get(list_items).post(add_item))
        .route(
            &format!("{queue}/items/{{sourceKind}}/{{sourceId}}"),
            delete(remove_item),
        )
        .route(
            "/api/companies/{cid}/decision-triage/{sourceKind}/{sourceId}",
            get(read_triage).put(change_triage),
        )
        .route(kept, patch(change_kept))
        .route(&format!("{kept}/archive"), post(archive))
        .route(&format!("{kept}/revive"), post(revive))
}

/// The queues that fill themselves.
pub(crate) fn seeds() -> Value {
    json!([
        {
            "key": "prs",
            "title": "PRs",
            "description": "Pull-request and merge decisions detected from issue work products.",
            "rules": [{
                "key": "issue-pull-request-work-product",
                "signal": "issue_has_pull_request_work_product",
                "description": "Attention items whose issue has a pull_request work product.",
            }],
        },
        {
            "key": "plans",
            "title": "Plans",
            "description": "Plan revisions waiting for confirmation.",
            "rules": [{
                "key": "plan-document-confirmation",
                "signal": "plan_document_confirmation",
                "description": "Pending request_confirmation interactions bound to the issue's plan document.",
            }],
        },
        {
            "key": "questions",
            "title": "Questions",
            "description": "Structured questions waiting for a board response.",
            "rules": [{
                "key": "ask-user-questions",
                "signal": "ask_user_questions",
                "description": "Pending ask_user_questions interactions.",
            }],
        },
    ])
}

/// Somebody of the company who looks at what waits.
pub(crate) struct Visit {
    state: AppState,
    pub company: Uuid,
    reader: SourceReader,
    writer: SourceWriter,
}

impl Visit {
    async fn to_read(state: AppState, actor: &Actor, cid: &str) -> Result<Self, ApiError> {
        if matches!(actor, Actor::None) {
            return Err(ApiError::unauthorized("authentication required"));
        }
        let company = Uuid::parse_str(cid).map_err(|_| ApiError::resource_not_found())?;
        // Holds back viewers from what changes something.
        actor.require_company(company)?;
        state.store.get_company(company).await?;
        let (_, user, agent) = actor_values(actor);
        let run = actor.run_id();
        if let Some(agent) = agent
            && !agent_has_standard_trust(&state.store, company, agent, run).await?
        {
            return Err(ApiError::forbidden(
                "Low-trust work cannot use decision queues",
            ));
        }
        let responsible = match actor {
            Actor::Agent {
                responsible_user_id,
                ..
            } => {
                let person = responsible_user_id.trim();
                let nobody = ["", "unknown", EVERYBODY].contains(&person);
                (!nobody).then(|| person.to_owned())
            }
            _ => user.clone(),
        };
        Ok(Self {
            reader: SourceReader {
                scope: require_read_scope(actor)?,
                agent,
                sees_joins: agent.is_none() && sees_joins(&state, actor, company).await?,
            },
            writer: SourceWriter {
                agent,
                user,
                run,
                responsible,
            },
            state,
            company,
        })
    }

    pub(crate) async fn to_change(
        state: AppState,
        actor: &Actor,
        cid: &str,
    ) -> Result<Self, ApiError> {
        let visit = Self::to_read(state, actor, cid).await?;
        if let Some(agent) = visit.reader.agent {
            let agent = visit.state.store.get_agent(agent).await?;
            if [AgentStatus::PendingApproval, AgentStatus::Terminated].contains(&agent.status) {
                return Err(ApiError::forbidden(
                    "Actor agent is not active in the target company.",
                ));
            }
        }
        Ok(visit)
    }

    pub(crate) async fn can_read(&self, source: &Source) -> Result<bool, ApiError> {
        let store = &self.state.store;
        Ok(store
            .source_readable(self.company, source, &self.reader)
            .await?)
    }

    async fn assert_readable(&self, source: &Source) -> Result<(), ApiError> {
        match self.can_read(source).await? {
            true => Ok(()),
            false => Err(no_source()),
        }
    }

    async fn queue(&self, key: &str) -> Result<Value, ApiError> {
        let store = &self.state.store;
        let found = store
            .decision_queues(self.company, Some(key), &self.reader)
            .await?;
        found.into_iter().next().ok_or_else(no_queue)
    }

    async fn shelve(&self, source: &Source, what: Shelf) -> Answer {
        self.assert_readable(source).await?;
        let store = &self.state.store;
        let saved = store
            .shelve_source(self.company, source, what, &self.writer)
            .await?;
        Ok(Json(saved.ok_or_else(no_source)?))
    }
}

fn no_source() -> ApiError {
    ApiError::not_found("Attention source not found")
}

fn no_queue() -> ApiError {
    ApiError::not_found("Decision queue not found")
}

/// What is not there keeps its name.
fn named(err: StoreError) -> ApiError {
    match err {
        StoreError::NotFound(what) => ApiError::NotFound(what),
        other => other.into(),
    }
}

pub(crate) fn source_in(kind: &str, id: &str) -> Option<Source> {
    let (kind, id) = (SourceKind::parse(kind)?, id.trim());
    (!id.is_empty() && id.encode_utf16().count() <= MOST_SOURCE_ID).then(|| Source {
        kind,
        id: id.to_owned(),
    })
}

fn source_at(kind: &str, id: &str) -> Result<Source, ApiError> {
    source_in(kind, id).ok_or_else(|| ApiError::bad_request("Invalid attention source identity"))
}

/// A body with these fields only.
pub(crate) fn fields<'a>(
    body: &'a Value,
    known: &[&str],
) -> Result<&'a Map<String, Value>, ApiError> {
    let map = body
        .as_object()
        .ok_or_else(|| ApiError::validation("request body must be a JSON object"))?;
    match map.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(ApiError::validation(format!("unknown field {key}"))),
        None => Ok(map),
    }
}

/// A text without the space around it.
pub(crate) fn word(
    value: &Value,
    name: &str,
    least: usize,
    most: usize,
) -> Result<String, ApiError> {
    let said = value.as_str().map(str::trim);
    said.filter(|said| (least..=most).contains(&said.encode_utf16().count()))
        .map(str::to_owned)
        .ok_or_else(|| {
            ApiError::validation(format!(
                "{name} must be a string of {least} to {most} characters"
            ))
        })
}

/// Tells apart what was not sent and what is to be taken away.
fn maybe<T>(
    value: Option<&Value>,
    read: impl Fn(&Value) -> Result<T, ApiError>,
) -> Result<Option<Option<T>>, ApiError> {
    match value {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => Ok(Some(Some(read(value)?))),
    }
}

fn description(value: &Value) -> Result<String, ApiError> {
    word(value, "description", 0, MOST_TEXT)
}

fn days(value: &Value) -> Result<i64, ApiError> {
    let days = value.as_i64().filter(|days| (1..=MOST_DAYS).contains(days));
    days.ok_or_else(|| ApiError::validation(format!("retentionDays must be 1 to {MOST_DAYS}")))
}

fn queue_key(value: &Value) -> Result<String, ApiError> {
    let key = word(value, "key", 1, MOST_KEY)?;
    let is_part = |part: &str| {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        !part.is_empty() && part.chars().all(plain)
    };
    match key.split('-').all(is_part) {
        true => Ok(key),
        false => Err(ApiError::validation(
            "Queue key must be URL-safe lowercase kebab-case",
        )),
    }
}

fn decide_by(value: &Value) -> Result<String, ApiError> {
    let said = value.as_str().unwrap_or_default();
    let is_day = || {
        let day = time::macros::format_description!("[year]-[month]-[day]");
        said.len() == 10 && Date::parse(said, day).is_ok()
    };
    match ["today", "this_week", "whenever"].contains(&said) || is_day() {
        true => Ok(said.to_owned()),
        false => Err(ApiError::validation(
            "decideBy must be today, this_week, whenever or a day",
        )),
    }
}

fn snoozed_until(value: &Value) -> Result<String, ApiError> {
    let until = value
        .as_str()
        .and_then(|said| OffsetDateTime::parse(said, &Rfc3339).ok());
    let until =
        until.ok_or_else(|| ApiError::validation("snoozedUntil must be a date and time"))?;
    if until > now() + FIVE_YEARS {
        return Err(ApiError::validation(
            "snoozedUntil must be within five years",
        ));
    }
    Ok(fmt_time(until.to_offset(time::UtcOffset::UTC)))
}

async fn list_seeds(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Answer {
    Visit::to_read(state, &actor, &cid).await?;
    Ok(Json(seeds()))
}

async fn list_queues(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Answer {
    let visit = Visit::to_read(state, &actor, &cid).await?;
    let store = &visit.state.store;
    let all = store
        .decision_queues(visit.company, None, &visit.reader)
        .await?;
    Ok(Json(Value::Array(all)))
}

async fn create_queue(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Told {
    let visit = Visit::to_change(state, &actor, &cid).await?;
    let map = fields(&body, &["key", "title", "description", "retentionDays"])?;
    let new = NewQueue {
        key: queue_key(&body["key"])?,
        title: word(&body["title"], "title", 1, MOST_TITLE)?,
        description: maybe(map.get("description"), description)?.flatten(),
        retention_days: maybe(map.get("retentionDays"), days)?.flatten(),
    };
    let store = &visit.state.store;
    let is_new = store
        .add_decision_queue(visit.company, &new, &visit.writer)
        .await?;
    let status = match is_new {
        true => StatusCode::CREATED,
        false => StatusCode::OK,
    };
    Ok((status, Json(visit.queue(&new.key).await?)))
}

async fn change_queue(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    let visit = Visit::to_change(state, &actor, &cid).await?;
    let known = ["title", "description", "retentionDays", "seedRulesEnabled"];
    let map = fields(&body, &known)?;
    if map.is_empty() {
        return Err(ApiError::validation("At least one queue field is required"));
    }
    let title = map.get("title");
    let enabled = map.get("seedRulesEnabled").map(|value| {
        let wrong = || ApiError::validation("seedRulesEnabled must be a boolean");
        value.as_bool().ok_or_else(wrong)
    });
    let patch = QueuePatch {
        title: title
            .map(|title| word(title, "title", 1, MOST_TITLE))
            .transpose()?,
        description: maybe(map.get("description"), description)?,
        retention_days: maybe(map.get("retentionDays"), days)?,
        seed_rules_enabled: enabled.transpose()?,
    };
    let store = &visit.state.store;
    store
        .change_decision_queue(visit.company, &key, &patch, &visit.writer)
        .await
        .map_err(named)?;
    Ok(Json(visit.queue(&key).await?))
}

async fn list_items(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, key)): Path<(String, String)>,
) -> Answer {
    let visit = Visit::to_read(state, &actor, &cid).await?;
    let store = &visit.state.store;
    let all = store
        .decision_queue_items(visit.company, &key, &visit.reader)
        .await
        .map_err(named)?;
    Ok(Json(Value::Array(all)))
}

async fn add_item(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Told {
    let visit = Visit::to_change(state, &actor, &cid).await?;
    fields(&body, &["sourceKind", "sourceId"])?;
    let said = |key: &str| body[key].as_str().unwrap_or_default();
    let source = source_in(said("sourceKind"), said("sourceId"))
        .ok_or_else(|| ApiError::validation("sourceKind and sourceId must name a source"))?;
    visit.queue(&key).await?;
    visit.assert_readable(&source).await?;
    let store = &visit.state.store;
    let (item, is_new) = store
        .add_to_decision_queue(visit.company, &key, &source, &visit.writer)
        .await
        .map_err(named)?;
    let status = match is_new {
        true => StatusCode::CREATED,
        false => StatusCode::OK,
    };
    Ok((status, Json(item)))
}

async fn remove_item(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, key, kind, id)): Path<(String, String, String, String)>,
    body: Option<Json<Value>>,
) -> Answer {
    let visit = Visit::to_change(state, &actor, &cid).await?;
    let source = source_at(&kind, &id)?;
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    let reason = fields(&body, &["reason"])?.get("reason");
    let reason = reason.map(|reason| word(reason, "reason", 0, MOST_TEXT));
    let reason = reason.transpose()?.filter(|reason| !reason.is_empty());
    visit.queue(&key).await?;
    // People can clear away what is gone. An agent could find out in this way
    // what it may not read.
    if visit.reader.agent.is_some() {
        visit.assert_readable(&source).await?;
    }
    let store = &visit.state.store;
    let gone = store
        .take_from_decision_queue(
            visit.company,
            &key,
            &source,
            reason.as_deref(),
            &visit.writer,
        )
        .await
        .map_err(named)?;
    Ok(Json(gone))
}

async fn read_triage(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, id)): SourceAt,
) -> Answer {
    let visit = Visit::to_read(state, &actor, &cid).await?;
    let source = source_at(&kind, &id)?;
    visit.assert_readable(&source).await?;
    let store = &visit.state.store;
    let found = store.decision_triage(visit.company, &source).await?;
    Ok(Json(found.unwrap_or(Value::Null)))
}

async fn change_triage(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, id)): SourceAt,
    Json(body): Json<Value>,
) -> Answer {
    let visit = Visit::to_change(state, &actor, &cid).await?;
    let source = source_at(&kind, &id)?;
    let map = fields(&body, &["decideBy", "snoozedUntil"])?;
    if map.is_empty() {
        return Err(ApiError::validation(
            "At least one triage field is required",
        ));
    }
    let patch = TriagePatch {
        decide_by: maybe(map.get("decideBy"), decide_by)?,
        snoozed_until: maybe(map.get("snoozedUntil"), snoozed_until)?,
    };
    visit.assert_readable(&source).await?;
    let store = &visit.state.store;
    let saved = store
        .change_decision_triage(visit.company, &source, &patch, &visit.writer)
        .await?;
    Ok(Json(saved))
}

async fn change_kept(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, id)): SourceAt,
    Json(body): Json<Value>,
) -> Answer {
    let visit = Visit::to_change(state, &actor, &cid).await?;
    let source = source_at(&kind, &id)?;
    let keep = fields(&body, &["keep"])?
        .get("keep")
        .and_then(Value::as_bool);
    let keep = keep.ok_or_else(|| ApiError::validation("keep must be a boolean"))?;
    visit.shelve(&source, Shelf::Keep(keep)).await
}

async fn archive(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, id)): SourceAt,
) -> Answer {
    let visit = Visit::to_change(state, &actor, &cid).await?;
    visit.shelve(&source_at(&kind, &id)?, Shelf::Archive).await
}

async fn revive(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, id)): SourceAt,
) -> Answer {
    let visit = Visit::to_change(state, &actor, &cid).await?;
    visit.shelve(&source_at(&kind, &id)?, Shelf::Revive).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    impl World {
        fn here(&self) -> (State<AppState>, String) {
            (State(self.state.clone()), self.company.to_string())
        }

        async fn queue(&self, by: &Actor, key: &str) -> Told {
            let (state, cid) = self.here();
            let body = json!({ "key": key, "title": "Some" });
            create_queue(state, by.clone(), Path(cid), Json(body)).await
        }

        async fn put_in(&self, by: &Actor, key: &str, kind: &str, id: &str) -> Told {
            let (state, cid) = self.here();
            let body = json!({ "sourceKind": kind, "sourceId": id });
            let at = Path((cid, key.to_owned()));
            add_item(state, by.clone(), at, Json(body)).await
        }

        async fn take_out(&self, by: &Actor, key: &str, kind: &str, id: &str) -> Answer {
            let (state, cid) = self.here();
            let at = Path((cid, key.to_owned(), kind.to_owned(), id.to_owned()));
            remove_item(state, by.clone(), at, None).await
        }

        async fn within(&self, by: &Actor, key: &str) -> Vec<String> {
            let (state, cid) = self.here();
            let all = list_items(state, by.clone(), Path((cid, key.to_owned()))).await;
            let all = all.unwrap().0;
            let ids = all.as_array().unwrap().iter();
            ids.map(|one| one["sourceId"].as_str().unwrap().to_owned())
                .collect()
        }

        async fn triage(&self, by: &Actor, id: Uuid, body: Value) -> Answer {
            let (state, cid) = self.here();
            let at = Path((cid, "review".to_owned(), id.to_string()));
            change_triage(state, by.clone(), at, Json(body)).await
        }

        async fn shelf(&self, by: &Actor, kind: &str, id: &str, what: Shelf) -> Answer {
            let (state, cid) = self.here();
            let at = Path((cid, kind.to_owned(), id.to_owned()));
            match what {
                Shelf::Keep(keep) => {
                    let body = Json(json!({ "keep": keep }));
                    change_kept(state, by.clone(), at, body).await
                }
                Shelf::Archive => archive(state, by.clone(), at).await,
                Shelf::Revive => revive(state, by.clone(), at).await,
            }
        }

        fn helper(&self, company_id: Uuid) -> Actor {
            Actor::Agent {
                agent_id: self.writer,
                company_id,
                responsible_user_id: "unknown".to_owned(),
                run_id: None,
                relayed_human_user_id: None,
            }
        }

        pub(crate) async fn failed_run(&self, agent: Uuid, task: Option<Uuid>) -> String {
            let run = Uuid::now_v7().to_string();
            let scope = if task.is_some() { "issue" } else { "company" };
            let now = "2026-01-01T00:00:00.000Z";
            self.run(
                "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, status, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'failed', ?, ?)",
                &[
                    &run,
                    &self.company.to_string(),
                    &agent.to_string(),
                    scope,
                    now,
                    now,
                ],
            )
            .await;
            if let Some(task) = task {
                self.run(
                    "UPDATE heartbeat_runs SET issue_id = ? WHERE id = ?",
                    &[&task.to_string(), &run],
                )
                .await;
            }
            run
        }
    }

    #[tokio::test]
    async fn a_queue_is_made_once_and_changed() {
        let w = World::new().await;
        let (status, made) = w.queue(&w.ann, "to-sign").await.unwrap();
        assert_eq!(
            (status, &made["itemCount"]),
            (StatusCode::CREATED, &json!(0))
        );
        assert_eq!(made["createdByType"], "user");
        let (status, again) = w.queue(&w.helper(w.company), "to-sign").await.unwrap();
        assert_eq!((status, &again["id"]), (StatusCode::OK, &made["id"]));
        assert_eq!(again["createdByType"], "user");
        for bad in [
            "",
            "To-Sign",
            "to--sign",
            "-sign",
            "to_sign",
            &"a".repeat(81),
        ] {
            assert_eq!(status_of(w.queue(&w.ann, bad).await), 422, "{bad}");
        }

        let edit = |key: &str, body: Value| {
            let (state, cid) = w.here();
            change_queue(
                state,
                w.ben.clone(),
                Path((cid, key.to_owned())),
                Json(body),
            )
        };
        let new = json!({ "title": " Signing ", "retentionDays": 30, "description": "What" });
        let changed = edit("to-sign", new).await.unwrap();
        assert_eq!(changed["title"], "Signing");
        assert_eq!(changed["retentionDays"], 30);
        let changed = edit("to-sign", json!({ "retentionDays": null }))
            .await
            .unwrap();
        assert_eq!(changed["retentionDays"], json!(null));
        assert_eq!(changed["description"], "What");
        for bad in [
            json!({}),
            json!({ "title": null }),
            json!({ "key": "other" }),
            json!({ "retentionDays": 0 }),
            json!({ "seedRulesEnabled": 1 }),
        ] {
            assert_eq!(status_of(edit("to-sign", bad).await), 422);
        }
        assert_eq!(status_of(edit("none", json!({ "title": "x" })).await), 404);
        let (state, cid) = w.here();
        let seeds = list_seeds(state, w.ben.clone(), Path(cid)).await.unwrap();
        assert_eq!(seeds.as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_task_that_blocks_others_can_be_laid_aside() {
        let w = World::new().await;
        let end = w.task("End", "todo", &w.ann, false).await;
        let middle = w.task("Middle", "todo", &w.ann, false).await;
        let stuck = w.task("Stuck", "blocked", &w.ann, false).await;
        let alone = w.task("Alone", "todo", &w.ann, false).await;
        w.block(end, middle).await;
        w.block(middle, stuck).await;
        let dropped = w.task("Dropped", "cancelled", &w.ann, false).await;
        w.block(dropped, stuck).await;
        let kind = "blocker_attention";
        for what in [Shelf::Keep(true), Shelf::Archive, Shelf::Revive] {
            for id in [end, stuck, dropped] {
                let done = w.shelf(&w.ann, kind, &id.to_string(), what).await;
                assert!(done.is_ok(), "{:?}", done.err());
            }
            let done = w.shelf(&w.ann, kind, &alone.to_string(), what).await;
            assert_eq!(status_of(done), 404);
        }
    }

    #[tokio::test]
    async fn the_log_tells_only_of_what_its_reader_may_read() {
        let w = World::new().await;
        let open = w.task("Open", "in_review", &w.ann, false).await.to_string();
        let own = w.task("Own", "in_review", &w.ann, true).await.to_string();
        for id in [&open, &own] {
            let done = w.shelf(&w.ann, "review", id, Shelf::Archive).await;
            let _ = done.unwrap();
        }
        let store = &w.state.store;
        for (by, seen) in [(&w.ann, 2), (&w.ben, 1)] {
            let scope = require_read_scope(by).unwrap();
            let log = store.list_activity(w.company, &scope, 50).await.unwrap();
            let named = |id: &str| {
                let name = format!("review:{id}");
                let its = log.iter().filter(|one| one["entityId"] == json!(name));
                its.count()
            };
            assert_eq!(named(&open) + named(&own), seen);
            assert_eq!(named(&open), 1);
        }
    }

    #[tokio::test]
    async fn a_queue_shows_what_its_reader_may_read() {
        let w = World::new().await;
        let _ = w.queue(&w.ann, "all").await.unwrap();
        let open = w.task("Open", "in_review", &w.ann, false).await.to_string();
        let own = w.task("Own", "in_review", &w.ann, true).await.to_string();
        let (status, item) = w.put_in(&w.ann, "all", "review", &open).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(item["responsibleUserId"], item["addedByUserId"]);
        let (status, again) = w.put_in(&w.ben, "all", "review", &open).await.unwrap();
        assert_eq!((status, &again["id"]), (StatusCode::OK, &item["id"]));
        let _ = w.put_in(&w.ann, "all", "review", &own).await.unwrap();
        assert_eq!(w.within(&w.ann, "all").await, [own.as_str(), open.as_str()]);
        assert_eq!(w.within(&w.ben, "all").await, [open.as_str()]);
        let (state, cid) = w.here();
        let all = list_queues(state, w.ben.clone(), Path(cid)).await.unwrap();
        assert_eq!(all[0]["itemCount"], 1);

        // Nobody finds out what they may not read.
        for (kind, id) in [
            ("review", own.as_str()),
            ("review", "nothing"),
            ("approval", open.as_str()),
        ] {
            assert_eq!(status_of(w.put_in(&w.ben, "all", kind, id).await), 404);
        }
        let agent = w.helper(w.company);
        assert_eq!(
            status_of(w.take_out(&agent, "all", "review", &own).await),
            404
        );
        assert_eq!(status_of(w.put_in(&w.ann, "all", "task", &open).await), 422);
        assert_eq!(
            status_of(w.take_out(&w.ann, "all", "task", &open).await),
            400
        );
        assert_eq!(
            status_of(w.put_in(&w.ann, "none", "review", &open).await),
            404
        );

        // What is gone can be cleared away.
        w.state
            .store
            .delete_issue(open.parse().unwrap())
            .await
            .unwrap();
        assert!(w.within(&w.ben, "all").await.is_empty());
        let gone = w.take_out(&w.ben, "all", "review", &open).await.unwrap();
        assert_eq!(gone["id"], item["id"]);
        assert_eq!(
            status_of(w.take_out(&w.ben, "all", "review", &open).await),
            404
        );
    }

    #[tokio::test]
    async fn an_agent_sees_its_own_runs_and_nothing_for_people() {
        let w = World::new().await;
        let agent = w.helper(w.company);
        let _ = w.queue(&agent, "mine").await.unwrap();
        let kind = "claude_local".parse().unwrap();
        let role = paperclip_domain::AgentRole::General;
        let store = &w.state.store;
        let config = json!({});
        let other = store
            .create_agent(w.company, "Other", role, &kind, &config, None, false)
            .await
            .unwrap()
            .id;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        for (whose, task, seen) in [
            (w.writer, None, 201),
            (other, None, 404),
            (other, Some(task), 201),
            (other, Some(own), 404),
        ] {
            let run = w.failed_run(whose, task).await;
            let put = w.put_in(&agent, "mine", "failed_run", &run).await;
            let put = put.map_or_else(|err| err.status(), |(status, _)| status);
            assert_eq!(put.as_u16(), seen);
            assert_eq!(
                status_of(w.put_in(&w.ann, "mine", "failed_run", &run).await),
                200
            );
        }
        let other = other.to_string();
        assert!(
            w.put_in(&agent, "mine", "agent_error_alert", &other)
                .await
                .is_ok()
        );

        // An approval without a task is for people.
        let (approval, now) = (Uuid::now_v7().to_string(), "2026-01-01T00:00:00.000Z");
        w.run(
            "INSERT INTO approvals (id, company_id, type, created_at, updated_at) \
             VALUES (?, ?, 'hire_agent', ?, ?)",
            &[&approval, &w.company.to_string(), now, now],
        )
        .await;
        let put = w.put_in(&agent, "mine", "approval", &approval).await;
        assert_eq!(status_of(put), 404);
        assert!(
            w.put_in(&w.ann, "mine", "approval", &approval)
                .await
                .is_ok()
        );
        assert_eq!(w.within(&agent, "mine").await.len(), 3);
        assert_eq!(w.within(&w.ann, "mine").await.len(), 6);

        let company = w.state.store.create_company("Else", "ELS").await.unwrap();
        let stranger = w.helper(company.id);
        assert_eq!(status_of(w.queue(&stranger, "mine").await), 404);
        assert_eq!(status_of(w.queue(&Actor::None, "mine").await), 401);
        w.run("UPDATE agents SET status = 'pending_approval'", &[])
            .await;
        assert_eq!(status_of(w.queue(&agent, "more").await), 403);
    }

    #[tokio::test]
    async fn it_is_said_by_when_to_decide() {
        let w = World::new().await;
        let task = w.task("Open", "in_review", &w.ann, false).await;
        let read = |by: &Actor| {
            let (state, cid) = w.here();
            let at = Path((cid, "review".to_owned(), task.to_string()));
            read_triage(state, by.clone(), at)
        };
        assert_eq!(read(&w.ann).await.unwrap().0, json!(null));
        let saved = w
            .triage(&w.ann, task, json!({ "decideBy": "this_week" }))
            .await;
        assert_eq!(saved.unwrap()["version"], 1);
        let later = (now() + Duration::days(2)).replace_nanosecond(0).unwrap();
        let there = later.to_offset(time::UtcOffset::from_hms(2, 0, 0).unwrap());
        let until = json!({ "snoozedUntil": there.format(&Rfc3339).unwrap() });
        let saved = w.triage(&w.helper(w.company), task, until).await.unwrap();
        assert_eq!(saved["decideBy"], "this_week");
        assert_eq!(saved["snoozedUntil"], json!(fmt_time(later)));
        assert_eq!(
            (&saved["setByType"], &saved["version"]),
            (&json!("agent"), &json!(2))
        );
        assert_eq!(saved["setByUserId"], json!(null));
        assert_eq!(id_in(&saved["setByAgentId"]), w.writer);
        let saved = w
            .triage(&w.ben, task, json!({ "decideBy": "2028-02-29" }))
            .await;
        assert_eq!(saved.unwrap()["decideBy"], "2028-02-29");
        let saved = w.triage(
            &w.ben,
            task,
            json!({ "decideBy": null, "snoozedUntil": null }),
        );
        let saved = saved.await.unwrap();
        assert_eq!(
            (&saved["decideBy"], &saved["snoozedUntil"]),
            (&json!(null), &json!(null))
        );
        for bad in [
            json!({}),
            json!({ "decideBy": "soon" }),
            json!({ "decideBy": "2027-02-29" }),
            json!({ "snoozedUntil": "2027-01-01" }),
            json!({ "snoozedUntil": "2099-01-01T00:00:00Z" }),
            json!({ "version": 1 }),
        ] {
            assert_eq!(status_of(w.triage(&w.ann, task, bad).await), 422);
        }
        let own = w.task("Own", "in_review", &w.ann, true).await;
        let today = json!({ "decideBy": "today" });
        assert_eq!(status_of(w.triage(&w.ben, own, today).await), 404);
    }

    #[tokio::test]
    async fn what_waits_is_laid_aside_and_taken_back() {
        let w = World::new().await;
        let task = w.task("Open", "in_review", &w.ann, false).await;
        let id = task.to_string();
        let kept = w
            .shelf(&w.ann, "review", &id, Shelf::Keep(true))
            .await
            .unwrap();
        assert_eq!((&kept["keep"], &kept["version"]), (&json!(true), &json!(2)));
        let aside = w
            .shelf(&w.ann, "review", &id, Shelf::Archive)
            .await
            .unwrap();
        assert_eq!(aside["archivedReason"], "manual");
        assert_eq!(aside["archivedByType"], "user");
        assert_eq!(
            (&aside["archiveVersion"], &aside["keep"]),
            (&json!(1), &json!(true))
        );
        let again = w
            .shelf(&w.ben, "review", &id, Shelf::Archive)
            .await
            .unwrap();
        assert_eq!(again.0, aside.0);

        // Something happened to it, and it does not wait any more.
        w.run(
            "UPDATE issues SET status = 'done', updated_at = '2027-01-01T00:00:00.000Z' \
             WHERE id = ?",
            &[&id],
        )
        .await;
        let back = w
            .shelf(&w.helper(w.company), "review", &id, Shelf::Revive)
            .await;
        let back = back.unwrap();
        assert_eq!(back["archivedAt"], json!(null));
        assert_eq!(back["archivedByUserId"], json!(null));
        assert_eq!(back["sourceActivityAt"], "2027-01-01T00:00:00.000Z");
        assert_eq!(
            (&back["version"], &back["archiveVersion"]),
            (&json!(5), &json!(1))
        );

        // What never waited is not there.
        let other = w.task("Other", "todo", &w.ann, false).await.to_string();
        let own = w.task("Own", "in_review", &w.ann, true).await.to_string();
        for (by, kind, id) in [
            (&w.ann, "review", &other),
            (&w.ann, "blocker_attention", &other),
            (&w.ann, "productivity_review", &id),
            (&w.ann, "agent_error_alert", &w.writer.to_string()),
            (&w.ben, "review", &own),
        ] {
            let aside = w.shelf(by, kind, id, Shelf::Archive).await;
            assert_eq!(status_of(aside), 404, "{kind}");
        }
        let run = w.failed_run(w.writer, None).await;
        let aside = w.shelf(&w.ann, "failed_run", &run, Shelf::Archive).await;
        assert_eq!(
            aside.unwrap()["sourceActivityAt"],
            "2026-01-01T00:00:00.000Z"
        );
    }
}
