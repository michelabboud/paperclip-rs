//! What is filed in channels (P55; TS `POST /channels/posts` and
//! `GET /channels/threads` in `routes/headless-channels-schemas.ts`).

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::board_events::{EventActor, event_cursor, event_seq};
use paperclip_db::channel_posts::{NewPost, ProgramTask, Reply, ThreadQuery, ThreadsAfter};
use paperclip_db::channels::ChannelRef;
use paperclip_domain::{IssuePriority, IssueStatus};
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
use crate::routes_issues::{board_user_id, load_issue, ready_issue, save_new_issue};
use crate::routes_privacy::note_change;
use crate::routes_program_channels::{
    agent_meant, channel_path, known_channel, one_channel, project_meant,
};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::require_read_scope;
use crate::services::program_labels;
use crate::services::programs::{Caller, Program};

const LONGEST_TITLE: usize = 240;
/// Of a title that is made of the first line of a text.
const LONGEST_MADE_TITLE: usize = 120;
const LONGEST_TAG: usize = 64;
const MOST_TAGS: usize = 64;
const LONGEST_KEY: usize = 255;
/// The channel that is meant when none is named.
const USUAL_CHANNEL: &str = "general";
const USUAL_THREADS: i64 = 50;
const MOST_THREADS: i64 = 200;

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
    // What needs schemas, which are not here yet.
    blocks: Option<Vec<Value>>,
    schema: Option<Value>,
    result_schema: Option<Value>,
}

fn wrong(why: &str) -> ApiError {
    let code = "validation_error";
    ApiError::detailed(StatusCode::BAD_REQUEST, why, code, json!({}))
}

impl PostBody {
    fn words(&self) -> Result<(String, Option<String>), ApiError> {
        let filled = |text: &Option<String>| text.clone().filter(|text| !text.trim().is_empty());
        let title = self.title.as_deref().map(str::trim);
        if let Some(title) = title.filter(|title| !title.is_empty()) {
            if title.chars().count() > LONGEST_TITLE {
                return Err(wrong(&format!(
                    "title must have at most {LONGEST_TITLE} characters"
                )));
            }
            let more = filled(&self.description).or_else(|| filled(&self.text));
            return Ok((title.to_owned(), more));
        }
        filled(&self.text)
            .or_else(|| filled(&self.description))
            .and_then(|text| title_of(&text))
            .ok_or_else(|| wrong("Post requires title, text or description"))
    }

    fn checked(&self) -> Result<BTreeMap<String, String>, ApiError> {
        let has_blocks = self.blocks.as_ref().is_some_and(|all| !all.is_empty());
        if has_blocks || self.schema.is_some() || self.result_schema.is_some() {
            return Err(ApiError::validation(
                "This server has no schemas for posts yet",
            ));
        }
        if self.tag_labels.len() > MOST_TAGS
            || (self.tag_labels.iter())
                .any(|tag| tag.trim().is_empty() || tag.chars().count() > LONGEST_TAG)
        {
            return Err(wrong(&format!(
                "tagLabels can hold at most {MOST_TAGS} names of 1 to {LONGEST_TAG} characters"
            )));
        }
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

pub(crate) fn event_actor(caller: &Caller, program: &Program) -> EventActor {
    let profile = program.profile.clone();
    match &program.agent {
        Some((id, name)) => EventActor {
            is_agent: true,
            id: Some(id.to_string()),
            name: Some(name.clone()),
            profile,
        },
        None => EventActor {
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
    let company = path_uuid(&company)?;
    let does = match body["status"].as_str() {
        Some("todo") => "tasks.create",
        _ => "post",
    };
    let program = caller.known(&state, company, Some(does)).await?;
    let body: PostBody = parsed(body)?;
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
    let (title, description) = body.words()?;
    let actor = &caller.actor;
    let scope = require_read_scope(actor)?;
    let agent = match (&body.assignee_agent_id, &body.to) {
        (Some(id), _) | (None, Some(id)) => Some(agent_meant(&state, company, id.trim()).await?),
        (None, None) => None,
    };
    // One that they may not read is refused when it comes to filing it.
    let at = ChannelRef::Path(path.clone());
    let before = state.store.channel(company, &at, &scope).await?;
    let project = match &body.project_id {
        Some(None) => None,
        Some(Some(name)) => Some(project_meant(&state, actor, company, name).await?),
        None => match before.as_ref().and_then(|channel| channel.default_project) {
            Some(id) if state.store.project_readable(company, &scope, id).await? => Some(id),
            Some(_) => {
                return Err(ApiError::validation(
                    "You may not use the project of this channel. Say in projectId which one, or \
                     null for none",
                ));
            }
            None => None,
        },
    };
    let what = json!({
        "channel": path,
        "status": status,
        "title": title,
        "description": description,
        "projectId": body.project_id,
        "board": body.board,
        "priority": priority,
        "assigneeAgentId": agent,
        "labels": labels,
        "tagLabels": body.tag_labels,
    });
    let once = body
        .idempotency_key
        .map(|key| (format!("headless:{key}"), sha256_hex(&what.to_string())));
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
        channel: path,
        scope,
        user: is_person.then(|| board_user_id(actor)),
        labels,
        tags: body.tag_labels,
        on_board: body.board,
        once,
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
        let last = state.store.last_event(company).await?;
        let told = views(&state, &caller, company, &[task], last).await?;
        let status = if is_new {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        let told = told.into_iter().next().unwrap_or_default();
        Ok((status, Json(told)))
    })
    .await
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
    let shown = store.readable_issue_ids(company, &scope, &blockers).await?;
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
        "kvLabels": task.labels,
        "tagLabels": task.tags,
        "blocks": [],
        "resultSchemaRef": null,
        "isPassivePost": task.scope == "channel" && task.status == "backlog" && nobody,
        "cursor": event_cursor(task.seq.unwrap_or(last)),
        "createdAt": task.created_at,
        "updatedAt": task.updated_at,
    })
}

fn reply_view(task: &ProgramTask, reply: &Reply, last: i64) -> Value {
    let kind = match (reply.author_agent, reply.author_type.as_deref()) {
        (Some(_), _) | (None, Some("agent")) => "agent",
        (None, Some("system")) => "system",
        _ => "user",
    };
    json!({
        "id": reply.id,
        "issueId": task.id,
        "identifier": task.identifier.clone().unwrap_or_else(|| task.id.to_string()),
        "body": reply.body,
        "authorType": kind,
        "authorUserId": reply.author_user,
        "authorAgentId": reply.author_agent,
        "actorProfile": null,
        "kvLabels": {},
        "blocks": [],
        "internal": false,
        "cursor": event_cursor(task.seq.unwrap_or(last)),
        "createdAt": reply.created_at,
    })
}

/// What was asked, where a name can come several times.
fn asked(pairs: Vec<(String, String)>) -> BTreeMap<String, Vec<String>> {
    let mut all: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in pairs {
        all.entry(name).or_default().push(value);
    }
    all
}

/// The parts of what comes several times or with commas between.
fn listed(all: &BTreeMap<String, Vec<String>>, name: &str) -> Vec<String> {
    let said = all.get(name).into_iter().flatten();
    said.flat_map(|one| one.split(','))
        .map(str::trim)
        .filter(|one| !one.is_empty())
        .map(str::to_owned)
        .collect()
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
    let (path, with_below) = channel_path(one("channel").unwrap_or(USUAL_CHANNEL))?;
    program.require_channel(&path)?;
    let scope = require_read_scope(&caller.actor)?;
    let store = &state.store;
    // One that is not there and one that they may not read are the same: empty.
    let channels = if with_below {
        let mut all = store.channels(company, &scope, Some(&path)).await?;
        all.retain(|channel| program.may_use(&channel.path));
        all
    } else {
        let at = ChannelRef::Path(path.clone());
        match known_channel(&state, &caller, &program, &at).await {
            Ok(channel) if channel.archived_at.is_none() => vec![channel],
            Ok(_) => Vec::new(),
            Err(err) if err.status() == StatusCode::NOT_FOUND => Vec::new(),
            Err(err) => return Err(err),
        }
    };
    let statuses = listed(&query, "status")
        .iter()
        .map(|status| status.parse().map_err(|_| wrong("status is not known")))
        .collect::<Result<Vec<IssueStatus>, _>>()?;
    let labels = listed(&query, "label")
        .iter()
        .map(|label| program_labels::filter(label))
        .collect::<Result<Vec<_>, _>>()?;
    let after = match one("after") {
        None => None,
        Some(after) => Some(after_what(&state, &caller, company, after).await?),
    };
    let limit = one("limit").and_then(|limit| limit.parse().ok());
    // Before the list, so that nothing that comes meanwhile is missed.
    let last = store.last_event(company).await?;
    let wanted = ThreadQuery {
        channels: channels.iter().map(|channel| channel.id).collect(),
        statuses,
        labels,
        after,
        limit: limit.unwrap_or(USUAL_THREADS).clamp(1, MOST_THREADS),
    };
    let tasks = store.channel_threads(company, &scope, &wanted).await?;
    let mut items = views(&state, &caller, company, &tasks, last).await?;
    for (item, task) in items.iter_mut().zip(&tasks) {
        let reply = task.last_reply.as_ref();
        item["replyCount"] = json!(task.replies);
        item["latestReply"] = json!(reply.map(|reply| reply_view(task, reply, last)));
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
async fn after_what(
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
