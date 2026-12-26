//! What programs and people have posted later, once or again and again (P61; TS
//! `createSchedule` and what follows in
//! `services/headless-events-schedules-interactions.ts`).

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::routing::{delete, post};
use axum::{Json, Router};
use paperclip_db::board_events::event_cursor;
use paperclip_db::channels::ChannelRef;
use paperclip_db::fmt_time;
use paperclip_db::scheduled_posts::{NotPosted, ScheduledPost};
use paperclip_domain::redaction::redact_value;
use paperclip_domain::{new_id, now};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, CameWith};
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_core::path_uuid;
use crate::routes_issues::{
    IssueWriteGate, board_user_id, issue_write_gate, program_task, say_later,
};
use crate::routes_privacy::note_change;
use crate::routes_program_channels::{known_channel, not_found, one_channel};
use crate::routes_program_posts::{file_post, wrong};
use crate::routes_task_claims::{Span, channel_to};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::DecideAction;
use crate::services::post_schemas::{checked_blocks, said_blocks};
use crate::services::program_labels;
use crate::services::program_scopes::Scopes;
use crate::services::programs::{Caller, Program, is_in_private, scope_denied};
use crate::services::trust_preset::agent_has_standard_trust;

/// In characters.
const LONGEST_MESSAGE: usize = 20_000;
/// In seconds, as each one can have agents work.
const MOST_OFTEN: f64 = 60.0;
/// In seconds: ten years.
const LATEST: f64 = 3650.0 * 86_400.0;
/// So many of one author can wait.
const MOST_WAITING: i64 = 100;
/// How often it is looked what is due.
const LOOK: Duration = Duration::from_secs(2);

const ENTITY: &str = "scheduled_board_post";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{companyId}/schedules",
            post(create).get(list),
        )
        .route("/api/companies/{companyId}/schedules/{id}", delete(cancel))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewBody {
    target: String,
    message: String,
    #[serde(rename = "in")]
    after: Option<Span>,
    at: Option<String>,
    every: Option<Span>,
    until: Option<String>,
    /// Nobody is to do something then.
    #[serde(default)]
    post: bool,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    /// Data that is as its schema says.
    blocks: Option<Vec<Value>>,
}

/// When something is posted: first, how often after that in milliseconds, and
/// until when.
#[derive(Debug, PartialEq)]
struct Times {
    first: OffsetDateTime,
    every: Option<i64>,
    until: Option<OffsetDateTime>,
}

fn time_of(name: &str, said: &str) -> Result<OffsetDateTime, ApiError> {
    OffsetDateTime::parse(said.trim(), &Rfc3339).map_err(|_| {
        wrong(&format!(
            "{name} must be a time such as 2026-01-31T09:00:00Z"
        ))
    })
}

impl NewBody {
    fn times(&self, now: OffsetDateTime) -> Result<Times, ApiError> {
        let span = |name: &str, span: &Option<Span>| {
            let seconds = span.as_ref().map(Span::seconds).transpose()?;
            match seconds {
                Some(seconds) if seconds > LATEST => {
                    Err(wrong(&format!("{name} can be ten years at most")))
                }
                seconds => Ok(seconds),
            }
        };
        let (after, every) = (span("in", &self.after)?, span("every", &self.every)?);
        if every.is_some_and(|every| every < MOST_OFTEN) {
            return Err(wrong("every must be one minute at least"));
        }
        let first = match (after, &self.at, every) {
            (Some(_), Some(_), _) => return Err(wrong("Say in or at, not both")),
            (None, Some(at), _) => time_of("at", at)?,
            (Some(after), None, _) => now + time::Duration::seconds_f64(after),
            (None, None, Some(every)) => now + time::Duration::seconds_f64(every),
            (None, None, None) => return Err(wrong("Say when, with in, at or every")),
        };
        if first > now + time::Duration::seconds_f64(LATEST) {
            return Err(wrong("at can be ten years ahead at most"));
        }
        let until = self.until.as_deref();
        let until = until.map(|until| time_of("until", until)).transpose()?;
        if until.is_some_and(|until| until > now + time::Duration::seconds_f64(LATEST)) {
            return Err(wrong("until can be ten years ahead at most"));
        }
        if until.is_some_and(|until| until < first) {
            return Err(wrong("until is before the first time"));
        }
        Ok(Times {
            first,
            every: every.map(|every| (every * 1e3).round() as i64),
            until,
        })
    }
}

/// Whether a task is meant, by its id or its name. With a `#` it is a channel.
fn is_task(target: &str) -> bool {
    if target.contains('-') && Uuid::parse_str(target).is_ok() {
        return true;
    }
    target.split_once('-').is_some_and(|(prefix, number)| {
        prefix.starts_with(|c: char| c.is_ascii_alphabetic())
            && prefix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// What a program does when it posts to a channel.
fn files_as(is_post_only: bool) -> &'static str {
    if is_post_only { "post" } else { "tasks.create" }
}

/// The task or channel to which something is to be posted, if they could do so
/// now.
async fn target_of(
    state: &AppState,
    caller: &Caller,
    program: &Program,
    body: &NewBody,
) -> Result<(String, Option<Uuid>), ApiError> {
    let (company, target) = (program.company.id, body.target.trim());
    let needs = |action: &str| match program.may(action) {
        true => Ok(()),
        false => Err(scope_denied(&format!(
            "Caller scopes do not allow action '{action}'"
        ))),
    };
    if !is_task(target) {
        needs(files_as(body.post))?;
        // What it files now is private below its task. Later there is no run.
        if is_in_private(state, &caller.actor, company).await? {
            return Err(ApiError::forbidden(
                "A run on a private task cannot have something posted in a channel later, as \
                 others would read it",
            ));
        }
        let Some(place) = channel_to(caller, program, Some(target))? else {
            return Err(not_found());
        };
        if !state.store.may_post_in(company, &place).await? {
            return Err(not_found());
        }
        return Ok((place.1, None));
    }
    let (issue, _) = program_task(state, caller, target, "schedules.create").await?;
    if issue.company_id != company {
        return Err(ApiError::resource_not_found());
    }
    needs("post")?;
    match issue_write_gate(state, &caller.actor, &issue, DecideAction::IssueComment).await? {
        IssueWriteGate::Allowed => {}
        IssueWriteGate::ReadDenied => return Err(ApiError::resource_not_found()),
        IssueWriteGate::WriteDenied(why) => return Err(ApiError::forbidden(why)),
    }
    let name = issue.identifier.unwrap_or_else(|| issue.id.to_string());
    Ok((name, Some(issue.id)))
}

fn view(post: &ScheduledPost) -> Value {
    json!({
        "id": post.id,
        "companyId": post.company,
        "target": post.target,
        "message": post.message,
        "labels": post.labels,
        "blocks": redact_value(&json!(post.blocks)),
        "nextRunAt": post.next,
        "lastRunAt": post.last,
        "runCount": post.count,
        "intervalMs": post.every,
        "untilAt": post.until,
        "post": post.is_post_only,
        "status": post.status,
        "error": post.error,
        "createdAt": post.created_at,
    })
}

async fn create(
    State(state): State<AppState>,
    parts: Parts,
    caller: Caller,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some("schedules.create"));
    let program = program.await?;
    let actor = &caller.actor;
    if let Actor::Agent {
        agent_id, run_id, ..
    } = *actor
        && !agent_has_standard_trust(&state.store, company, agent_id, run_id).await?
    {
        return Err(ApiError::forbidden(
            "This agent works with limited trust and cannot have something posted later",
        ));
    }
    let mut body: NewBody = parsed(body)?;
    let blocks = said_blocks(body.blocks.take(), None)?;
    let blocks = checked_blocks(&state, company, &blocks).await?;
    let message = body.message.trim();
    if message.is_empty() || message.chars().count() > LONGEST_MESSAGE {
        return Err(wrong(&format!(
            "message must have 1 to {LONGEST_MESSAGE} characters"
        )));
    }
    program_labels::checked(&body.labels)?;
    let at = now();
    let times = body.times(at)?;
    let (target, task) = target_of(&state, &caller, &program, &body).await?;
    let agent = program.agent.as_ref().map(|agent| agent.0);
    let came_with = serde_json::to_value(CameWith::of(&parts, actor)?);
    let asked = caller.asks.as_ref().map(serde_json::to_string).transpose();
    let internal = |_| ApiError::internal("Who asks for this cannot be kept");
    let new = ScheduledPost {
        id: new_id(),
        company,
        target,
        task,
        message: message.to_owned(),
        is_post_only: body.post,
        labels: body.labels,
        blocks,
        every: times.every,
        until: times.until.map(fmt_time),
        next: fmt_time(times.first),
        last: None,
        count: 0,
        error: None,
        status: "scheduled".to_owned(),
        user: agent.is_none().then(|| board_user_id(actor)),
        agent,
        profile: caller.profile.clone(),
        came_with: came_with.map_err(internal)?,
        asked: asked.map_err(internal)?,
        created_at: fmt_time(at),
    };
    to_the_end(async move {
        if !state.store.schedule_post(&new, MOST_WAITING).await? {
            return Err(ApiError::conflict(format!(
                "You have {MOST_WAITING} schedules already. Cancel one first"
            )));
        }
        // Not where, as not everybody may know that channel or task.
        let details = json!({ "nextRunAt": new.next, "intervalMs": new.every });
        let on = (ENTITY, new.id);
        note_change(
            &state,
            &caller.actor,
            company,
            "schedule.created",
            on,
            &details,
        )
        .await;
        let mut told = view(&new);
        told["cursor"] = json!(event_cursor(state.store.last_event(company).await?));
        Ok((StatusCode::CREATED, Json(told)))
    })
    .await
}

/// `None` is that they may not know of it.
pub(crate) fn unless_hidden<T>(found: Result<T, ApiError>) -> Result<Option<T>, ApiError> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(err) if [StatusCode::NOT_FOUND, StatusCode::FORBIDDEN].contains(&err.status()) => {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// Who looks at schedules, and what of it they may see.
struct Looking<'a> {
    state: &'a AppState,
    caller: &'a Caller,
    program: Program,
    action: &'static str,
    seen: HashMap<String, bool>,
}

impl<'a> Looking<'a> {
    async fn begin(
        state: &'a AppState,
        caller: &'a Caller,
        company: Uuid,
        action: &'static str,
    ) -> Result<Self, ApiError> {
        let program = caller.known(state, company, Some(action)).await?;
        Ok(Self {
            state,
            caller,
            program,
            action,
            seen: HashMap::new(),
        })
    }

    fn is_mine(&self, post: &ScheduledPost) -> bool {
        match &self.program.agent {
            Some((id, _)) => post.agent == Some(*id),
            None => {
                post.agent.is_none()
                    && post.user.as_deref() == Some(board_user_id(&self.caller.actor).as_str())
            }
        }
    }

    /// Whether they may read where it is posted. Their own they see also when
    /// they may not any more, so that they can end it, as far as their key goes.
    async fn sees(&mut self, post: &ScheduledPost) -> Result<bool, ApiError> {
        if self.is_mine(post)
            && (self.program.is_everywhere()
                || (post.task.is_none() && self.program.may_use(&post.target)))
        {
            return Ok(true);
        }
        if let Some(sees) = self.seen.get(&post.target) {
            return Ok(*sees);
        }
        let (state, caller) = (self.state, self.caller);
        let sees = match post.task {
            Some(task) => {
                let found = program_task(state, caller, &task.to_string(), self.action).await;
                unless_hidden(found)?.is_some()
            }
            None => {
                let at = ChannelRef::Path(post.target.clone());
                unless_hidden(known_channel(state, caller, &self.program, &at).await)?.is_some()
            }
        };
        self.seen.insert(post.target.clone(), sees);
        Ok(sees)
    }
}

#[derive(Debug, Deserialize)]
struct Which {
    target: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Query(query): Query<Which>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    let mut looking = Looking::begin(&state, &caller, company, "schedules.read").await?;
    let target = query.target.as_deref().map(str::trim);
    let target = match target.filter(|target| !target.is_empty()) {
        Some(name) if is_task(name) => {
            let (issue, _) = program_task(&state, &caller, name, "schedules.read").await?;
            Some(issue.id.to_string())
        }
        Some(name) => {
            let path = one_channel(name)?;
            looking.program.require_channel(&path)?;
            Some(path)
        }
        None => None,
    };
    let mut items = Vec::new();
    let agent = looking.program.agent.as_ref().map(|agent| agent.0);
    let person = agent.is_none().then(|| board_user_id(&caller.actor));
    let mine = (agent, person.as_deref());
    let store = &state.store;
    for post in store
        .scheduled_posts(company, target.as_deref(), mine)
        .await?
    {
        if looking.sees(&post).await? {
            items.push(view(&post));
        }
    }
    Ok(Json(json!({ "items": items })))
}

async fn cancel(
    State(state): State<AppState>,
    caller: Caller,
    Path((company, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    let mut looking = Looking::begin(&state, &caller, company, "schedules.cancel").await?;
    let post = state.store.scheduled_post(company, path_uuid(&id)?).await?;
    let missing = || ApiError::not_found("Schedule not found");
    let post = post.ok_or_else(missing)?;
    if !looking.sees(&post).await? {
        return Err(missing());
    }
    if looking.program.agent.is_some() && !looking.is_mine(&post) {
        return Err(ApiError::forbidden(
            "An agent can only cancel what it scheduled itself",
        ));
    }
    let actor = caller.actor;
    to_the_end(async move {
        if state.store.cancel_scheduled_post(post.id).await? {
            let on = (ENTITY, post.id);
            note_change(
                &state,
                &actor,
                company,
                "schedule.cancelled",
                on,
                &json!({}),
            )
            .await;
        } else if post.status != "cancelled" {
            return Err(ApiError::conflict("There is nothing left to cancel"));
        }
        Ok(Json(json!({ "cancelled": true })))
    })
    .await
}

/// Post one that is due, as its author would now.
async fn post_it(state: AppState, post: ScheduledPost) -> Result<(), ApiError> {
    let broken = |_| ApiError::validation("Who asked for this cannot be read any more");
    let came_with: CameWith = serde_json::from_value(post.came_with).map_err(broken)?;
    let (actor, limits) = came_with.now(&state).await?;
    let asks = post.asked.as_deref().map(Scopes::sent).transpose();
    let caller = Caller {
        actor: actor.clone(),
        limits,
        profile: post.profile,
        asks: asks.map_err(ApiError::validation)?,
        base: String::new(),
    };
    // It can have been posted before the server stopped.
    let key = format!("schedule:{}:{}", post.id, post.count);
    match post.task {
        Some(task) => {
            let words = (post.message, post.labels, post.blocks);
            say_later(&state, caller, task, words, key, post.is_post_only).await?;
        }
        None => {
            let status = if post.is_post_only { "backlog" } else { "todo" };
            let body = json!({
                "channel": post.target,
                "text": post.message,
                "labels": post.labels,
                "blocks": post.blocks,
                "status": status,
            });
            let (_status, _view) =
                file_post(state.clone(), caller, post.company, body, Some(key)).await?;
        }
    }
    let details = json!({ "runCount": post.count + 1 });
    let on = (ENTITY, post.id);
    note_change(&state, &actor, post.company, "schedule.ran", on, &details).await;
    Ok(())
}

fn words_of(err: &ApiError) -> String {
    match err {
        ApiError::Unauthorized(why)
        | ApiError::Forbidden(why)
        | ApiError::NotFound(why)
        | ApiError::Conflict(why)
        | ApiError::Validation(why)
        | ApiError::BadRequest(why) => why.clone(),
        other => other.to_string(),
    }
}

/// Why something was not posted, for its author.
fn not_posted(err: &ApiError) -> NotPosted {
    let status = err.status();
    // What is refused now is so later too. A conflict or too much at once is not.
    let passes = [StatusCode::CONFLICT, StatusCode::TOO_MANY_REQUESTS].contains(&status);
    NotPosted {
        why: match status.is_client_error() {
            true => words_of(err),
            false => "The server could not post it".to_owned(),
        },
        for_good: status.is_client_error() && !passes,
    }
}

/// Post one of those that are due. Returns whether there was one.
async fn post_one(state: &AppState) -> Result<bool, ApiError> {
    let Some(taken) = state.store.take_due_post(now()).await? else {
        return Ok(false);
    };
    let (post, until) = (taken.post, taken.until);
    let (id, company) = (post.id, post.company);
    let done = to_the_end(post_it(state.clone(), post)).await;
    let done = done.map_err(|err| {
        tracing::warn!(%err, schedule = %id, %company, "something was not posted as scheduled");
        not_posted(&err)
    });
    state
        .store
        .settle_due_post((id, &until), now(), done.as_ref().copied())
        .await?;
    Ok(true)
}

/// Post what is due, until the server stops.
pub async fn watch(state: AppState) {
    let mut tick = tokio::time::interval(LOOK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(_under_way) = state.drain.planned() else {
            continue;
        };
        while !state.shutdown.is_cancelled() {
            match post_one(&state).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(err) => {
                    tracing::error!(%err, "nothing is posted as scheduled");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    /// A company with a key of Ann and an agent from outside.
    struct Post {
        w: World,
        ann: String,
        tool: String,
        agent: Uuid,
    }

    impl Post {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let told = w.connects(&plain(&w.ann), json!({ "name": "Tool" })).await;
            let told = told.unwrap();
            Self {
                ann,
                tool: told["apiKey"].as_str().unwrap().to_owned(),
                agent: id_in(&told["agentId"]),
                w,
            }
        }

        async fn asks(&self, key: &str, how: &str, more: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/schedules{more}", self.w.company);
            asks(&self.w, Some(key), (how, &at), body).await
        }

        async fn plans(&self, key: &str, body: Value) -> Uuid {
            let made = self.asks(key, "POST", "", body).await;
            assert_eq!(made.0, 201, "{}", made.1);
            id_in(&made.1["id"])
        }

        async fn sees(&self, key: &str, more: &str) -> Vec<Uuid> {
            let told = self.asks(key, "GET", more, json!({})).await;
            assert_eq!(told.0, 200, "{}", told.1);
            let all = told.1["items"].as_array().unwrap();
            all.iter().map(|one| id_in(&one["id"])).collect()
        }

        /// The time for it has come.
        async fn comes(&self, id: Uuid) -> ScheduledPost {
            let sql = "UPDATE scheduled_board_posts SET next_run_at = '2020-01-01T00:00:00.000Z' \
                 WHERE id = ?";
            self.w.run(sql, &[&id.to_string()]).await;
            assert!(post_one(&self.w.state).await.unwrap());
            assert!(!post_one(&self.w.state).await.unwrap());
            self.is(id).await
        }

        async fn is(&self, id: Uuid) -> ScheduledPost {
            let found = self.w.state.store.scheduled_post(self.w.company, id).await;
            found.unwrap().unwrap()
        }

        async fn filed(&self, title: &str) -> Vec<String> {
            sqlx::query_scalar("SELECT status FROM issues WHERE title = ? ORDER BY created_at")
                .bind(title.to_owned())
                .fetch_all(self.w.state.store.pool())
                .await
                .unwrap()
        }
    }

    #[test]
    fn tasks_and_channels_are_told_apart() {
        for task in ["SUM-1", "sum-12", "6f2f3c52-8c1b-4d0e-9d63-4a8f5a1f0a01"] {
            assert!(is_task(task), "{task}");
        }
        for channel in [
            "team", "#team-1", "team-a", "team/a-1", "1a-1", "a-", "a-1-2",
        ] {
            assert!(!is_task(channel), "{channel}");
        }
    }

    #[test]
    fn it_is_said_when() {
        let at = time_of("at", "2026-01-01T00:00:00Z").unwrap();
        let times = |mut said: Value| {
            said["target"] = json!("a");
            said["message"] = json!("b");
            let body: NewBody = serde_json::from_value(said).unwrap();
            body.times(at)
        };
        let minutes = |count| at + time::Duration::minutes(count);
        let told = times(json!({ "in": "5m" })).unwrap();
        assert_eq!((told.first, told.every), (minutes(5), None));
        let told = times(json!({ "every": 120_000 })).unwrap();
        assert_eq!((told.first, told.every), (minutes(2), Some(120_000)));
        let told = json!({ "in": 0, "every": "1h", "until": "2026-01-02T01:00:00+01:00" });
        let told = times(told).unwrap();
        assert_eq!((told.first, told.every), (at, Some(3_600_000)));
        assert_eq!(told.until, Some(minutes(24 * 60)));
        for wrong in [
            json!({}),
            json!({ "until": "2026-01-02T00:00:00Z" }),
            json!({ "in": "5m", "at": "2026-01-02T00:00:00Z" }),
            json!({ "at": "tomorrow" }),
            json!({ "in": "soon" }),
            json!({ "in": -1 }),
            json!({ "in": 1e18 }),
            json!({ "every": "59s" }),
            json!({ "at": "2099-01-01T00:00:00Z" }),
            json!({ "in": "2h", "until": "2026-01-01T01:00:00Z" }),
            json!({ "in": "2h", "until": "9999-12-31T23:59:59-01:00" }),
        ] {
            let told = times(wrong.clone());
            assert_eq!(told.unwrap_err().status(), 400, "{wrong}");
        }
    }

    #[tokio::test]
    async fn a_task_is_filed_when_it_is_due() {
        let p = Post::new().await;
        let new = json!({
            "target": "#Team/a", "message": "Look at it", "in": "1h", "labels": { "kind": "x" },
        });
        let once = p.asks(&p.tool, "POST", "", new).await;
        assert_eq!(once.0, 201, "{}", once.1);
        assert_eq!(
            (&once.1["target"], &once.1["status"], &once.1["runCount"]),
            (&json!("team/a"), &json!("scheduled"), &json!(0))
        );
        assert!(once.1["cursor"].is_string());
        // It is not made before something is posted there.
        let sql = "SELECT COUNT(*) FROM channels WHERE path = 'team/a'";
        let pool = p.w.state.store.pool();
        let channels: i64 = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap();
        assert_eq!(channels, 0);
        assert!(!post_one(&p.w.state).await.unwrap());

        let once = p.comes(id_in(&once.1["id"])).await;
        assert_eq!((once.status.as_str(), once.count), ("completed", 1));
        assert_eq!(p.filed("Look at it").await, ["todo"]);
        let sql = "SELECT created_by_agent_id FROM issues WHERE title = 'Look at it'";
        let by: String = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap();
        assert_eq!(by, p.agent.to_string());

        let data = json!({ "severity": "low", "title": "x" });
        let block = json!({ "schema": "finding", "version": 1, "data": data });
        let quiet = json!({ "target": "team/a", "message": "News", "in": 0, "post": true,
            "blocks": [block] });
        let quiet = p.plans(&p.ann, quiet).await;
        p.comes(quiet).await;
        assert_eq!(p.filed("News").await, ["backlog"]);
        let sql = "SELECT schema_blocks FROM issues WHERE title = 'News'";
        let blocks: String = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap();
        assert_eq!(blocks, json!([block]).to_string());
    }

    #[tokio::test]
    async fn it_is_said_again_and_again_and_each_time_once() {
        let p = Post::new().await;
        let task = json!({ "title": "One", "status": "todo" });
        let task = p.w.files_task(&p.w.ann, task).await;
        p.w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&p.w.writer.to_string(), &task.to_string()],
        )
        .await;
        let new = json!({ "target": task, "message": "Still?", "every": "1h", "post": true });
        let id = p.plans(&p.ann, new).await;
        let first = p.comes(id).await;
        assert_eq!((first.status.as_str(), first.count), ("scheduled", 1));
        assert!(first.next > fmt_time(now()) && first.last.is_some());
        let said = async || {
            let said = p.w.state.store.list_comments(task).await.unwrap();
            said.iter().filter(|one| one["body"] == "Still?").count()
        };
        assert_eq!(said().await, 1);
        assert!(p.w.awaits(task).await.is_empty());
        // The server stopped before it was kept that it was said.
        p.w.run("UPDATE scheduled_board_posts SET run_count = 0", &[])
            .await;
        p.comes(id).await;
        assert_eq!(said().await, 1);
        p.comes(id).await;
        assert_eq!(said().await, 2);
        // The last time.
        let sql = "UPDATE scheduled_board_posts SET until_at = '2020-01-02T00:00:00.000Z'";
        p.w.run(sql, &[]).await;
        assert_eq!(p.comes(id).await.status, "completed");

        let loud = json!({ "target": task, "message": "Now", "in": "1h" });
        let loud = p.plans(&p.ann, loud).await;
        p.comes(loud).await;
        assert_eq!(p.w.awaits(task).await, ["issue_commented"]);
    }

    #[tokio::test]
    async fn it_ends_with_the_right_to_do_it() {
        let p = Post::new().await;
        let new = |message: &str| json!({ "target": "team", "message": message, "every": "1h" });
        let id = p.plans(&p.ann, new("Mine")).await;
        p.w.run("UPDATE board_api_keys SET revoked_at = '2020-01-01'", &[])
            .await;
        let ended = p.comes(id).await;
        assert_eq!((ended.status.as_str(), ended.count), ("failed", 0));
        assert_eq!(
            ended.error.as_deref(),
            Some("The key was taken back or has expired")
        );

        let id = p.plans(&p.tool, new("Its")).await;
        p.w.run(
            "UPDATE agents SET status = 'terminated' WHERE id = ?",
            &[&p.agent.to_string()],
        )
        .await;
        assert_eq!(p.comes(id).await.status, "failed");
        assert!(p.filed("Mine").await.is_empty() && p.filed("Its").await.is_empty());
    }

    #[tokio::test]
    async fn a_failure_that_can_pass_is_tried_again() {
        let p = Post::new().await;
        let new = json!({ "target": "team", "message": "Later", "in": "1h" });
        let id = p.plans(&p.ann, new).await;
        let not = NotPosted {
            why: "busy".to_owned(),
            for_good: false,
        };
        let store = &p.w.state.store;
        for minutes in [1, 4, 16, 64, 0] {
            let sql = "UPDATE scheduled_board_posts SET next_run_at = '2020-01-01T00:00:00.000Z'";
            p.w.run(sql, &[]).await;
            let at = now();
            let taken = store.take_due_post(at).await.unwrap().unwrap();
            // Somebody who took too long says nothing any more.
            let late = (id, "2020-01-01T00:00:00.000Z");
            store.settle_due_post(late, at, Ok(())).await.unwrap();
            assert_eq!(p.is(id).await.count, 0);
            let done = store.settle_due_post((id, &taken.until), at, Err(&not));
            done.await.unwrap();
            let after = p.is(id).await;
            assert_eq!(after.error.as_deref(), Some("busy"));
            if minutes == 0 {
                assert_eq!((after.status.as_str(), after.count), ("failed", 0));
            } else {
                assert_eq!(after.status, "scheduled");
                assert_eq!(after.next, fmt_time(at + time::Duration::minutes(minutes)));
            }
        }
        // One that somebody posts is not taken by another.
        let new = json!({ "target": "team", "message": "Now", "in": 0 });
        let id = p.plans(&p.ann, new).await;
        let taken = store.take_due_post(now()).await.unwrap().unwrap();
        assert_eq!(taken.post.id, id);
        assert!(store.take_due_post(now()).await.unwrap().is_none());
        // It stays cancelled when that ends.
        assert!(store.cancel_scheduled_post(id).await.unwrap());
        let done = store.settle_due_post((id, &taken.until), now(), Ok(()));
        done.await.unwrap();
        assert_eq!(p.is(id).await.status, "cancelled");
    }

    /// The key of each time can be guessed.
    #[tokio::test]
    async fn nobody_can_post_in_place_of_a_schedule() {
        let p = Post::new().await;
        let new = json!({ "target": "team", "message": "Mine", "in": "1h" });
        let id = p.plans(&p.ann, new).await;
        let at = format!("/api/companies/{}/channels/posts", p.w.company);
        let first = json!({
            "channel": "team", "text": "Mine", "status": "todo",
            "idempotencyKey": format!("schedule:{id}:0"),
        });
        let first = asks(&p.w, Some(&p.tool), ("POST", &at), first).await;
        assert_eq!(first.0, 201, "{}", first.1);
        assert_eq!(p.comes(id).await.status, "completed");
        assert_eq!(p.filed("Mine").await.len(), 2);
        // The server stopped before it was kept that it was posted.
        p.w.run(
            "UPDATE scheduled_board_posts SET run_count = 0, status = 'scheduled'",
            &[],
        )
        .await;
        assert_eq!(p.comes(id).await.status, "completed");
        assert_eq!(p.filed("Mine").await.len(), 2);
    }

    #[tokio::test]
    async fn a_run_on_a_private_task_posts_nothing_openly_later() {
        let p = Post::new().await;
        let task = json!({ "title": "Mine", "assigneeAgentId": p.w.writer });
        let task = p.w.files_task(&p.w.ann, task).await;
        let run = p.w.works_for_ann(task).await;
        let limits = crate::auth::KeyLimits::default();
        let caller = Caller {
            actor: run,
            limits,
            profile: None,
            asks: None,
            base: String::new(),
        };
        let body = |target: &str| -> NewBody {
            let new = json!({ "target": target, "message": "Secret", "in": "1h" });
            serde_json::from_value(new).unwrap()
        };
        let state = &p.w.state;
        let program = caller.known(state, p.w.company, None).await.unwrap();
        let open = target_of(state, &caller, &program, &body("team")).await;
        assert_eq!(open.unwrap().0, "team");
        p.w.run(
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            &[&task.to_string()],
        )
        .await;
        let refused = target_of(state, &caller, &program, &body("team")).await;
        assert_eq!(refused.unwrap_err().status(), 403);
        let own = target_of(state, &caller, &program, &body(&task.to_string())).await;
        assert_eq!(own.unwrap().1, Some(task));
    }

    #[tokio::test]
    async fn an_agent_reminds_itself_and_ends_no_question() {
        let p = Post::new().await;
        let task = json!({ "title": "One", "status": "todo" });
        let task = p.w.files_task(&p.w.ann, task).await;
        p.w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&p.w.writer.to_string(), &task.to_string()],
        )
        .await;
        let new = json!({ "target": task, "message": "Look again", "in": "1h" });
        let id = p.plans(&p.ann, new).await;
        // As if its own agent had asked for it.
        let came = CameWith::Run {
            agent: p.w.writer,
            company: p.w.company,
            person: board_user_id(&p.w.ann),
        };
        p.w.run(
            "UPDATE scheduled_board_posts SET came_with = ?, author_user_id = NULL, \
             author_agent_id = ?",
            &[
                &serde_json::to_string(&came).unwrap(),
                &p.w.writer.to_string(),
            ],
        )
        .await;
        let at = format!("/api/issues/{task}/confirm");
        let asked = asks(
            &p.w,
            Some(&p.ann),
            ("POST", &at),
            json!({ "prompt": "So?" }),
        )
        .await;
        assert_eq!(asked.0, 200, "{}", asked.1);
        p.w.run(
            "UPDATE issue_thread_interactions \
             SET payload = json_set(payload, '$.supersedeOnUserComment', json('true'))",
            &[],
        )
        .await;
        // It comes also when the agent did nothing there lately.
        for _ in 0..3 {
            let ids = [Uuid::now_v7(), p.w.company, p.w.writer, task].map(|id| id.to_string());
            let ended = fmt_time(now());
            p.w.run(
                "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
                   invocation_source, status, finished_at, created_at, updated_at) \
                 VALUES (?, ?, ?, 'issue', ?, 'test', 'succeeded', ?, ?, ?)",
                &[&ids[0], &ids[1], &ids[2], &ids[3], &ended, &ended, &ended],
            )
            .await;
        }
        let done = p.comes(id).await;
        assert_eq!((done.status.as_str(), done.error), ("completed", None));
        assert_eq!(p.w.awaits(task).await, ["issue_commented"]);
        let hers = json!({ "target": task, "message": "Still?", "in": "1h" });
        let hers = p.plans(&p.ann, hers).await;
        assert_eq!(p.comes(hers).await.status, "completed");
        let on = (p.w.company, task);
        let open = p.w.state.store.last_open_question(on).await.unwrap();
        assert_eq!(open.unwrap()["id"], asked.1["id"]);
    }

    #[tokio::test]
    async fn who_sees_and_cancels_what() {
        let p = Post::new().await;
        let new = |target: &str| json!({ "target": target, "message": "Hi", "every": "1h" });
        let open = p.plans(&p.ann, new("team")).await;
        let its = p.plans(&p.tool, new("team")).await;
        let task = json!({ "title": "Mine" });
        let task = p.w.files_task(&p.w.ann, task).await;
        p.w.run(
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            &[&task.to_string()],
        )
        .await;
        let hidden = p.plans(&p.ann, new(&task.to_string())).await;
        let mut all = p.sees(&p.ann, "").await;
        all.sort();
        // Nobody has posted in that channel, so to others it is not there yet.
        let mut mine = [open, hidden];
        mine.sort();
        assert_eq!(all, mine);
        assert_eq!(p.sees(&p.tool, "").await, [its]);
        p.comes(open).await;
        let mut both = [open, its];
        both.sort();
        for key in [&p.ann, &p.tool] {
            let mut seen = p.sees(key, "?target=team").await;
            seen.sort();
            assert_eq!(seen, both);
        }
        assert_eq!(p.sees(&p.ann, &format!("?target={task}")).await, [hidden]);
        let missing = p.asks(&p.tool, "POST", "", new(&task.to_string())).await;
        assert_eq!(missing.0, 404, "{}", missing.1);

        let cancels = async |key: &str, id: Uuid| {
            let done = p.asks(key, "DELETE", &format!("/{id}"), json!({})).await;
            done.0
        };
        assert_eq!(cancels(&p.tool, hidden).await, 404);
        assert_eq!(cancels(&p.tool, open).await, 403);
        assert_eq!(cancels(&p.ann, its).await, 200);
        assert_eq!(cancels(&p.ann, its).await, 200);
        assert_eq!(p.is(its).await.status, "cancelled");
        assert_eq!(cancels(&p.ann, new_id()).await, 404);
    }

    #[tokio::test]
    async fn who_may_not_post_cannot_have_it_done_later() {
        let p = Post::new().await;
        let new = |target: &str| json!({ "target": target, "message": "Hi", "in": "1h" });
        let limited = async |actions: Value| {
            let scopes = json!({ "actions": actions, "channels": ["team"] });
            p.w.limited_key(Some(scopes), None).await
        };
        let only = limited(json!(["schedules.create"])).await;
        assert_eq!(p.asks(&only, "POST", "", new("team")).await.0, 403);
        assert_eq!(p.asks(&only, "GET", "", json!({})).await.0, 403);
        let both = limited(json!(["schedules.create", "tasks.create"])).await;
        assert_eq!(p.asks(&both, "POST", "", new("team")).await.0, 201);
        assert_eq!(p.asks(&both, "POST", "", new("other")).await.0, 403);
        let mut quiet = new("team");
        quiet["post"] = json!(true);
        assert_eq!(p.asks(&both, "POST", "", quiet).await.0, 403);
        for (body, status) in [
            (json!({ "target": "team", "message": " ", "in": "1h" }), 400),
            (json!({ "target": "a b", "message": "Hi", "in": "1h" }), 400),
            (json!({ "target": "team", "message": "Hi" }), 400),
            (
                json!({ "target": "team", "message": "Hi", "in": "1h", "x": 1 }),
                422,
            ),
            (new("SUM-999"), 404),
        ] {
            let done = p.asks(&p.ann, "POST", "", body.clone()).await;
            assert_eq!(done.0, status, "{body}: {}", done.1);
        }
        p.w.distrust().await;
        assert_eq!(p.asks(&p.tool, "POST", "", new("team")).await.0, 403);
    }
}
