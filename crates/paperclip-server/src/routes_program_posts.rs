//! What is filed in channels (P55; TS `POST /channels/posts` and
//! `GET /channels/threads` in `routes/headless-channels-schemas.ts`).

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::board_events::{EventActor, event_cursor, event_seq};
use paperclip_db::channel_posts::{
    LabelFilter, NewPost, ProgramTask, Reply, ThreadQuery, ThreadsAfter,
};
use paperclip_db::channels::{Channel, ChannelRef};
use paperclip_domain::redaction::{redact_text, redact_value};
use paperclip_domain::{Issue, IssuePriority, IssueStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_agent_instructions::{parsed, said};
use crate::routes_core::path_uuid;
use crate::routes_issues::{
    board_user_id, load_issue, posted, ready_issue, save_new_issue, shows_quarantined,
};
use crate::routes_privacy::note_change;
use crate::routes_program_channels::{
    agent_meant, channel_path, known_channel, one_channel, project_meant,
};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::require_read_scope;
use crate::services::post_schemas::{checked_blocks, in_words, known_schema, said_blocks};
use crate::services::program_labels;
use crate::services::programs::{Caller, Program};
use crate::services::trust_preset::LOW_TRUST_QUARANTINED_BODY;

const LONGEST_TITLE: usize = 240;
/// Of a title that is made of the first line of a text.
const LONGEST_MADE_TITLE: usize = 120;
const LONGEST_TAG: usize = 64;
const MOST_TAGS: usize = 64;
pub(crate) const LONGEST_KEY: usize = 255;
/// The channel that is meant when none is named.
const USUAL_CHANNEL: &str = "general";
pub(crate) const USUAL_THREADS: i64 = 50;
pub(crate) const MOST_THREADS: i64 = 200;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/companies/{companyId}/channels/posts", post(file))
        .route("/api/companies/{companyId}/channels/threads", get(threads))
}

/// A title of at most so many characters, cut between words if one is near.
fn shortened(text: &str) -> String {
    if text.chars().count() <= LONGEST_MADE_TITLE {
        return text.to_owned();
    }
    let begin: String = text.chars().take(LONGEST_MADE_TITLE - 1).collect();
    let cut = begin
        .rfind(' ')
        .filter(|at| begin[..*at].chars().count() > LONGEST_MADE_TITLE * 6 / 10);
    let begin = cut.map_or(begin.as_str(), |at| &begin[..at]);
    format!("{}…", begin.trim_end())
}

/// The first line of a text as its title, and the text if there is more (TS
/// `splitMessageIntoTitleAndDescription`).
fn title_of(text: &str) -> Option<(String, Option<String>)> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let first = lines.next()?;
    let marks = first.bytes().take_while(|byte| *byte == b'#').count();
    let plain = match first[marks..].strip_prefix([' ', '\t']) {
        Some(rest) if (1..=6).contains(&marks) && !rest.trim().is_empty() => rest.trim(),
        _ => first,
    };
    let is_all = lines.next().is_none() && plain.chars().count() <= LONGEST_MADE_TITLE;
    Some((shortened(plain), (!is_all).then(|| text.to_owned())))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PostBody {
    channel: String,
    status: Option<String>,
    #[serde(rename = "for")]
    to: Option<String>,
    assignee_agent_id: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    kv_labels: BTreeMap<String, String>,
    #[serde(default)]
    tag_labels: Vec<String>,
    priority: Option<String>,
    #[serde(default, deserialize_with = "said")]
    project_id: Option<Option<String>>,
    #[serde(default)]
    board: bool,
    title: Option<String>,
    text: Option<String>,
    description: Option<String>,
    idempotency_key: Option<String>,
    blocks: Option<Vec<Value>>,
    /// One block in short.
    schema: Option<Value>,
    /// What the result of the task has to be like.
    result_schema: Option<String>,
}

pub(crate) fn wrong(why: &str) -> ApiError {
    let code = "validation_error";
    ApiError::detailed(StatusCode::BAD_REQUEST, why, code, json!({}))
}

/// How a new task is said: with a title, or only with a text.
pub(crate) struct Words<'a> {
    pub(crate) title: Option<&'a str>,
    pub(crate) text: Option<&'a str>,
    pub(crate) description: Option<&'a str>,
}

impl Words<'_> {
    /// Its title and what else is said, where blocks are told in words if
    /// nothing is.
    pub(crate) fn read(&self, blocks: &[Value]) -> Result<(String, Option<String>), ApiError> {
        let filled = |text: Option<&str>| {
            let text = text.filter(|text| !text.trim().is_empty());
            text.map(str::to_owned)
        };
        let title = self.title.map(str::trim);
        if let Some(title) = title.filter(|title| !title.is_empty()) {
            if title.chars().count() > LONGEST_TITLE {
                return Err(wrong(&format!(
                    "title must have at most {LONGEST_TITLE} characters"
                )));
            }
            let more = filled(self.description).or_else(|| filled(self.text));
            let more = more.or_else(|| in_words(blocks));
            return Ok((title.to_owned(), more));
        }
        filled(self.text)
            .or_else(|| filled(self.description))
            .and_then(|text| title_of(&text))
            .or_else(|| {
                let first = blocks.first()?;
                let name = first["schema"].as_str()?;
                Some((format!("[{name}@{}]", first["version"]), in_words(blocks)))
            })
            .ok_or_else(|| wrong("Post requires title, text, description or blocks"))
    }
}

pub(crate) fn checked_tags(tags: &[String]) -> Result<(), ApiError> {
    let is_wrong = |tag: &String| tag.trim().is_empty() || tag.chars().count() > LONGEST_TAG;
    if tags.len() > MOST_TAGS || tags.iter().any(is_wrong) {
        return Err(wrong(&format!(
            "tagLabels can hold at most {MOST_TAGS} names of 1 to {LONGEST_TAG} characters"
        )));
    }
    Ok(())
}

/// The project of a new task: as it is said, else that of its channel.
pub(crate) async fn project_for(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    said: Option<&Option<String>>,
    of_channel: Option<Uuid>,
) -> Result<Option<Uuid>, ApiError> {
    match (said, of_channel) {
        (Some(None), _) | (None, None) => Ok(None),
        (Some(Some(name)), _) => Ok(Some(project_meant(state, actor, company, name).await?)),
        (None, Some(id)) => {
            let scope = require_read_scope(actor)?;
            if state.store.project_readable(company, &scope, id).await? {
                return Ok(Some(id));
            }
            Err(ApiError::validation(
                "You may not use the project of this channel. Say in projectId which one, or null \
                 for none",
            ))
        }
    }
}

impl PostBody {
    fn checked(&self) -> Result<BTreeMap<String, String>, ApiError> {
        checked_tags(&self.tag_labels)?;
        if (self.idempotency_key.as_ref())
            .is_some_and(|key| !(1..=LONGEST_KEY).contains(&key.chars().count()))
        {
            return Err(wrong(&format!(
                "idempotencyKey must have 1 to {LONGEST_KEY} characters"
            )));
        }
        let mut labels = self.labels.clone();
        labels.extend(self.kv_labels.clone());
        program_labels::checked(&labels)?;
        Ok(labels)
    }
}

/// Who does something on the board.
pub(crate) fn board_event_actor(actor: &Actor) -> EventActor {
    match actor {
        Actor::Agent { agent_id, .. } => EventActor {
            is_agent: true,
            id: Some(agent_id.to_string()),
            ..EventActor::default()
        },
        actor => EventActor {
            id: Some(board_user_id(actor)),
            ..EventActor::default()
        },
    }
}

pub(crate) fn event_actor(caller: &Caller, program: &Program) -> EventActor {
    let profile = program.profile.clone();
    match &program.agent {
        Some((id, name)) => EventActor {
            is_system: false,
            is_agent: true,
            id: Some(id.to_string()),
            name: Some(name.clone()),
            profile,
        },
        None => EventActor {
            is_system: false,
            is_agent: false,
            id: Some(board_user_id(&caller.actor)),
            name: None,
            profile,
        },
    }
}

async fn file(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    file_post(state, caller, path_uuid(&company)?, body, None).await
}

/// File what somebody says in a channel, now or as they asked for before. Then
/// `once` is the key by which it is filed only once. No request can name such a
/// key, as those have a word before them.
pub(crate) async fn file_post(
    state: AppState,
    caller: Caller,
    company: Uuid,
    body: Value,
    once: Option<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let does = match body["status"].as_str() {
        Some("todo") => "tasks.create",
        _ => "post",
    };
    let program = caller.known(&state, company, Some(does)).await?;
    let mut body: PostBody = parsed(body)?;
    let path = one_channel(&body.channel)?;
    program.require_channel(&path)?;
    let status = match body.status.as_deref() {
        None | Some("backlog") => IssueStatus::Backlog,
        Some("todo") => IssueStatus::Todo,
        Some(_) => return Err(wrong("status must be backlog or todo")),
    };
    let priority = body.priority.as_deref().unwrap_or("medium");
    let priority: IssuePriority = priority
        .parse()
        .map_err(|_| wrong("priority is not known"))?;
    let labels = body.checked()?;
    let blocks = said_blocks(body.blocks.take(), body.schema.take())?;
    let blocks = checked_blocks(&state, company, &blocks).await?;
    let result_schema = match &body.result_schema {
        Some(said) => Some(known_schema(&state, company, said).await?),
        None => None,
    };
    let words = Words {
        title: body.title.as_deref(),
        text: body.text.as_deref(),
        description: body.description.as_deref(),
    };
    let (title, description) = words.read(&blocks)?;
    let actor = &caller.actor;
    let scope = require_read_scope(actor)?;
    let to = body.assignee_agent_id.as_deref().or(body.to.as_deref());
    let to = to.map(str::trim);
    let mut what = json!({
        "channel": path,
        "status": status,
        "title": title,
        "description": description,
        "projectId": body.project_id,
        "board": body.board,
        "priority": priority,
        "for": to,
        "labels": labels,
        "tagLabels": body.tag_labels,
    });
    if !blocks.is_empty() {
        what["blocks"] = json!(blocks);
    }
    if let Some(schema) = &result_schema {
        what["resultSchema"] = json!(schema);
    }
    let said = body.idempotency_key.map(|key| format!("headless:{key}"));
    let once = once
        .or(said)
        .map(|key| (key, sha256_hex(&what.to_string())));
    // First, as its agent can be gone by now, or this one filled a limit.
    if let Some(once) = &once
        && let Some(before) = state.store.filed_before(company, &scope, once).await?
    {
        let (issue, _) = posted(before)?;
        let told = filed_view(&state, &caller, company, issue.id).await?;
        return Ok((StatusCode::OK, Json(told)));
    }
    let agent = match to {
        Some(name) => Some(agent_meant(&state, company, name).await?),
        None => None,
    };
    // One that they may not read is refused when it comes to filing it.
    let at = ChannelRef::Path(path.clone());
    let before = state.store.channel(company, &at, &scope).await?;
    let usual = before.as_ref().and_then(|channel| channel.default_project);
    let said = body.project_id.as_ref();
    let project = project_for(&state, actor, company, said, usual).await?;
    let new = parsed(json!({
        "title": title,
        "description": description,
        "status": status,
        "priority": priority,
        "projectId": project,
        "assigneeAgentId": agent,
    }))?;
    let is_person = matches!(actor, Actor::Board { .. });
    let post = NewPost {
        channel: Some(path),
        scope,
        user: is_person.then(|| board_user_id(actor)),
        labels,
        tags: body.tag_labels,
        blocks,
        result_schema,
        on_board: body.board,
        once,
        key: None,
        actor: event_actor(&caller, &program),
    };
    let ready = ready_issue(&state, actor, company, None, new).await?;
    to_the_end(async move {
        let saved = save_new_issue(&state, &caller.actor, ready.posted(post)).await;
        let (issue, is_new) = saved?;
        let task = state.store.program_task(company, issue.id).await?;
        if let (true, None, Some((id, path))) = (is_new, before, &task.channel) {
            let details = json!({ "path": path });
            let on = ("channel", *id);
            let action = "channel.created";
            note_change(&state, &caller.actor, company, action, on, &details).await;
        }
        let status = if is_new {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        let told = filed_view(&state, &caller, company, issue.id).await?;
        Ok((status, Json(told)))
    })
    .await
}

pub(crate) async fn filed_view(
    state: &AppState,
    caller: &Caller,
    company: Uuid,
    id: Uuid,
) -> Result<Value, ApiError> {
    let task = state.store.program_task(company, id).await?;
    let last = state.store.last_event(company).await?;
    let told = views(state, caller, company, &[task], last).await?;
    Ok(told.into_iter().next().unwrap_or_default())
}

/// Tasks as programs see them. What one may not read is not named there.
pub(crate) async fn views(
    state: &AppState,
    caller: &Caller,
    company: Uuid,
    tasks: &[ProgramTask],
    last: i64,
) -> Result<Vec<Value>, ApiError> {
    let scope = require_read_scope(&caller.actor)?;
    let store = &state.store;
    let blockers = tasks.iter().flat_map(|task| task.blockers.iter().copied());
    let blockers: BTreeSet<Uuid> = blockers.collect();
    let mut shown = store.readable_issue_ids(company, &scope, &blockers).await?;
    if caller.is_limited() && !shown.is_empty() {
        let program = caller.known(state, company, None).await?;
        let channels = store.channels_of_tasks(company, &shown).await?;
        shown.retain(|id| program.reaches(channels.get(id).map(String::as_str)));
    }
    let projects: BTreeSet<Uuid> = tasks.iter().filter_map(|task| task.project).collect();
    let projects = store
        .readable_project_ids(company, &scope, &projects)
        .await?;
    Ok(tasks
        .iter()
        .map(|task| {
            let mut view = view(company, task, last);
            let blockers: Vec<&Uuid> = (task.blockers.iter())
                .filter(|id| shown.contains(id))
                .collect();
            view["blockedByIssueIds"] = json!(blockers);
            view["projectId"] = json!(task.project.filter(|id| projects.contains(id)));
            view
        })
        .collect())
}

fn view(company: Uuid, task: &ProgramTask, last: i64) -> Value {
    let (channel_id, channel) = task.channel.clone().unzip();
    let nobody = task.assignee_agent.is_none() && task.assignee_user.is_none();
    json!({
        "id": task.id,
        "companyId": company,
        "identifier": task.identifier.clone().unwrap_or_else(|| task.id.to_string()),
        "title": task.title,
        "description": task.description,
        "status": task.status,
        "scope": task.scope,
        "priority": task.priority,
        "channelId": channel_id,
        "channel": channel,
        "assigneeAgentId": task.assignee_agent,
        "assigneeUserId": task.assignee_user,
        "actorProfile": task.profile,
        "kvLabels": redact_value(&json!(task.labels)),
        "tagLabels": task.tags.iter().map(|tag| redact_text(tag)).collect::<Vec<_>>(),
        "blocks": redact_value(&task.blocks),
        "claimEpoch": task.claim.epoch,
        "claimAttemptCount": task.claim.attempts,
        "claimHolderAgentId": task.claim.agent,
        "claimHolderUserId": task.claim.user,
        "claimHolderProfile": task.claim.profile,
        "claimLeaseExpiresAt": task.claim.expires_at,
        "resultSchemaRef": task.result_schema,
        "isPassivePost": task.scope == "channel" && task.status == "backlog" && nobody,
        "cursor": event_cursor(task.seq.unwrap_or(last)),
        "createdAt": task.created_at,
        "updatedAt": task.updated_at,
    })
}

pub(crate) fn reply_view(
    task: &ProgramTask,
    reply: &Reply,
    (last, is_shown): (i64, bool),
) -> Value {
    let kind = match (reply.author_agent, reply.author_type.as_deref()) {
        (Some(_), _) | (None, Some("agent")) => "agent",
        (None, Some("system")) => "system",
        _ => "user",
    };
    json!({
        "id": reply.id,
        "issueId": task.id,
        "identifier": task.identifier.clone().unwrap_or_else(|| task.id.to_string()),
        "body": if is_shown {
            redact_text(&reply.body)
        } else {
            LOW_TRUST_QUARANTINED_BODY.to_owned()
        },
        "authorType": kind,
        "authorUserId": reply.author_user,
        "authorAgentId": reply.author_agent,
        "actorProfile": reply.profile,
        "kvLabels": if is_shown { redact_value(&reply.labels) } else { json!({}) },
        "blocks": if is_shown { redact_value(&reply.blocks) } else { json!([]) },
        "internal": reply.is_internal,
        "cursor": event_cursor(task.seq.unwrap_or(last)),
        "createdAt": reply.created_at,
    })
}

/// One answer on a task, as programs see it.
pub(crate) async fn answer_view(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    id: Uuid,
) -> Result<Value, ApiError> {
    let reply = state.store.task_reply(issue.id, id).await?;
    let task = (state.store.program_task(issue.company_id, issue.id)).await?;
    let last = state.store.last_event(issue.company_id).await?;
    let is_shown = !reply.is_quarantined || shows_quarantined(state, actor, issue.id).await;
    Ok(reply_view(&task, &reply, (last, is_shown)))
}

/// What was asked, where a name can come several times.
pub(crate) fn asked(pairs: Vec<(String, String)>) -> BTreeMap<String, Vec<String>> {
    let mut all: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in pairs {
        all.entry(name).or_default().push(value);
    }
    all
}

/// The parts of what comes several times or with commas between.
pub(crate) fn listed(all: &BTreeMap<String, Vec<String>>, name: &str) -> Vec<String> {
    let said = all.get(name).into_iter().flatten();
    said.flat_map(|one| one.split(','))
        .map(str::trim)
        .filter(|one| !one.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn statuses_in(said: &[String]) -> Result<Vec<IssueStatus>, ApiError> {
    said.iter()
        .map(|status| status.parse().map_err(|_| wrong("status is not known")))
        .collect()
}

pub(crate) fn labels_in(said: &[String]) -> Result<Vec<LabelFilter>, ApiError> {
    said.iter()
        .map(|label| program_labels::filter(label))
        .collect()
}

/// The channels at a path, or also below it. One that is not there and one that
/// they may not read are the same: none.
pub(crate) async fn channels_meant(
    state: &AppState,
    caller: &Caller,
    program: &Program,
    company: Uuid,
    (path, with_below): &(String, bool),
) -> Result<Vec<Channel>, ApiError> {
    program.require_channel(path)?;
    if *with_below {
        let scope = require_read_scope(&caller.actor)?;
        let mut all = state.store.channels(company, &scope, Some(path)).await?;
        all.retain(|channel| program.may_use(&channel.path));
        return Ok(all);
    }
    let at = ChannelRef::Path(path.clone());
    match known_channel(state, caller, program, &at).await {
        Ok(channel) if channel.archived_at.is_none() => Ok(vec![channel]),
        Ok(_) => Ok(Vec::new()),
        Err(err) if err.status() == StatusCode::NOT_FOUND => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

async fn threads(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some("read")).await?;
    let query = asked(query);
    let one = |name: &str| {
        let said = query.get(name).and_then(|all| all.first());
        said.map(|text| text.trim()).filter(|text| !text.is_empty())
    };
    let at = channel_path(one("channel").unwrap_or(USUAL_CHANNEL))?;
    let channels = channels_meant(&state, &caller, &program, company, &at).await?;
    let (path, with_below) = at;
    let scope = require_read_scope(&caller.actor)?;
    let store = &state.store;
    let after = match one("after") {
        None => None,
        Some(after) => Some(after_what(&state, &caller, company, after).await?),
    };
    let limit = one("limit").and_then(|limit| limit.parse().ok());
    // Before the list, so that nothing that comes meanwhile is missed.
    let last = store.last_event(company).await?;
    let wanted = ThreadQuery {
        channels: Some(channels.iter().map(|channel| channel.id).collect()),
        statuses: statuses_in(&listed(&query, "status"))?,
        labels: labels_in(&listed(&query, "label"))?,
        after,
        project: None,
        agent: None,
        profile: None,
        is_ready: false,
        only_tasks: false,
        limit: limit.unwrap_or(USUAL_THREADS).clamp(1, MOST_THREADS),
    };
    let tasks = store.tasks_for_programs(company, &scope, &wanted).await?;
    let mut items = views(&state, &caller, company, &tasks, last).await?;
    for (item, task) in items.iter_mut().zip(&tasks) {
        item["replyCount"] = json!(task.replies);
        let Some(reply) = &task.last_reply else {
            item["latestReply"] = Value::Null;
            continue;
        };
        let is_shown =
            !reply.is_quarantined || shows_quarantined(&state, &caller.actor, task.id).await;
        item["latestReply"] = reply_view(task, reply, (last, is_shown));
    }
    let shown = if with_below { format!("{path}/") } else { path };
    Ok(Json(json!({
        "kind": "channel",
        "channel": shown,
        "items": items,
        "cursor": event_cursor(last),
    })))
}

/// A place in the log, a task, or a time.
pub(crate) async fn after_what(
    state: &AppState,
    caller: &Caller,
    company: Uuid,
    said: &str,
) -> Result<ThreadsAfter, ApiError> {
    if let Some(seq) = event_seq(said) {
        return Ok(ThreadsAfter::Event(seq));
    }
    if let Ok(id) = Uuid::parse_str(said) {
        let task = load_issue(state, &caller.actor, id).await?;
        if task.company_id != company {
            return Err(ApiError::resource_not_found());
        }
        return Ok(ThreadsAfter::Task(id));
    }
    let time = OffsetDateTime::parse(said, &Rfc3339).map_err(|_| {
        let code = "invalid_cursor";
        let why = "after must be an event such as evt_12, a task or a time";
        ApiError::detailed(StatusCode::BAD_REQUEST, why, code, json!({}))
    })?;
    Ok(ThreadsAfter::Time(crate::routes_mcp4::fmt_time(time)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    impl World {
        async fn posts(&self, key: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/channels/posts", self.company);
            asks(self, Some(key), ("POST", &at), body).await
        }

        async fn threads_in(&self, key: &str, query: &str) -> (u16, Value) {
            let at = format!("/api/companies/{}/channels/threads?{query}", self.company);
            asks(self, Some(key), ("GET", &at), json!({})).await
        }

        /// The titles of what is there.
        async fn thread_titles(&self, key: &str, query: &str) -> Vec<String> {
            let (status, told) = self.threads_in(key, query).await;
            assert_eq!(status, 200, "{told}");
            let all = told["items"].as_array().unwrap();
            all.iter()
                .map(|one| one["title"].as_str().unwrap().to_owned())
                .collect()
        }

        /// What the log says, without who did it.
        async fn board_log(&self) -> Vec<(String, Value)> {
            let sql = "SELECT event_type, payload FROM board_events ORDER BY seq";
            let rows: Vec<(String, String)> = sqlx::query_as(sql)
                .fetch_all(self.state.store.pool())
                .await
                .unwrap();
            rows.into_iter()
                .map(|(kind, payload)| (kind, serde_json::from_str(&payload).unwrap()))
                .collect()
        }

        async fn channel_made(&self, key: &str, body: Value) -> Value {
            let at = format!("/api/companies/{}/channels", self.company);
            let made = asks(self, Some(key), ("POST", &at), body).await;
            assert_eq!(made.0, 201, "{}", made.1);
            made.1
        }

        /// A key of Ben, who is in the same company.
        pub(crate) async fn key_of_ben(&self) -> String {
            let key = self.limited_key(None, None).await;
            let sql = "UPDATE board_api_keys SET user_id = ? WHERE key_hash = ?";
            let hash = sha256_hex(&key);
            self.run(sql, &[&board_user_id(&self.ben), &hash]).await;
            key
        }
    }

    #[test]
    fn the_first_line_of_a_text_is_its_title() {
        let is = |text: &str, title: &str, more: Option<&str>| {
            let found = title_of(text).unwrap();
            assert_eq!(found, (title.to_owned(), more.map(str::to_owned)), "{text}");
        };
        is("web@a1b2c3 is live", "web@a1b2c3 is live", None);
        is("## Deploy summary", "Deploy summary", None);
        is("#tag first", "#tag first", None);
        is("One\r\n\r\ntwo ", "One", Some("One\n\ntwo"));
        assert_eq!(title_of(" \n "), None);
        let long = "wörd ".repeat(40);
        let (title, more) = title_of(&long).unwrap();
        assert!(title.ends_with("wörd…") && title.chars().count() <= LONGEST_MADE_TITLE);
        assert_eq!(more.as_deref(), Some(long.trim()));
        let one = "ü".repeat(200);
        assert_eq!(
            title_of(&one).unwrap().0.chars().count(),
            LONGEST_MADE_TITLE
        );
    }

    #[tokio::test]
    async fn a_post_is_filed_and_told() {
        let w = World::new().await;
        let key = w.limited_key(None, None).await;
        let post = json!({
            "channel": "#Team/Build",
            "text": "Build is green\nAll 12 of them",
            "labels": { "env": "prod" },
            "tagLabels": ["release", "release "],
        });
        let (status, told) = w.posts(&key, post).await;
        assert_eq!(status, 201, "{told}");
        assert_eq!(told["title"], "Build is green");
        assert_eq!(told["channel"], "team/build");
        assert_eq!(told["scope"], "channel");
        assert_eq!(told["isPassivePost"], true);
        assert_eq!(told["kvLabels"], json!({ "env": "prod" }));
        assert_eq!(told["tagLabels"], json!(["release"]));
        assert_eq!(told["cursor"], "evt_1");
        let task = json!({ "channel": "team/build", "title": "Fix it", "status": "todo" });
        let (_, task) = w.posts(&key, task).await;
        assert_eq!(task["isPassivePost"], false);
        assert_eq!(task["cursor"], "evt_3");
        let kinds: Vec<String> = w
            .board_log()
            .await
            .into_iter()
            .map(|(kind, _)| kind)
            .collect();
        assert_eq!(kinds, ["thread.posted", "task.created", "task.ready"]);

        // They are not among the tasks that everybody looks at.
        let new = json!({ "channel": "ops", "title": "For all", "board": true });
        assert_eq!(w.posts(&key, new).await.0, 201);
        let at = format!("/api/companies/{}/issues", w.company);
        let all = asks(&w, Some(&key), ("GET", &at), json!({})).await.1;
        let titles: Vec<&Value> = all
            .as_array()
            .unwrap()
            .iter()
            .map(|one| &one["title"])
            .collect();
        assert_eq!(titles, [&json!("For all")]);

        for wrong in [
            json!({ "channel": "ops" }),
            json!({ "channel": "ops", "title": "x".repeat(241) }),
            json!({ "channel": "ops/", "title": "x" }),
            json!({ "channel": "ops", "title": "x", "status": "done" }),
            json!({ "channel": "ops", "title": "x", "labels": { "paperclip.x": "y" } }),
        ] {
            assert_eq!(w.posts(&key, wrong.clone()).await.0, 400, "{wrong}");
        }
        let blocks = json!({ "channel": "ops", "title": "x", "blocks": [{}] });
        assert_eq!(w.posts(&key, blocks).await.0, 400);
        assert_eq!(w.board_log().await.len(), 4);
    }

    #[tokio::test]
    async fn with_the_same_key_something_is_filed_once() {
        let w = World::new().await;
        let (ann, ben) = (w.limited_key(None, None).await, w.key_of_ben().await);
        let hidden = json!({ "path": "secret", "visibility": "private" });
        w.channel_made(&ann, hidden).await;
        for channel in ["team", "secret"] {
            let key = format!("k-{channel}");
            let post = json!({ "channel": channel, "title": "One", "idempotencyKey": key });
            let first = w.posts(&ann, post.clone()).await;
            let again = w.posts(&ann, post.clone()).await;
            assert_eq!((first.0, again.0), (201, 200));
            assert_eq!(first.1["id"], again.1["id"]);
            let mut other = post.clone();
            other["title"] = json!("Two");
            let other = w.posts(&ann, other).await;
            assert_eq!(other.0, 409);
            // Ben is not told what is behind a key that he may not know.
            let same = json!({ "channel": "team", "title": "One", "idempotencyKey": key });
            let his = w.posts(&ben, same).await;
            assert_eq!(his.0, if channel == "team" { 200 } else { 409 });
            assert_eq!(his.1.get("title").is_some(), channel == "team");
        }
        assert_eq!(w.board_log().await.len(), 2);

        // The answer to it can get lost, and the agent be gone since.
        let post = json!({
            "channel": "team", "title": "For it", "for": "summarizer", "idempotencyKey": "k",
        });
        assert_eq!(w.posts(&ann, post.clone()).await.0, 201);
        w.run("UPDATE agents SET status = 'terminated'", &[]).await;
        assert_eq!(w.posts(&ann, post).await.0, 200);
    }

    #[tokio::test]
    async fn no_key_gets_into_the_log() {
        let w = World::new().await;
        let ann = w.limited_key(None, None).await;
        let key = format!("ghp_{}", "a1B2".repeat(9));
        let post = json!({
            "channel": "team",
            "title": format!("Use {key}"),
            "text": key,
            "status": "todo",
            "labels": { "env": key, "password": "hunter2" },
            "tagLabels": [key],
        });
        assert_eq!(w.posts(&ann, post).await.0, 201);
        let all = w.board_log().await;
        assert_eq!(all.len(), 2);
        for (kind, told) in all {
            assert!(told["kvLabels"].get("env").is_some(), "{kind}");
            let told = told.to_string();
            assert!(!told.contains(&key) && !told.contains("hunter2"), "{kind}");
        }
    }

    #[tokio::test]
    async fn what_is_in_a_private_channel_stays_there() {
        let w = World::new().await;
        let (ann, ben) = (w.limited_key(None, None).await, w.key_of_ben().await);
        let new = json!({ "path": "secret", "visibility": "private" });
        w.channel_made(&ann, new).await;
        let post = |title: &str| json!({ "channel": "secret", "title": title });
        let (status, told) = w.posts(&ann, post("Plan")).await;
        assert_eq!(status, 201, "{told}");
        assert_eq!(w.posts(&ben, post("Mine")).await.0, 404);
        let below = json!({ "channel": "secret/more", "title": "x" });
        assert_eq!(w.posts(&ben, below).await.0, 404);
        // It is as empty for him as one that is not there.
        let hidden = w.threads_in(&ben, "channel=secret").await;
        let none = w.threads_in(&ben, "channel=nothing").await;
        assert_eq!((hidden.0, &hidden.1["items"]), (200, &json!([])));
        assert_eq!((none.0, &none.1["items"]), (200, &json!([])));
        let at = format!("/api/issues/{}", id_in(&told["id"]));
        assert_eq!(asks(&w, Some(&ben), ("GET", &at), json!({})).await.0, 404);
        assert_eq!(w.thread_titles(&ann, "channel=secret").await, ["Plan"]);

        // A member reads it, and an agent gets a task there once it is one.
        let mut task = post("Do it");
        task["for"] = json!("@summarizer");
        assert_eq!(w.posts(&ann, task.clone()).await.0, 409);
        let at = format!("/api/companies/{}/channels/members", w.company);
        for member in [
            json!({ "channel": "secret", "userId": board_user_id(&w.ben) }),
            json!({ "channel": "secret", "agent": "summarizer" }),
        ] {
            let added = asks(&w, Some(&ann), ("POST", &at), member).await;
            assert_eq!(added.0, 201);
        }
        assert_eq!(w.thread_titles(&ben, "channel=secret").await, ["Plan"]);
        assert_eq!(w.posts(&ann, task).await.0, 201);
        assert_eq!(
            w.thread_titles(&ben, "channel=secret/").await,
            ["Do it", "Plan"]
        );
    }

    #[tokio::test]
    async fn threads_are_found_by_what_is_said_of_them() {
        let w = World::new().await;
        let key = w.limited_key(None, None).await;
        for (channel, title, more) in [
            (
                "a",
                "One",
                json!({ "labels": { "env": "prod", "x.y": "1" } }),
            ),
            (
                "a/b",
                "Two",
                json!({ "labels": { "env": "test" }, "status": "todo" }),
            ),
            ("a", "Three", json!({ "tagLabels": ["env"] })),
            ("ab", "Four", json!({})),
        ] {
            let mut post = more;
            post["channel"] = json!(channel);
            post["title"] = json!(title);
            assert_eq!(w.posts(&key, post).await.0, 201);
        }
        let found = async |query: &str| w.thread_titles(&key, query).await;
        assert_eq!(found("channel=a").await, ["Three", "One"]);
        assert_eq!(found("channel=a/").await, ["Three", "Two", "One"]);
        assert_eq!(found("channel=a/&label=env").await, ["Three", "Two", "One"]);
        assert_eq!(
            found("channel=a/&label=env%3Dprod%7Ctest").await,
            ["Two", "One"]
        );
        assert_eq!(
            found("channel=a/&label=env%3Dprod&label=x.y").await,
            ["One"]
        );
        assert_eq!(found("channel=a/&status=todo,done").await, ["Two"]);
        assert_eq!(found("channel=a/&limit=1").await, ["Three"]);
        assert_eq!(found("channel=a/&after=evt_1").await, ["Three", "Two"]);
        assert_eq!(
            found("channel=a/&after=2020-01-01T00:00:00Z").await.len(),
            3
        );
        for wrong in ["after=x", "label=A", "status=x", "channel=a//b"] {
            assert_eq!(w.threads_in(&key, wrong).await.0, 400, "{wrong}");
        }
        assert!(found("").await.is_empty());

        // The last answer comes with it.
        let page = w.threads_in(&key, "channel=ab").await.1;
        let task = id_in(&page["items"][0]["id"]);
        let at = format!("/api/issues/{task}/comments");
        for body in ["First", "Second"] {
            let said = asks(&w, Some(&key), ("POST", &at), json!({ "body": body })).await;
            assert_eq!(said.0, 201, "{}", said.1);
        }
        let page = w.threads_in(&key, "channel=ab").await.1;
        assert_eq!(page["items"][0]["replyCount"], 2);
        assert_eq!(page["items"][0]["latestReply"]["body"], "Second");
        assert_eq!(page["cursor"], "evt_7");
    }

    #[tokio::test]
    async fn a_program_files_with_what_its_key_allows() {
        let w = World::new().await;
        let key = |scopes: Value| w.limited_key(Some(scopes), None);
        let poster = key(json!({ "actions": ["post", "read"], "channels": ["team/*"] })).await;
        let post = |channel: &str, status: &str| json!({ "channel": channel, "title": "x", "status": status });
        assert_eq!(w.posts(&poster, post("team/a", "backlog")).await.0, 201);
        assert_eq!(w.posts(&poster, post("team/a", "todo")).await.0, 403);
        assert_eq!(w.posts(&poster, post("ops", "backlog")).await.0, 403);
        assert_eq!(w.threads_in(&poster, "channel=ops").await.0, 403);
        assert_eq!(w.thread_titles(&poster, "channel=team/").await, ["x"]);

        // As an agent it says so.
        let told = w.connects(&plain(&w.ann), json!({ "name": "Tool" })).await;
        let told = told.unwrap();
        let tool = told["apiKey"].as_str().unwrap();
        let filed = w.posts(tool, post("bots", "todo")).await;
        assert_eq!(filed.0, 201, "{}", filed.1);
        assert_eq!(filed.1["actorProfile"], "Tool");
        let who: (String, String) = sqlx::query_as(
            "SELECT actor_type, actor_name FROM board_events ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(who, ("agent".to_owned(), "Tool".to_owned()));
    }
}
