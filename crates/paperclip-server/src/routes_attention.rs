//! What waits for a person: the feed, its numbers and its tasks (W4-17,
//! W4-13; TS `routes/attention.ts`). Plan: `docs/plans/parity/w4-17-attention.md`.

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use paperclip_db::decision_queues::{Source, SourceKind};
use paperclip_domain::now;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_decision_queues::seeds;
use crate::routes_issues::board_user_id;
use crate::services::attention::Viewer;
use crate::services::attention_feed::{Feed, View, Wanted};
use crate::services::attention_rules::at;
use crate::services::authorization::require_read_scope;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/attention", get(read_feed))
        .route("/api/companies/{cid}/attention/summary", get(read_summary))
        .route("/api/companies/{cid}/attention/tasks", get(read_tasks))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeedQuery {
    include_dismissed: Option<String>,
    archived: Option<String>,
    all: Option<String>,
    view: Option<String>,
    activity_since: Option<String>,
    activity_until: Option<String>,
    queue: Option<String>,
    cursor: Option<String>,
    sort: Option<String>,
    limit: Option<String>,
}

/// A value that has to say something when it is there.
fn said(value: Option<String>, name: &str) -> Result<Option<String>, ApiError> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value.trim() {
        "" => Err(ApiError::bad_request(format!(
            "{name} must be a non-empty string"
        ))),
        some => Ok(Some(some.to_owned())),
    }
}

fn time_in(value: Option<String>, name: &str) -> Result<Option<OffsetDateTime>, ApiError> {
    let wrong = || ApiError::bad_request(format!("{name} must be an ISO timestamp"));
    said(value, name)?
        .map(|text| at(&text).ok_or_else(wrong))
        .transpose()
}

fn wanted_by(query: FeedQuery) -> Result<Wanted, ApiError> {
    let is_on = |value: &Option<String>| value.as_deref() == Some("true");
    let view = said(query.view, "view")?
        .map(|view| {
            let all = "mine, unassigned, company, archived, all, waiting";
            let wrong = || ApiError::bad_request(format!("view must be one of {all}"));
            View::parse(&view).ok_or_else(wrong)
        })
        .transpose()?;
    let by_decision = match said(query.sort, "sort")?.as_deref() {
        None | Some("activity") => false,
        Some("decide") => true,
        Some(_) => {
            return Err(ApiError::bad_request("sort must be 'activity' or 'decide'"));
        }
    };
    let limit = said(query.limit, "limit")?
        .map(|limit| {
            let wrong = || ApiError::bad_request("limit must be an integer between 1 and 100");
            limit.parse().map_err(|_| wrong())
        })
        .transpose()?;
    let since = time_in(query.activity_since, "activitySince")?;
    let until = time_in(query.activity_until, "activityUntil")?;
    if since.is_some() && until.is_some() && since > until {
        return Err(ApiError::bad_request(
            "activitySince must be before or equal to activityUntil",
        ));
    }
    Ok(Wanted {
        view: view.unwrap_or_default(),
        with_hidden: is_on(&query.include_dismissed),
        is_shelf: is_on(&query.archived),
        is_whole: is_on(&query.all),
        since,
        until,
        queue: said(query.queue, "queue")?,
        by_decision,
        cursor: said(query.cursor, "cursor")?,
        limit,
    })
}

/// A person of the company, and what they may see.
async fn viewer(state: &AppState, actor: &Actor, cid: &str) -> Result<(Uuid, Viewer), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company = Uuid::parse_str(cid).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    if !matches!(actor, Actor::Board { .. }) {
        return Err(ApiError::forbidden("Board access required"));
    }
    let may_admit = assert_company_permission(state, actor, company, "joins:approve").await;
    let sees_joins = match may_admit {
        Ok(()) => true,
        Err(err) if err.status() == StatusCode::FORBIDDEN => false,
        Err(err) => return Err(err),
    };
    Ok((
        company,
        Viewer {
            user: board_user_id(actor),
            scope: require_read_scope(actor)?,
            sees_joins,
        },
    ))
}

/// Put what belongs there into the queues that fill themselves. Says whether
/// there was something to put.
async fn fill_queues(state: &AppState, company: Uuid, feed: &Feed<'_>) -> Result<bool, ApiError> {
    let store = &state.store;
    let cards = feed.cards();
    if cards.is_empty() {
        return Ok(false);
    }
    let with_changes = store.tasks_with_pull_requests(company).await?;
    let mut is_new = false;
    for seed in seeds().as_array().into_iter().flatten() {
        let key = seed["key"].as_str().unwrap_or_default();
        let missing: Vec<Source> = cards
            .iter()
            .filter(|card| {
                let metadata = &card.body["subject"]["metadata"];
                let is_question = card.source.kind == SourceKind::Interaction;
                match key {
                    "prs" => {
                        let work = card.work().or_else(|| metadata["originIssueId"].as_str());
                        work.is_some_and(|work| with_changes.iter().any(|id| id == work))
                    }
                    "plans" => is_question && metadata["isPlanTarget"] == true,
                    "questions" => is_question && metadata["kind"] == "ask_user_questions",
                    _ => false,
                }
            })
            .filter(|card| card.marks.queues.iter().all(|queue| queue["key"] != key))
            .map(|card| card.source.clone())
            .collect();
        if !missing.is_empty() {
            is_new |= store.seed_decision_queue(company, seed, &missing).await?;
        }
    }
    Ok(is_new)
}

async fn read_feed(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    query: Result<Query<FeedQuery>, QueryRejection>,
) -> Answer {
    let (company, viewer) = viewer(&state, &actor, &cid).await?;
    let Query(query) = query.map_err(|err| ApiError::bad_request(err.body_text()))?;
    let wanted = wanted_by(query)?;
    let mut feed = Feed::read(&state.store, company, &viewer, now()).await?;
    if fill_queues(&state, company, &feed).await? {
        feed = Feed::read(&state.store, company, &viewer, now()).await?;
    }
    Ok(Json(feed.page(&wanted).await?))
}

async fn read_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Answer {
    let (company, viewer) = viewer(&state, &actor, &cid).await?;
    let feed = Feed::read(&state.store, company, &viewer, now()).await?;
    Ok(Json(feed.summary()))
}

async fn read_tasks(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Answer {
    let (company, viewer) = viewer(&state, &actor, &cid).await?;
    let feed = Feed::read(&state.store, company, &viewer, now()).await?;
    Ok(Json(feed.tasks()))
}
