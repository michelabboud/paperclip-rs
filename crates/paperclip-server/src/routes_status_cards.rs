//! Status cards (W4-16, with the reads of W4-11 and W4-12). Plan and what
//! differs from TS: `docs/plans/parity/w4-16-status-cards.md`. Mirrors TS
//! `routes/status-cards.ts`.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use paperclip_db::IssueCreator;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::status_cards::{CardUpdate, StatusCard};
use paperclip_domain::{SUB_CENTS_PER_CENT, now};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_company_search::{
    SavedSearch, admit_search, resolve_search_scope, search_company,
};
use crate::routes_core::path_uuid;
use crate::routes_privacy::note_change;
use crate::routes_summary_slots::bounded;
use crate::services::agent_files::to_the_end;
use crate::services::authorization::{issue_creator, require_read_scope};
use crate::services::status_card_rules::{Fingerprint, Policy};
use crate::services::status_cards::{
    self as cards, Asked, Edit, MANUAL, Refresh, Searches, Text, are_enabled, start_of_day,
    watched_by,
};

const MOST_PROMPT: usize = 20_000;
/// Of a prompt that an agent makes up.
const MOST_PROMPT_OF_AN_AGENT: usize = 4_000;
const MOST_TITLE: usize = 300;
const MOST_CHANGE_SUMMARY: usize = 2_000;
const MOST_MARKDOWN: usize = 200_000;
const MOST_MODEL: usize = 200;
const MOST_QUERIES: usize = 10;

type Answer = Result<Json<Value>, ApiError>;
type Told = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/status-cards", get(list).post(create))
        .route(
            "/api/status-cards/{id}",
            get(read).patch(change).delete(remove),
        )
        .route("/api/status-cards/{id}/updates", get(updates))
        .route("/api/status-cards/{id}/summary-revisions", get(texts))
        .route("/api/status-cards/{id}/dry-run", get(try_out))
        .route("/api/status-cards/{id}/recompile", post(recompile))
        .route("/api/status-cards/{id}/refresh", post(refresh))
        .route("/api/status-cards/{id}/query", put(write_searches))
        .route("/api/status-cards/{id}/summary", put(write_text))
}

fn sent<T: DeserializeOwned>(body: Value) -> Result<T, ApiError> {
    serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))
}

async fn assert_enabled(state: &AppState) -> Result<(), ApiError> {
    match are_enabled(state).await? {
        true => Ok(()),
        false => Err(ApiError::not_found("Status cards are not enabled")),
    }
}

/// A card, for whoever belongs to its company.
struct Found {
    state: AppState,
    actor: Actor,
    scope: ReadScope,
    card: StatusCard,
}

impl Found {
    async fn by(state: AppState, actor: Actor, id: &str) -> Result<Self, ApiError> {
        let scope = require_read_scope(&actor)?;
        assert_enabled(&state).await?;
        let missing = || ApiError::not_found("Status card not found");
        let id = Uuid::parse_str(id).map_err(|_| missing())?;
        let card = cards::card(&state, id).await?;
        if !actor.can_access_company(card.company) {
            return Err(missing());
        }
        Ok(Self {
            state,
            actor,
            scope,
            card,
        })
    }

    /// Whether they may change it, or have it written.
    async fn to_manage(state: AppState, actor: Actor, id: &str) -> Result<Self, ApiError> {
        let found = Self::by(state, actor, id).await?;
        let company = found.card.company;
        assert_company_permission(&found.state, &found.actor, company, "tasks:assign").await?;
        if let Actor::Agent { agent_id, .. } = &found.actor
            && found.card.created_by_agent != Some(*agent_id)
        {
            return Err(ApiError::forbidden(
                "Agents can only manage status cards they authored",
            ));
        }
        Ok(found)
    }

    fn by_whom(&self) -> IssueCreator {
        issue_creator(&self.actor)
    }

    async fn shown(&self, card: &StatusCard) -> Result<Value, ApiError> {
        shown(&self.state, &self.scope, card).await
    }

    async fn note(&self, action: &str, details: Value) {
        let (company, on) = (self.card.company, ("status_card", self.card.id));
        note_change(&self.state, &self.actor, company, action, on, &details).await;
    }

    /// What came of asking for searches or a text.
    async fn answer(&self, asked: &Asked) -> Result<Value, ApiError> {
        let mut answer = json!({
            "card": self.shown(&asked.card).await?,
            "generatingIssue": null,
            "alreadyGenerating": asked.already,
        });
        if let Some(task) = asked.task {
            let ids = BTreeSet::from([task]);
            let company = self.card.company;
            let store = &self.state.store;
            let readable = store.readable_issue_ids(company, &self.scope, &ids).await?;
            if readable.contains(&task) {
                let task = store.get_issue(task).await?;
                answer["generatingIssue"] = json!({
                    "id": task.id,
                    "identifier": task.identifier,
                    "title": task.title,
                    "status": task.status,
                    "assigneeAgentId": task.assignee_agent_id,
                });
            }
        }
        Ok(answer)
    }
}

/// Sub-cents as cents, whole where they are.
fn cents(sub_cents: i64) -> Value {
    if sub_cents % SUB_CENTS_PER_CENT == 0 {
        json!(sub_cents / SUB_CENTS_PER_CENT)
    } else {
        json!(sub_cents as f64 / SUB_CENTS_PER_CENT as f64)
    }
}

/// The searches of a card, without the projects that this reader may not know
/// of.
async fn shown_queries(
    state: &AppState,
    scope: &ReadScope,
    card: &StatusCard,
) -> Result<Vec<Value>, ApiError> {
    let project = |query: &Value| query["projectId"].as_str().and_then(|id| id.parse().ok());
    let projects: BTreeSet<Uuid> = card.queries.iter().filter_map(project).collect();
    let projects = state
        .store
        .readable_project_ids(card.company, scope, &projects)
        .await?;
    let mut queries = card.queries.clone();
    for query in &mut queries {
        if project(query).is_some_and(|id| !projects.contains(&id)) {
            query["projectId"] = Value::Null;
        }
    }
    Ok(queries)
}

/// A card as this reader may see it.
async fn shown(state: &AppState, scope: &ReadScope, card: &StatusCard) -> Result<Value, ApiError> {
    let (store, company) = (&state.store, card.company);
    let watched = watched_by(card)?;
    let hidden = store.unreadable_issue_ids(company, scope, &watched).await?;
    let mut fingerprint: Option<Fingerprint> = match &card.fingerprint {
        Some(saved) => Some(
            serde_json::from_value(saved.clone())
                .map_err(|err| ApiError::internal(err.to_string()))?,
        ),
        None => None,
    };
    if let Some(seen) = &mut fingerprint {
        seen.retain(|id, _| !hidden.contains(id));
    }
    let text = store.readable_text(company, card.document, scope).await?;
    let redacted = !hidden.is_empty() || (text.is_none() && card.document.is_some());
    let text = text.filter(|_| !redacted);
    let mentioned: Vec<&Uuid> = card.mentioned.difference(&hidden).collect();
    let task: BTreeSet<Uuid> = card.generating.into_iter().collect();
    let task = store.readable_issue_ids(company, scope, &task).await?;

    let queries = shown_queries(state, scope, card).await?;
    let today = start_of_day(now());
    let spent = store.status_card_spent(card.id, &today).await?;
    let mut shown = json!({
        "id": card.id,
        "companyId": company,
        "createdByUserId": card.created_by_user,
        "createdByAgentId": card.created_by_agent,
        "title": card.title,
        "titlePinned": card.title_pinned,
        "interestPrompt": card.prompt,
        "queries": queries,
        "queryVersion": card.query_version,
        "queryCompiledAt": card.query_compiled_at,
        "queryCompiledByAgentId": card.query_compiled_by,
        "agentId": card.agent,
        "refreshPolicy": cards::policy_of(card)?,
        "state": card.state,
        "pendingChangeCount": card.pending_changes,
        "pendingChangeHash": card.pending_hash,
        "lastChangeAt": card.changed_at,
        "fingerprint": fingerprint,
        "fingerprintAt": card.fingerprint_at,
        "mentionedIssueIds": mentioned,
        "documentId": card.document.filter(|_| !redacted),
        "lastUpdateRunKind": card.last_kind,
        "lastGeneratedAt": card.last_generated_at,
        "lastModel": card.last_model,
        "generatingIssueId": task.first(),
        "failureReason": card.failure_reason,
        "nextEvalAt": card.next_eval_at,
        "archivedAt": card.archived_at,
        "archivedByUserId": card.archived_by_user,
        "archivedByAgentId": card.archived_by_agent,
        "createdAt": card.created_at,
        "updatedAt": card.updated_at,
        "summaryBody": text.map(|text| text["body"].clone()),
        "watchedIssueCount": watched.len() - hidden.len(),
        "privacyRedacted": redacted,
        "todayTokens": spent.input_tokens + spent.output_tokens,
        "todayCostCents": cents(spent.sub_cents),
    });
    let prefix = store.get_company(company).await?.issue_prefix;
    if !prefix.trim().is_empty() {
        shown["href"] = json!(format!("/{prefix}/status/{}", card.id));
    }
    Ok(shown)
}

/// The company, when whoever asks belongs to it and there are cards.
async fn opened(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company = path_uuid(cid)?;
    actor.require_company(company)?;
    state.store.get_company(company).await?;
    assert_enabled(state).await?;
    Ok(company)
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    archived: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Answer {
    let company = opened(&state, &actor, &cid).await?;
    let scope = require_read_scope(&actor)?;
    let said = query.map(|Query(query)| query.archived);
    let archived = match said.as_ref().map(Option::as_deref) {
        Ok(None | Some("false")) => false,
        Ok(Some("true")) => true,
        _ => {
            return Err(ApiError::bad_request("archived must be true or false"));
        }
    };
    state.store.settle_status_cards().await?;
    let mut all = Vec::new();
    for card in state.store.status_cards(company, archived).await? {
        all.push(shown(&state, &scope, &card).await?);
    }
    Ok(Json(Value::Array(all)))
}

async fn read(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    let found = Found::by(state, actor, &id).await?;
    Ok(Json(found.shown(&found.card).await?))
}

/// What a card is made of, or changed to.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CardBody {
    interest_prompt: Option<String>,
    title: Option<String>,
    title_pinned: Option<bool>,
    agent_id: Option<Uuid>,
    refresh_policy: Option<Policy>,
    archived: Option<bool>,
}

impl CardBody {
    /// Tell apart what is empty and what is not said.
    fn edit(self, body: &Value, actor: &Actor) -> Result<Edit, ApiError> {
        let said = |key: &str| body.get(key).is_some();
        for key in ["interestPrompt", "titlePinned", "refreshPolicy", "archived"] {
            if body.get(key).is_some_and(Value::is_null) {
                return Err(ApiError::validation(format!("{key} must not be null")));
            }
        }
        let title = self.title.as_deref();
        let title = title.map(|title| bounded(title, "title", MOST_TITLE));
        let prompt = self.interest_prompt.as_deref();
        let prompt = prompt.map(|prompt| bounded(prompt, "interestPrompt", MOST_PROMPT));
        let prompt = prompt.transpose()?;
        if matches!(actor, Actor::Agent { .. })
            && let Some(prompt) = &prompt
            && prompt.encode_utf16().count() > MOST_PROMPT_OF_AN_AGENT
        {
            return Err(ApiError::validation(format!(
                "Agent-authored status card prompts cannot exceed {MOST_PROMPT_OF_AN_AGENT} characters"
            )));
        }
        if let Some(policy) = &self.refresh_policy {
            policy.check().map_err(ApiError::validation)?;
        }
        Ok(Edit {
            title: said("title").then_some(title.transpose()?),
            title_pinned: self.title_pinned,
            prompt,
            agent: said("agentId").then_some(self.agent_id),
            policy: self.refresh_policy,
            archived: self.archived,
        })
    }
}

async fn create(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Told {
    let company = opened(&state, &actor, &cid).await?;
    assert_company_permission(&state, &actor, company, "tasks:assign").await?;
    let new = sent::<CardBody>(body.clone())?.edit(&body, &actor)?;
    let prompt = new
        .prompt
        .ok_or_else(|| ApiError::validation("interestPrompt is required"))?;
    let policy = new.policy.unwrap_or_default();
    let agent = new.agent.flatten();
    if let Some(agent) = agent {
        cards::check_agent(&state, company, agent).await?;
    }
    let by = issue_creator(&actor);
    let mut card = StatusCard::new(company, prompt, json!(policy));
    card.title = new.title.flatten();
    card.title_pinned = new.title_pinned.unwrap_or_default();
    card.agent = agent;
    card.created_by_user.clone_from(&by.user_id);
    card.created_by_agent = by.agent_id;
    to_the_end(async move {
        let card = Box::pin(cards::add_card(&state, card, &by)).await?;
        let found = Found {
            scope: require_read_scope(&actor)?,
            state,
            actor,
            card,
        };
        let details = json!({ "state": found.card.state });
        found.note("status_card.created", details).await;
        let shown = found.shown(&found.card).await?;
        Ok((StatusCode::CREATED, Json(shown)))
    })
    .await
}

async fn change(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let found = Found::to_manage(state, actor, &id).await?;
    let edit = sent::<CardBody>(body.clone())?.edit(&body, &found.actor)?;
    let known = [
        "interestPrompt",
        "title",
        "titlePinned",
        "agentId",
        "refreshPolicy",
        "archived",
    ];
    let fields: Vec<&str> = known
        .into_iter()
        .filter(|key| body.get(*key).is_some())
        .collect();
    if fields.is_empty() {
        return Err(ApiError::validation("At least one field is required"));
    }
    to_the_end(async move {
        let by = found.by_whom();
        let card = cards::edit(&found.state, found.card.id, &edit, &by);
        let card = Box::pin(card).await?;
        let archived = card.archived_at.is_some();
        let details = json!({ "fields": fields, "archived": archived });
        found.note("status_card.updated", details).await;
        Ok(Json(found.shown(&card).await?))
    })
    .await
}

async fn remove(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let found = Found::to_manage(state, actor, &id).await?;
    to_the_end(async move {
        cards::delete(&found.state, &found.card).await?;
        found.note("status_card.deleted", json!({})).await;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

fn shown_update(
    update: &CardUpdate,
    card: Uuid,
    readable: &BTreeSet<Uuid>,
    hidden: &BTreeSet<Uuid>,
) -> Value {
    let of = |change: &Value| change["issueId"].as_str().and_then(|id| id.parse().ok());
    let changes = update.changes.as_array().cloned().unwrap_or_default();
    let told = changes.len();
    let changes: Vec<Value> = changes
        .into_iter()
        .filter(|change| of(change).is_some_and(|id| !hidden.contains(&id)))
        .collect();
    let all = changes.len() == told;
    let task = update.task.filter(|task| readable.contains(task));
    json!({
        "id": update.id,
        "cardId": card,
        "kind": update.kind,
        "trigger": update.trigger,
        "generationIssueId": task,
        "runId": update.run.filter(|_| task.is_some()),
        "changes": changes,
        "inputTokens": update.cost.input_tokens,
        "outputTokens": update.cost.output_tokens,
        "costCents": cents(update.cost.sub_cents),
        "model": update.model,
        "queryVersion": update.query_version,
        // It can say what the changes were.
        "changeSummary": update.change_summary.as_ref().filter(|_| all),
        "startedAt": update.started_at,
        "finishedAt": update.finished_at,
        "status": update.status,
        "error": update.error,
    })
}

async fn updates(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    let found = Found::by(state, actor, &id).await?;
    let (store, company) = (&found.state.store, found.card.company);
    let all = store.status_card_updates(found.card.id).await?;
    let named = |update: &CardUpdate| -> Vec<Uuid> {
        let changes = update.changes.as_array().into_iter().flatten();
        changes
            .filter_map(|change| change["issueId"].as_str()?.parse().ok())
            .collect()
    };
    let named: BTreeSet<Uuid> = all.iter().flat_map(named).collect();
    let hidden = store
        .unreadable_issue_ids(company, &found.scope, &named)
        .await?;
    let tasks: BTreeSet<Uuid> = all.iter().filter_map(|update| update.task).collect();
    let readable = store
        .readable_issue_ids(company, &found.scope, &tasks)
        .await?;
    // A text can be hidden from this reader for a task that no change names.
    let texts = store
        .readable_revisions(company, found.card.document, &found.scope, i64::MAX)
        .await?;
    let said: BTreeSet<&str> = texts
        .iter()
        .filter_map(|text| text["changeSummary"].as_str())
        .collect();
    let shown = all.iter().map(|update| {
        let mut shown = shown_update(update, found.card.id, &readable, &hidden);
        let is_text = update.kind != "compile" && update.status == "ok";
        if is_text
            && !shown["changeSummary"]
                .as_str()
                .is_some_and(|one| said.contains(one))
        {
            shown["changeSummary"] = Value::Null;
        }
        shown
    });
    Ok(Json(Value::Array(shown.collect())))
}

async fn texts(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    let found = Found::by(state, actor, &id).await?;
    let (store, card) = (&found.state.store, &found.card);
    let all = store
        .readable_revisions(card.company, card.document, &found.scope, i64::MAX)
        .await?;
    let shown = all.iter().map(|text| {
        let keys = [
            "id",
            "revisionNumber",
            "title",
            "body",
            "changeSummary",
            "createdAt",
        ];
        let kept: BTreeMap<_, _> = keys.into_iter().map(|key| (key, &text[key])).collect();
        json!(kept)
    });
    Ok(Json(Value::Array(shown.collect())))
}

/// What the searches of a card find for whoever asks.
async fn try_out(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    let found = Found::by(state, actor, &id).await?;
    let (state, card, scope) = (&found.state, &found.card, &found.scope);
    resolve_search_scope(state, &found.actor, card.company).await?;
    let mut queries = Vec::with_capacity(card.queries.len());
    let shown = shown_queries(state, scope, card).await?;
    for (query, shown) in card.queries.iter().zip(shown) {
        admit_search(card.company, &found.actor)?;
        let search = SavedSearch::parse(query)?;
        let result = search_company(state, &found.actor, card.company, &search).await?;
        queries.push(json!({ "query": shown, "result": result }));
    }
    let named = state
        .store
        .watched_tasks(card.company, scope, &card.mentioned)
        .await?;
    let named = named.iter().map(|task| {
        json!({
            "id": task.id,
            "identifier": task.identifier,
            "title": paperclip_domain::redaction::redact_text(&task.title),
            "status": task.status,
            "displayStatus": task.status,
            "priority": task.priority,
            "assigneeAgentId": task.assignee_agent,
            "assigneeUserId": task.assignee_user,
            "projectId": task.project,
            "updatedAt": task.updated_at,
        })
    });
    Ok(Json(json!({
        "cardId": card.id,
        "queryVersion": card.query_version,
        "queries": queries,
        "mentionedIssues": named.collect::<Vec<_>>(),
    })))
}

async fn recompile(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Told {
    let found = Found::to_manage(state, actor, &id).await?;
    to_the_end(async move {
        let by = found.by_whom();
        let work = cards::compile(&found.state, found.card.id, &by);
        let asked = Box::pin(work).await?;
        let details = json!({
            "generatingIssueId": asked.task,
            "alreadyGenerating": asked.already,
        });
        found.note("status_card.recompile_requested", details).await;
        let status = match asked.already {
            true => StatusCode::OK,
            false => StatusCode::ACCEPTED,
        };
        Ok((status, Json(found.answer(&asked).await?)))
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct RefreshBody {
    #[serde(default)]
    full: bool,
}

async fn refresh(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Told {
    let found = Found::to_manage(state, actor, &id).await?;
    let RefreshBody { full } = match body {
        Some(Json(body)) => sent(body)?,
        None => RefreshBody::default(),
    };
    to_the_end(async move {
        let how = Refresh {
            full,
            trigger: MANUAL,
        };
        let by = found.by_whom();
        let work = cards::refresh(&found.state, found.card.id, how, &by);
        let asked = Box::pin(work).await?;
        let enqueued = asked.task.is_some() && !asked.already;
        let details = json!({
            "full": full,
            "generatingIssueId": asked.task,
            "alreadyGenerating": asked.already,
            "enqueued": enqueued,
        });
        found.note("status_card.refresh_requested", details).await;
        let mut answer = found.answer(&asked).await?;
        answer["enqueued"] = json!(enqueued);
        if let Some(kind) = asked.kind {
            answer["kind"] = json!(kind);
            let named = asked.changes.iter().map(|change| change.issue_id);
            let hidden = found
                .state
                .store
                .unreadable_issue_ids(found.card.company, &found.scope, &named.collect())
                .await?;
            let mut changes = asked.changes;
            changes.retain(|change| !hidden.contains(&change.issue_id));
            answer["changes"] = json!(changes);
        }
        let status = match enqueued {
            true => StatusCode::ACCEPTED,
            false => StatusCode::OK,
        };
        Ok((status, Json(answer)))
    })
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchesBody {
    queries: Vec<Value>,
    title: String,
    change_summary: String,
    generation_issue_id: Uuid,
}

async fn write_searches(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let found = Found::by(state, actor, &id).await?;
    let body: SearchesBody = sent(body)?;
    if body.queries.is_empty() || body.queries.len() > MOST_QUERIES {
        return Err(ApiError::validation(format!(
            "queries must have 1 to {MOST_QUERIES} entries"
        )));
    }
    let queries = body.queries.iter().map(SavedSearch::parse);
    let new = Searches {
        task: body.generation_issue_id,
        queries: queries.collect::<Result<_, _>>()?,
        title: bounded(&body.title, "title", MOST_TITLE)?,
        change_summary: bounded(&body.change_summary, "changeSummary", MOST_CHANGE_SUMMARY)?,
    };
    to_the_end(async move {
        let work = cards::save_searches(&found.state, found.card.id, &found.actor, &new);
        let card = Box::pin(work).await?;
        let details = json!({
            "queryVersion": card.query_version,
            "generationIssueId": new.task,
        });
        found.note("status_card.query_written", details).await;
        Ok(Json(found.shown(&card).await?))
    })
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextBody {
    markdown: String,
    title: Option<String>,
    change_summary: String,
    generation_issue_id: Uuid,
    model: Option<String>,
}

async fn write_text(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let found = Found::by(state, actor, &id).await?;
    let body: TextBody = sent(body)?;
    let title = body.title.as_deref();
    let model = body.model.as_deref();
    let new = Text {
        task: body.generation_issue_id,
        markdown: bounded(&body.markdown, "markdown", MOST_MARKDOWN)?,
        title: title
            .map(|title| bounded(title, "title", MOST_TITLE))
            .transpose()?,
        change_summary: bounded(&body.change_summary, "changeSummary", MOST_CHANGE_SUMMARY)?,
        model: model
            .map(|model| bounded(model, "model", MOST_MODEL))
            .transpose()?,
    };
    to_the_end(async move {
        let work = cards::save_text(&found.state, found.card.id, &found.actor, &new);
        let (card, revision) = Box::pin(work).await?;
        // What it says stays out of the feed, as it can name tasks that
        // are closed later.
        let details = json!({
            "queryVersion": card.query_version,
            "generationIssueId": new.task,
            "documentId": card.document,
        });
        found.note("status_card.summary_written", details).await;
        let (store, scope) = (&found.state.store, &found.scope);
        let document = store.readable_text(card.company, card.document, scope);
        let document = document.await?;
        let all = store
            .readable_revisions(card.company, card.document, scope, 1)
            .await?;
        let saved = all.into_iter().find(|one| one["id"] == json!(revision));
        Ok(Json(json!({
            "card": found.shown(&card).await?,
            "document": document,
            "revision": saved,
        })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::status_cards::write_due;

    impl World {
        async fn with_cards() -> Self {
            let world = Self::new().await;
            let on = json!({ "enableStatusCards": true });
            let store = &world.state.store;
            store.set_instance_experimental(&on).await.unwrap();
            world
        }

        async fn add(&self, by: &Actor, more: Value) -> Told {
            let mut body = json!({ "interestPrompt": "Whatever is blocked" });
            for (key, value) in more.as_object().unwrap() {
                body[key] = value.clone();
            }
            let company = Path(self.company.to_string());
            create(State(self.state.clone()), by.clone(), company, Json(body)).await
        }

        async fn card(&self, by: &Actor, id: Uuid) -> Value {
            let id = Path(id.to_string());
            let shown = read(State(self.state.clone()), by.clone(), id).await;
            shown.unwrap().0
        }

        async fn edit(&self, by: &Actor, id: Uuid, body: Value) -> Answer {
            let id = Path(id.to_string());
            change(State(self.state.clone()), by.clone(), id, Json(body)).await
        }

        async fn ask(&self, by: &Actor, id: Uuid) -> Told {
            refresh(
                State(self.state.clone()),
                by.clone(),
                Path(id.to_string()),
                None,
            )
            .await
        }

        async fn search(&self, by: &Actor, id: Uuid, task: Uuid) -> Answer {
            let body = json!({
                "queries": [{ "scope": "issues", "status": ["blocked"] }],
                "title": "Blocked work",
                "changeSummary": "One search",
                "generationIssueId": task,
            });
            let id = Path(id.to_string());
            write_searches(State(self.state.clone()), by.clone(), id, Json(body)).await
        }

        async fn say(&self, by: &Actor, id: Uuid, task: Uuid, text: &str) -> Answer {
            let body = json!({
                "markdown": text,
                "changeSummary": format!("Says {text}"),
                "generationIssueId": task,
                "model": "small",
            });
            let id = Path(id.to_string());
            write_text(State(self.state.clone()), by.clone(), id, Json(body)).await
        }

        /// A card of Ann with its first text.
        async fn written(&self, more: Value) -> Uuid {
            let (_, made) = self.add(&self.ann, more).await.unwrap();
            let (id, task) = (id_in(&made["id"]), id_in(&made["generatingIssueId"]));
            let works = self.on(task).await;
            let _ = self.search(&works, id, task).await.unwrap();
            let _ = self.say(&works, id, task, "First.").await.unwrap();
            self.end_runs().await;
            id
        }

        /// Only Ann may read this task from now on.
        async fn close(&self, task: Uuid) {
            let private = "UPDATE issues SET visibility = 'private', \
                           privacy_root_issue_id = id WHERE id = ?";
            self.run(private, &[&task.to_string()]).await;
        }

        async fn history(&self, by: &Actor, id: Uuid) -> Vec<Value> {
            let id = Path(id.to_string());
            let shown = updates(State(self.state.clone()), by.clone(), id).await;
            shown.unwrap().0.as_array().unwrap().clone()
        }

        async fn bodies(&self, by: &Actor, id: Uuid) -> Vec<String> {
            let id = Path(id.to_string());
            let shown = texts(State(self.state.clone()), by.clone(), id).await;
            let shown = shown.unwrap().0;
            let all = shown.as_array().unwrap().iter();
            all.map(|one| one["body"].as_str().unwrap().to_owned())
                .collect()
        }
    }

    #[tokio::test]
    async fn a_card_gets_searches_and_a_text_from_one_task() {
        let w = World::with_cards().await;
        let engine = w.task("Fix the engine", "blocked", &w.ann, false).await;
        w.task("Ann's secret", "blocked", &w.ann, true).await;
        let (status, made) = w.add(&w.ann, json!({})).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(made["state"], "compiling");
        assert_eq!(made["href"], format!("/SUM/status/{}", id_in(&made["id"])));
        let (id, task) = (id_in(&made["id"]), id_in(&made["generatingIssueId"]));
        let told = w.state.store.get_issue(task).await.unwrap();
        assert!(told.description.unwrap().contains("Whatever is blocked"));

        let works = w.on(task).await;
        assert_eq!(status_of(w.say(&works, id, task, "Early.").await), 409);
        assert_eq!(status_of(w.search(&w.ann, id, task).await), 403);
        let elsewhere = w.search(&works, id, Uuid::now_v7()).await;
        assert_eq!(status_of(elsewhere), 403);
        let card = w.search(&works, id, task).await.unwrap();
        assert_eq!(card["title"], "Blocked work");
        assert_eq!(card["queryVersion"], 1);
        assert_eq!(card["queries"][0]["status"], json!(["blocked"]));

        let tried = try_out(State(w.state.clone()), works.clone(), Path(id.to_string()));
        let tried = tried.await.unwrap();
        let found = tried["queries"][0]["result"]["results"].as_array().unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(id_in(&found[0]["issue"]["id"]), engine);

        let saved = w.say(&works, id, task, "Look at SUM-1.").await.unwrap();
        assert_eq!(saved["revision"]["revisionNumber"], 1);
        assert_eq!(status_of(w.say(&works, id, task, "Again.").await), 403);
        let card = w.card(&w.ben, id).await;
        assert_eq!(card["state"], "active");
        assert_eq!(card["summaryBody"], "Look at SUM-1.");
        assert_eq!(card["mentionedIssueIds"], json!([engine]));
        assert_eq!(card["watchedIssueCount"], 1);
        assert_eq!(card["generatingIssueId"], json!(null));
        let kinds: Vec<_> = w
            .history(&w.ben, id)
            .await
            .iter()
            .map(|one| (one["kind"].clone(), one["status"].clone()))
            .collect();
        assert_eq!(kinds.len(), 2);
        assert!(kinds.contains(&(json!("compile"), json!("ok"))));
        assert!(kinds.contains(&(json!("full"), json!("ok"))));
    }

    #[tokio::test]
    async fn a_card_is_patched_with_what_changed() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        let id = w.written(json!({})).await;
        let wheel = w.task("Fix the wheel", "blocked", &w.ann, false).await;
        let (status, asked) = w.ask(&w.ann, id).await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(asked["kind"], "incremental");
        assert_eq!(asked["changes"][0]["changeKind"], "new");
        assert_eq!(id_in(&asked["changes"][0]["issueId"]), wheel);
        let task = id_in(&asked["generatingIssue"]["id"]);
        let told = w.state.store.get_issue(task).await.unwrap();
        let told = told.description.unwrap();
        assert!(told.contains("Fix the wheel") && told.contains("First."));
        let (status, again) = w.ask(&w.ann, id).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["alreadyGenerating"], true);

        // Its run ends without a text.
        w.run("UPDATE heartbeat_runs SET status = 'failed'", &[])
            .await;
        let card = w.card(&w.ann, id).await;
        assert_eq!(card["state"], "error");
        assert!(card["failureReason"].is_string());
        assert_eq!(card["summaryBody"], "First.");
        assert_eq!(w.history(&w.ann, id).await[0]["status"], "failed");

        let (_, asked) = w.ask(&w.ann, id).await.unwrap();
        let task = id_in(&asked["generatingIssue"]["id"]);
        let works = w.on(task).await;
        let _ = w.say(&works, id, task, "Second.").await.unwrap();
        assert_eq!(w.bodies(&w.ann, id).await, ["Second.", "First."]);
    }

    #[tokio::test]
    async fn a_text_hides_with_a_task_it_was_written_from() {
        let w = World::with_cards().await;
        let engine = w.task("Fix the engine", "blocked", &w.ann, false).await;
        let id = w.written(json!({})).await;
        assert_eq!(w.bodies(&w.ben, id).await, ["First."]);
        w.close(engine).await;
        let engine = engine.to_string();
        let card = w.card(&w.ben, id).await;
        assert_eq!(card["privacyRedacted"], true);
        assert_eq!(card["summaryBody"], json!(null));
        assert_eq!(card["fingerprint"], json!({}));
        assert!(!card.to_string().contains(&engine));
        assert!(w.bodies(&w.ben, id).await.is_empty());
        for entry in w.history(&w.ben, id).await {
            assert!(!entry.to_string().contains("Says"));
        }
        assert_eq!(w.card(&w.ann, id).await["summaryBody"], "First.");
        assert_eq!(w.bodies(&w.ann, id).await, ["First."]);
    }

    #[tokio::test]
    async fn a_task_that_was_closed_is_not_told_again() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        let plan = w.task("Lay off team X", "blocked", &w.ann, false).await;
        let id = w.written(json!({})).await;
        w.close(plan).await;
        let (_, asked) = w.ask(&w.ann, id).await.unwrap();
        assert_eq!(asked["changes"][0]["changeKind"], "removed");
        assert_eq!(id_in(&asked["changes"][0]["issueId"]), plan);
        assert_eq!(asked["changes"][0]["from"], json!(null));
        let task = id_in(&asked["generatingIssue"]["id"]);
        let told = w.state.store.get_issue(task).await.unwrap();
        let told = told.description.unwrap();
        assert!(!told.contains("Lay off") && !told.contains(&plan.to_string()));
        assert!(!told.contains("First."));
        let works = w.on(task).await;
        let _ = w.say(&works, id, task, "All is well.").await.unwrap();
        w.end_runs().await;
        assert_eq!(w.bodies(&w.ben, id).await, ["All is well."]);
        let history = json!(w.history(&w.ben, id).await).to_string();
        assert!(!history.contains(&plan.to_string()));

        // Nobody else is told which task it was.
        let other = w.task("Fire Joe", "blocked", &w.ann, false).await;
        let (_, asked) = w.ask(&w.ann, id).await.unwrap();
        let task = id_in(&asked["generatingIssue"]["id"]);
        let works = w.on(task).await;
        let _ = w.say(&works, id, task, "Joe.").await.unwrap();
        w.end_runs().await;
        w.close(other).await;
        let (_, asked) = w.ask(&w.ben, id).await.unwrap();
        assert_eq!(asked["changes"], json!([]));
    }

    #[tokio::test]
    async fn a_text_hides_with_each_task_that_its_writer_was_told_of() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        // Closed between the searches and the text.
        let (_, made) = w.add(&w.ann, json!({})).await.unwrap();
        let (id, task) = (id_in(&made["id"]), id_in(&made["generatingIssueId"]));
        let plan = w.task("Lay off team X", "blocked", &w.ann, false).await;
        let works = w.on(task).await;
        let _ = w.search(&works, id, task).await.unwrap();
        w.close(plan).await;
        let _ = w.say(&works, id, task, "Team X goes.").await.unwrap();
        assert_eq!(w.bodies(&w.ann, id).await, ["Team X goes."]);
        assert!(w.bodies(&w.ben, id).await.is_empty());
        w.end_runs().await;

        // Told as a change, and closed after it left the list.
        let late = w.task("Sell the plant", "blocked", &w.ann, false).await;
        for text in ["Selling.", "Sold."] {
            let (_, asked) = w.ask(&w.ann, id).await.unwrap();
            let task = id_in(&asked["generatingIssue"]["id"]);
            let works = w.on(task).await;
            let _ = w.say(&works, id, task, text).await.unwrap();
            w.end_runs().await;
            let done = "UPDATE issues SET status = 'done' WHERE id = ?";
            w.run(done, &[&late.to_string()]).await;
        }
        assert_eq!(w.bodies(&w.ben, id).await, ["Sold.", "Selling."]);
        w.close(late).await;
        assert!(w.bodies(&w.ben, id).await.is_empty());
        assert_eq!(w.card(&w.ben, id).await["summaryBody"], json!(null));
    }

    #[tokio::test]
    async fn a_text_outlives_the_tasks_that_are_deleted() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        let gone = w.task("Fix the wheel", "blocked", &w.ann, false).await;
        let id = w.written(json!({})).await;
        w.state.store.delete_issue(gone).await.unwrap();
        assert_eq!(w.bodies(&w.ben, id).await, ["First."]);
        let (_, asked) = w.ask(&w.ann, id).await.unwrap();
        assert_eq!(asked["kind"], "incremental");
        let task = id_in(&asked["generatingIssue"]["id"]);
        let works = w.on(task).await;
        // It names the task that it writes in, too.
        let own = w.state.store.get_issue(task).await.unwrap().identifier;
        let text = format!("Second, by {}.", own.unwrap());
        let _ = w.say(&works, id, task, &text).await.unwrap();
        w.end_runs().await;
        assert_eq!(w.bodies(&w.ben, id).await, [text, "First.".to_owned()]);

        // Nobody gets to it as an ordinary document.
        let document = id_in(&w.card(&w.ann, id).await["documentId"]);
        let scope = require_read_scope(&w.ann).unwrap();
        let store = &w.state.store;
        let readable = store.document_readable(w.company, &scope, document).await;
        assert!(!readable.unwrap());
    }

    #[tokio::test]
    async fn the_task_that_wrote_is_there_only_while_it_is_worked_on() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        let (_, made) = w.add(&w.ann, json!({})).await.unwrap();
        let (id, task) = (id_in(&made["id"]), id_in(&made["generatingIssueId"]));
        let works = w.on(task).await;
        let _ = w.search(&works, id, task).await.unwrap();
        let _ = w.say(&works, id, task, "First.").await.unwrap();
        let ids = BTreeSet::from([task]);
        let (store, ben) = (&w.state.store, require_read_scope(&w.ben).unwrap());
        let seen = store.readable_issue_ids(w.company, &ben, &ids);
        assert!(seen.await.unwrap().contains(&task));
        let entry = &w.history(&w.ben, id).await[0];
        assert_eq!(id_in(&entry["generationIssueId"]), task);
        let run = id_in(&entry["runId"]);

        w.end_runs().await;
        let seen = store.readable_issue_ids(w.company, &ben, &ids);
        assert!(seen.await.unwrap().is_empty());
        let run = BTreeSet::from([run]);
        let runs = store.readable_run_ids(w.company, &ben, &run);
        assert!(runs.await.unwrap().is_empty());
        let entry = &w.history(&w.ben, id).await[0];
        assert_eq!(entry["generationIssueId"], json!(null));
        assert_eq!(entry["runId"], json!(null));
        let admin = ReadScope::Admin("admin".to_owned());
        let seen = store.readable_issue_ids(w.company, &admin, &ids);
        assert!(seen.await.unwrap().contains(&task));
    }

    #[tokio::test]
    async fn a_card_that_writes_itself_tries_again_after_a_failure() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        let policy = json!({ "mode": "interval", "intervalMinutes": 60 });
        let id = w.written(json!({ "refreshPolicy": policy })).await;
        let due = "UPDATE status_cards SET next_eval_at = '2026-01-01T00:00:00.000Z'";
        let fail = "UPDATE heartbeat_runs SET status = 'failed'";
        w.task("Fix the wheel", "blocked", &w.ann, false).await;
        for again in [true, true, true, true, false] {
            w.run(due, &[]).await;
            assert_eq!(write_due(&w.state).await.unwrap(), 1);
            w.run(fail, &[]).await;
            let card = w.card(&w.ann, id).await;
            assert_eq!(card["state"], "error");
            assert_eq!(card["nextEvalAt"].is_string(), again);
        }
        assert_eq!(write_due(&w.state).await.unwrap(), 0);
        let (_, asked) = w.ask(&w.ann, id).await.unwrap();
        let task = id_in(&asked["generatingIssue"]["id"]);
        let works = w.on(task).await;
        let _ = w.say(&works, id, task, "Second.").await.unwrap();
        let card = w.card(&w.ann, id).await;
        assert_eq!(card["state"], "active");
        assert!(card["nextEvalAt"].is_string());
    }

    #[tokio::test]
    async fn a_card_keeps_to_its_tokens_of_the_day() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        let policy = json!({ "mode": "interval", "intervalMinutes": 60, "dailyTokenCap": 100 });
        let id = w.written(json!({ "refreshPolicy": policy })).await;
        w.run(
            "INSERT INTO cost_events (id, company_id, agent_id, issue_id, provider, model, \
             input_tokens, output_tokens, amount_sub_cents, occurred_at, created_at) \
             SELECT 'cost', a.company_id, a.id, u.generation_issue_id, 'some', 'small', 60, 40, \
             250, u.started_at, u.started_at FROM agents a, status_card_updates u \
             WHERE u.kind = 'full' LIMIT 1",
            &[],
        )
        .await;
        w.task("Fix the wheel", "blocked", &w.ann, false).await;
        w.run(
            "UPDATE status_cards SET next_eval_at = '2026-01-01T00:00:00.000Z'",
            &[],
        )
        .await;
        assert_eq!(write_due(&w.state).await.unwrap(), 0);
        let card = w.card(&w.ann, id).await;
        assert_eq!(card["state"], "paused_budget");
        assert_eq!(card["todayTokens"], 100);
        assert!(card["nextEvalAt"].is_string());
        // Who asks for it gets it.
        let (status, _) = w.ask(&w.ann, id).await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn two_who_ask_at_once_get_one_text() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        let id = w.written(json!({})).await;
        let (one, two) = tokio::join!(w.ask(&w.ann, id), w.ask(&w.ben, id));
        let (one, two) = (one.unwrap(), two.unwrap());
        assert_eq!(
            one.1["generatingIssue"]["id"],
            two.1["generatingIssue"]["id"]
        );
        let began = [one.0, two.0];
        let began = began.iter().filter(|one| **one == StatusCode::ACCEPTED);
        assert_eq!(began.count(), 1);
        assert_eq!(w.history(&w.ann, id).await.len(), 3);
    }

    #[tokio::test]
    async fn only_the_run_that_works_on_it_writes_a_card() {
        let w = World::with_cards().await;
        let (_, made) = w.add(&w.ann, json!({})).await.unwrap();
        let (id, task) = (id_in(&made["id"]), id_in(&made["generatingIssueId"]));
        let works = w.on(task).await;
        let _ = w.search(&works, id, task).await.unwrap();
        let as_other = |agent: Uuid, run: Option<Uuid>| Actor::Agent {
            agent_id: agent,
            company_id: w.company,
            responsible_user_id: String::new(),
            run_id: run,
            relayed_human_user_id: None,
        };
        let run = works.run_id();
        for who in [
            as_other(Uuid::now_v7(), run),
            as_other(w.writer, None),
            as_other(w.writer, Some(Uuid::now_v7())),
        ] {
            assert_eq!(status_of(w.say(&who, id, task, "Mine.").await), 403);
        }
        // Its task went on to nobody.
        w.end_runs().await;
        assert_eq!(status_of(w.say(&works, id, task, "Late.").await), 403);
        assert!(w.bodies(&w.ann, id).await.is_empty());
    }

    #[tokio::test]
    async fn an_agent_has_a_few_cards_and_only_its_own() {
        let w = World::with_cards().await;
        let grants = [("tasks:assign".to_owned(), None)];
        let store = &w.state.store;
        store
            .set_principal_grants(w.company, "agent", &w.writer.to_string(), &grants, None)
            .await
            .unwrap();
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let (_, anns) = w.add(&w.ann, json!({})).await.unwrap();
        let title = json!({ "title": "Mine" });
        let refused = w.edit(&agent, id_in(&anns["id"]), title.clone()).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("cards they authored"), "{refused}");
        let mut last = Value::Null;
        for _ in 0..20 {
            last = w.add(&agent, json!({})).await.unwrap().1.0;
        }
        assert_eq!(status_of(w.add(&agent, json!({})).await), 422);
        let changed = w.edit(&agent, id_in(&last["id"]), title).await.unwrap();
        assert_eq!(changed["title"], "Mine");
        assert_eq!(id_in(&changed["createdByAgentId"]), w.writer);
    }

    #[tokio::test]
    async fn a_card_is_written_by_itself_when_something_changed() {
        let w = World::with_cards().await;
        let engine = w.task("Fix the engine", "blocked", &w.ann, false).await;
        let policy = json!({ "mode": "reactive", "debounceSeconds": 60 });
        let id = w.written(json!({ "refreshPolicy": policy })).await;
        assert_eq!(write_due(&w.state).await.unwrap(), 0);
        let quiet = w.card(&w.ann, id).await;
        assert_eq!(quiet["pendingChangeCount"], 0);
        assert_eq!(quiet["nextEvalAt"], json!(null));

        // Looked at a while ago.
        let look_again = || {
            let past = "UPDATE status_cards SET checked_at = '2026-01-01T00:00:00.000Z', \
                        last_change_at = CASE WHEN last_change_at IS NULL THEN NULL \
                          ELSE '2026-01-01T00:00:00.000Z' END, next_eval_at = NULL";
            w.run(past, &[])
        };
        look_again().await;
        let task = engine.to_string();
        w.run(
            "UPDATE issues SET title = 'New', status = 'done' WHERE id = ?",
            &[&task],
        )
        .await;
        assert_eq!(write_due(&w.state).await.unwrap(), 0);
        let waits = w.card(&w.ann, id).await;
        assert_eq!(waits["pendingChangeCount"], 1);
        assert!(waits["nextEvalAt"].is_string());
        look_again().await;
        assert_eq!(write_due(&w.state).await.unwrap(), 1);
        assert_eq!(write_due(&w.state).await.unwrap(), 0);
        let entry = &w.history(&w.ann, id).await[0];
        assert_eq!(entry["trigger"], "reactive");
        assert_eq!(entry["changes"][0]["changeKind"], "removed");

        let off = json!({ "enableStatusCards": false });
        w.state.store.set_instance_experimental(&off).await.unwrap();
        w.end_runs().await;
        look_again().await;
        assert_eq!(write_due(&w.state).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_card_is_changed_archived_and_brought_back() {
        let w = World::with_cards().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        let id = w.written(json!({})).await;
        for bad in [
            json!({}),
            json!({ "interestPrompt": " " }),
            json!({ "archived": null }),
            json!({ "refreshPolicy": { "mode": "interval" } }),
            json!({ "agentId": Uuid::now_v7() }),
        ] {
            assert_eq!(status_of(w.edit(&w.ann, id, bad).await), 422);
        }
        let each_hour = json!({ "mode": "interval", "intervalMinutes": 60 });
        let new = json!({ "title": "Mine", "titlePinned": true, "refreshPolicy": each_hour });
        let card = w.edit(&w.ann, id, new).await.unwrap();
        assert_eq!(card["title"], "Mine");
        assert!(card["nextEvalAt"].is_string());

        let (_, asked) = w.ask(&w.ann, id).await.unwrap();
        let task = id_in(&asked["generatingIssue"]["id"]);
        let card = w.edit(&w.ann, id, json!({ "archived": true })).await;
        let card = card.unwrap();
        assert!(card["archivedAt"].is_string());
        assert_eq!(card["nextEvalAt"], json!(null));
        let left = w.state.store.get_issue(task).await.unwrap();
        assert_eq!(left.status.as_str(), "cancelled");
        assert_eq!(status_of(w.ask(&w.ann, id).await), 422);
        let list_of = |archived: Option<&str>| {
            let query = ListQuery {
                archived: archived.map(str::to_owned),
            };
            let company = Path(w.company.to_string());
            list(
                State(w.state.clone()),
                w.ben.clone(),
                company,
                Ok(Query(query)),
            )
        };
        let count = |all: Answer| all.unwrap().as_array().unwrap().len();
        assert_eq!(count(list_of(None).await), 0);
        assert_eq!(count(list_of(Some("true")).await), 1);
        assert_eq!(status_of(list_of(Some("maybe")).await), 400);

        let card = w.edit(&w.ann, id, json!({ "archived": false })).await;
        let card = card.unwrap();
        assert_eq!(card["archivedAt"], json!(null));
        assert!(card["generatingIssueId"].is_string());
        let entry = &w.history(&w.ann, id).await[0];
        assert_eq!(
            (&entry["kind"], &entry["trigger"]),
            (&json!("full"), &json!("restore"))
        );

        // Other words make other searches.
        let new = json!({ "interestPrompt": "Whatever is late" });
        let card = w.edit(&w.ann, id, new).await.unwrap();
        assert_eq!(card["state"], "compiling");

        let gone = remove(State(w.state.clone()), w.ann.clone(), Path(id.to_string()));
        assert_eq!(gone.await.unwrap(), StatusCode::NO_CONTENT);
        let missing = read(State(w.state.clone()), w.ann.clone(), Path(id.to_string()));
        assert_eq!(status_of(missing.await), 404);
    }

    #[tokio::test]
    async fn cards_are_for_the_company_and_only_when_turned_on() {
        let w = World::with_cards().await;
        let (_, made) = w.add(&w.ann, json!({})).await.unwrap();
        let id = id_in(&made["id"]);
        let path = || Path(id.to_string());
        let nobody = read(State(w.state.clone()), Actor::None, path()).await;
        assert_eq!(status_of(nobody), 401);
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(status_of(w.add(&agent, json!({})).await), 403);
        assert_eq!(
            status_of(w.edit(&agent, id, json!({ "title": "x" })).await),
            403
        );
        let other = w
            .state
            .store
            .create_company("Other", "OTH")
            .await
            .unwrap()
            .id;
        let stranger = Actor::Agent {
            agent_id: w.writer,
            company_id: other,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let outside = read(State(w.state.clone()), stranger, path()).await;
        assert_eq!(status_of(outside), 404);

        // Without a Summarizer there is no card.
        w.run("UPDATE agents SET metadata = '{}'", &[]).await;
        assert_eq!(status_of(w.add(&w.ann, json!({})).await), 422);
        let all = w.state.store.status_cards(w.company, false).await.unwrap();
        assert_eq!(all.len(), 1);
        let off = json!({ "enableStatusCards": false });
        w.state.store.set_instance_experimental(&off).await.unwrap();
        let hidden = read(State(w.state.clone()), w.ann.clone(), path()).await;
        assert_eq!(status_of(hidden), 404);
    }
}
