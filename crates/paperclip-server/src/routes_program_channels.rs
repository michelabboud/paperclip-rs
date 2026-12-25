//! Channels and their members (P54; TS `routes/headless-channels-schemas.ts`).

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::routing::get;
use axum::{Json, Router};
use paperclip_db::StoreError;
use paperclip_db::channel_pools::NewPool;
use paperclip_db::channels::{
    Channel, ChannelChange, ChannelCounts, ChannelDone, ChannelMember, ChannelRef, ChannelRefused,
    ChannelUser, ChannelWords,
};
use paperclip_domain::AgentStatus;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, CameWith};
use crate::error::ApiError;
use crate::routes_access::resolve_actor_role;
use crate::routes_agent_instructions::{parsed, said};
use crate::routes_core::path_uuid;
use crate::routes_execution_workspaces::project_url_key;
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;
use crate::services::agent_files::to_the_end;
use crate::services::authorization::{issue_creator, require_read_scope};
use crate::services::channel_pools;
use crate::services::programs::{Caller, Program, agent_named};

const LONGEST_DESCRIPTION: usize = 1000;
const LONGEST_PATH: usize = 255;
/// To change a channel, or who is in it.
const MANAGE: &str = "channels.manage";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{companyId}/channels",
            get(list).post(put).patch(change),
        )
        .route(
            "/api/companies/{companyId}/channels/members",
            get(members).post(add_member).delete(remove_member),
        )
}

/// The name of a channel as it is kept, and whether all below it are meant too
/// (TS `normalizeChannelPath`).
pub(crate) fn channel_path(said: &str) -> Result<(String, bool), ApiError> {
    let text = said.trim();
    let text = text.strip_prefix('#').unwrap_or(text).trim();
    let text = text.to_lowercase();
    let (path, with_below) = match text.strip_suffix('/') {
        Some(path) => (path, true),
        None => (text.as_str(), false),
    };
    let is_part = |part: &str| {
        let is_plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        part.bytes().next().is_some_and(is_plain)
            && part
                .bytes()
                .all(|byte| is_plain(byte) || matches!(byte, b'-' | b'_'))
    };
    if path.len() > LONGEST_PATH || !path.split('/').all(is_part) {
        return Err(wrong_path(
            "Invalid channel path: its parts are letters, digits, '-' and '_', with '/' between",
        ));
    }
    Ok((path.to_owned(), with_below))
}

fn wrong_path(why: &str) -> ApiError {
    let code = "invalid_channel_path";
    ApiError::detailed(StatusCode::BAD_REQUEST, why, code, json!({}))
}

/// The name of one channel.
pub(crate) fn one_channel(said: &str) -> Result<String, ApiError> {
    match channel_path(said)? {
        (path, false) => Ok(path),
        _ => Err(wrong_path(
            "Invalid channel path: a '/' at the end is only for a search",
        )),
    }
}

/// One channel by its name or its id.
fn channel_ref(said: Option<&str>) -> Result<ChannelRef, ApiError> {
    let said = said.map(str::trim).filter(|said| !said.is_empty());
    let said = said.ok_or_else(|| ApiError::bad_request("Channel path or ID is required"))?;
    match Uuid::parse_str(said) {
        Ok(id) if said.contains('-') => Ok(ChannelRef::Id(id)),
        _ => one_channel(said).map(ChannelRef::Path),
    }
}

pub(crate) fn not_found() -> ApiError {
    let code = "channel_not_found";
    ApiError::detailed(StatusCode::NOT_FOUND, "Channel not found", code, json!({}))
}

fn refused(why: ChannelRefused) -> ApiError {
    let (why, code) = match why {
        ChannelRefused::NotFound => return not_found(),
        ChannelRefused::BelowPrivate => (
            "A channel below a private one is private too",
            "private_ancestor_required",
        ),
        ChannelRefused::NotYours => (
            "Only the channel creator or a company admin can change a channel or its members",
            "channel_manage_denied",
        ),
        ChannelRefused::BelowNotYours => (
            "A channel below this one is not yours to close",
            "channel_manage_denied",
        ),
        ChannelRefused::KeyIsLimited => (
            "Caller scopes do not allow action 'channels.manage'",
            "scope_denied",
        ),
        ChannelRefused::PoolNotIn => (
            "Managed pool agent must be a member of this private channel",
            "managed_pool_denied",
        ),
    };
    ApiError::detailed(StatusCode::FORBIDDEN, why, code, json!({}))
}

/// The channel somebody means, if they and their key may read it. One that a
/// limited key names is refused before it is looked for.
pub(crate) async fn known_channel(
    state: &AppState,
    caller: &Caller,
    program: &Program,
    which: &ChannelRef,
) -> Result<Channel, ApiError> {
    if let ChannelRef::Path(path) = which {
        program.require_channel(path)?;
    }
    let scope = require_read_scope(&caller.actor)?;
    let found = state
        .store
        .channel(program.company.id, which, &scope)
        .await?;
    // By its id a limited key does not learn the name.
    found
        .filter(|channel| program.may_use(&channel.path))
        .ok_or_else(not_found)
}

async fn user_of(
    state: &AppState,
    caller: &Caller,
    program: &Program,
) -> Result<ChannelUser, ApiError> {
    let actor = &caller.actor;
    let role = resolve_actor_role(state, actor, program.company.id).await?;
    let is_person = matches!(actor, Actor::Board { .. });
    Ok(ChannelUser {
        scope: require_read_scope(actor)?,
        by: issue_creator(actor),
        user: is_person.then(|| board_user_id(actor)),
        profile: program.profile.clone().filter(|_| is_person),
        is_manager: matches!(role.as_deref(), Some("owner" | "admin")),
        may_change: program.may(MANAGE),
    })
}

fn view(company: Uuid, channel: &Channel, counts: ChannelCounts, shown: &BTreeSet<Uuid>) -> Value {
    // To read a channel is not to read its project.
    let project = channel.default_project.filter(|id| shown.contains(id));
    json!({
        "id": channel.id,
        "companyId": company,
        "path": channel.path,
        "description": channel.description,
        "visibility": if channel.is_private { "private" } else { "open" },
        "defaultProjectId": project,
        "queueConfig": channel.queue,
        "threadCount": counts.threads,
        "openTaskCount": counts.open,
        "readyTaskCount": counts.ready,
        "archivedAt": channel.archived_at,
        "lastActivityAt": channel.last_activity_at,
        "createdAt": channel.created_at,
        "updatedAt": channel.updated_at,
    })
}

async fn views(
    state: &AppState,
    caller: &Caller,
    company: Uuid,
    channels: &[Channel],
) -> Result<Vec<Value>, ApiError> {
    let scope = require_read_scope(&caller.actor)?;
    let only = match channels {
        [] => return Ok(Vec::new()),
        [one] => Some(one.id),
        _ => None,
    };
    let counts: BTreeMap<_, _> = state.store.channel_counts(company, &scope, only).await?;
    let projects = channels.iter().filter_map(|one| one.default_project);
    let projects = projects.collect();
    let store = &state.store;
    let shown = store
        .readable_project_ids(company, &scope, &projects)
        .await?;
    Ok(channels
        .iter()
        .map(|one| {
            let counts = counts.get(&one.id).copied().unwrap_or_default();
            view(company, one, counts, &shown)
        })
        .collect())
}

async fn view_of(
    state: &AppState,
    caller: &Caller,
    company: Uuid,
    channel: Channel,
) -> Result<Value, ApiError> {
    let mut all = views(state, caller, company, &[channel]).await?;
    all.pop().ok_or_else(not_found)
}

#[derive(Debug, Deserialize)]
struct Which {
    prefix: Option<String>,
    channel: Option<String>,
    agent: Option<String>,
    #[serde(rename = "userId")]
    user_id: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Query(query): Query<Which>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some("read")).await?;
    let from = query.prefix.as_deref().map(str::trim);
    let from = from.filter(|from| !from.is_empty()).map(channel_path);
    let from = from.transpose()?.map(|(path, _)| path);
    let scope = require_read_scope(&caller.actor)?;
    let mut all = state
        .store
        .channels(company, &scope, from.as_deref())
        .await?;
    all.retain(|channel| program.may_use(&channel.path));
    let items = views(&state, &caller, company, &all).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Visibility {
    Open,
    Private,
}

/// How tasks are handed out in a channel.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QueueBody {
    default_lease_sec: Option<u32>,
    max_lease_sec: Option<u32>,
    max_claim_attempts: Option<u32>,
    ordering: Option<String>,
    allowed_roles: Option<Vec<String>>,
    allowed_agent_ids: Option<Vec<Uuid>>,
    /// To have none is said beside these settings.
    #[serde(default, deserialize_with = "not_null")]
    managed_pool: Option<PoolBody>,
}

fn not_null<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<PoolBody>, D::Error> {
    PoolBody::deserialize(from).map(Some)
}

/// Which agent the server hands the tasks of a channel to, and how many at a
/// time.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PoolBody {
    agent_id: Uuid,
    max_concurrency: u32,
}

/// The same, with the agent as people write it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NamedPool {
    agent: String,
    #[serde(default = "one")]
    max_concurrency: u32,
}

fn one() -> u32 {
    1
}

impl QueueBody {
    fn checked(self) -> Result<Map<String, Value>, ApiError> {
        let mut all = Map::new();
        let numbers = [
            ("defaultLeaseSec", self.default_lease_sec, 30, 3600),
            ("maxLeaseSec", self.max_lease_sec, 30, 86_400),
            ("maxClaimAttempts", self.max_claim_attempts, 1, 100),
        ];
        for (name, number, least, most) in numbers {
            let Some(number) = number else { continue };
            if !(least..=most).contains(&number) {
                return Err(ApiError::validation(format!(
                    "queueConfig.{name} must be from {least} to {most}"
                )));
            }
            all.insert(name.to_owned(), json!(number));
        }
        if let Some(ordering) = self.ordering {
            if !["priority_fifo", "strict_fifo"].contains(&ordering.as_str()) {
                return Err(ApiError::validation(
                    "queueConfig.ordering must be priority_fifo or strict_fifo",
                ));
            }
            all.insert("ordering".to_owned(), json!(ordering));
        }
        if let Some(roles) = self.allowed_roles {
            if roles.iter().any(String::is_empty) {
                return Err(ApiError::validation(
                    "queueConfig.allowedRoles must be names of roles",
                ));
            }
            all.insert("allowedRoles".to_owned(), json!(roles));
        }
        if let Some(agents) = self.allowed_agent_ids {
            all.insert("allowedAgentIds".to_owned(), json!(agents));
        }
        Ok(all)
    }
}

/// Who wants a pool, with what they came.
struct Wanting<'a> {
    state: &'a AppState,
    caller: &'a Caller,
    program: &'a Program,
    parts: &'a Parts,
}

impl Wanting<'_> {
    async fn pool(&self, agent: Uuid, most: u32) -> Result<NewPool, ApiError> {
        // To have an agent work on what others file takes more than to file.
        self.program.require(MANAGE)?;
        if !(1..=channel_pools::MOST_AT_ONCE).contains(&most) {
            return Err(ApiError::validation(format!(
                "managedPool.maxConcurrency must be from 1 to {}",
                channel_pools::MOST_AT_ONCE
            )));
        }
        let (company, actor) = (self.program.company.id, &self.caller.actor);
        channel_pools::may_have_it(self.state, actor, company, agent).await?;
        let came_with = serde_json::to_string(&CameWith::of(self.parts, actor)?);
        let internal = |_| ApiError::internal("Who asks for this cannot be kept");
        Ok(NewPool {
            agent,
            most,
            came_with: came_with.map_err(internal)?,
        })
    }

    async fn pool_in(&self, queue: &mut QueueBody) -> Result<Option<NewPool>, ApiError> {
        let Some(said) = queue.managed_pool.take() else {
            return Ok(None);
        };
        let company = self.program.company.id;
        let agent = agent_meant(self.state, company, &said.agent_id.to_string()).await?;
        self.pool(agent, said.max_concurrency).await.map(Some)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PutBody {
    path: String,
    #[serde(default, deserialize_with = "said")]
    description: Option<Option<String>>,
    visibility: Option<Visibility>,
    #[serde(default, deserialize_with = "said")]
    default_project_id: Option<Option<String>>,
    queue_config: Option<QueueBody>,
}

fn checked_description(said: Option<Option<String>>) -> Result<Option<Option<String>>, ApiError> {
    let is_long = |text: &String| text.chars().count() > LONGEST_DESCRIPTION;
    if said.as_ref().and_then(Option::as_ref).is_some_and(is_long) {
        return Err(ApiError::validation(format!(
            "description must have at most {LONGEST_DESCRIPTION} characters"
        )));
    }
    Ok(said)
}

/// A project by its id, the name in its address, or its name (TS
/// `resolveProjectReference`). One that they may not read is not there.
pub(crate) async fn project_meant(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    name: &str,
) -> Result<Uuid, ApiError> {
    let name = name.trim().to_lowercase();
    let scope = require_read_scope(actor)?;
    let store = &state.store;
    let mut all = store.list_projects(company).await?;
    let ids = all.iter().map(|project| project.id).collect();
    let readable = store.readable_project_ids(company, &scope, &ids).await?;
    all.retain(|project| readable.contains(&project.id));
    let by_id = |project: &&paperclip_domain::Project| project.id.to_string() == name;
    let by_key = |project: &&paperclip_domain::Project| {
        project_url_key(&project.name, &project.id.to_string()).to_lowercase() == name
    };
    let by_name = |project: &&paperclip_domain::Project| project.name.trim().to_lowercase() == name;
    let found = (all.iter().find(by_id))
        .or_else(|| all.iter().find(by_key))
        .or_else(|| all.iter().find(by_name));
    found
        .map(|project| project.id)
        .ok_or_else(|| ApiError::not_found("Project not found"))
}

async fn checked_project(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    said: Option<Option<String>>,
) -> Result<Option<Option<Uuid>>, ApiError> {
    Ok(match said {
        None => None,
        Some(None) => Some(None),
        Some(Some(name)) => Some(Some(project_meant(state, actor, company, &name).await?)),
    })
}

async fn put(
    State(state): State<AppState>,
    parts: Parts,
    caller: Caller,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some("post")).await?;
    let mut body: PutBody = parsed(body)?;
    let path = one_channel(&body.path)?;
    program.require_channel(&path)?;
    if body.visibility == Some(Visibility::Private) {
        // It closes what is below as well.
        program.require_channel(&format!("{path}/*"))?;
    }
    let actor = &caller.actor;
    let project = checked_project(&state, actor, company, body.default_project_id).await?;
    let wants = Wanting {
        state: &state,
        caller: &caller,
        program: &program,
        parts: &parts,
    };
    let pool = match &mut body.queue_config {
        Some(queue) => wants.pool_in(queue).await?,
        None => None,
    };
    let words = ChannelWords {
        pool,
        description: checked_description(body.description)?,
        private: body.visibility.map(|one| one == Visibility::Private),
        default_project: project,
        queue: body.queue_config.map(QueueBody::checked).transpose()?,
    };
    to_the_end(async move {
        let user = user_of(&state, &caller, &program).await?;
        let made = state.store.put_channel(company, &user, &path, words);
        let (channel, done) = made.await?.map_err(refused)?;
        let action = match done {
            ChannelDone::Created => Some("channel.created"),
            ChannelDone::Updated => Some("channel.updated"),
            ChannelDone::Nothing => None,
        };
        if let Some(action) = action {
            let details = json!({
                "path": channel.path,
                "visibility": if channel.is_private { "private" } else { "open" },
                "hasManagedPool": channel.has_pool(),
            });
            let on = ("channel", channel.id);
            note_change(&state, &caller.actor, company, action, on, &details).await;
        }
        if channel.has_pool() {
            state.log_bell.ring(company);
        }
        let told = view_of(&state, &caller, company, channel).await?;
        Ok((StatusCode::CREATED, Json(told)))
    })
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeBody {
    channel: Option<String>,
    #[serde(default, deserialize_with = "said")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    default_project_id: Option<Option<String>>,
    archived: Option<bool>,
    #[serde(default, deserialize_with = "or_null")]
    queue_config: Option<Option<QueueBody>>,
    #[serde(default, deserialize_with = "or_null")]
    managed_pool: Option<Option<NamedPool>>,
}

fn or_null<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    from: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(from).map(Some)
}

async fn change(
    State(state): State<AppState>,
    parts: Parts,
    caller: Caller,
    Path(company): Path<String>,
    Query(query): Query<Which>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some(MANAGE)).await?;
    let body: ChangeBody = parsed(body)?;
    let which = channel_ref(body.channel.as_deref().or(query.channel.as_deref()))?;
    known_channel(&state, &caller, &program, &which).await?;
    let wants = Wanting {
        state: &state,
        caller: &caller,
        program: &program,
        parts: &parts,
    };
    let mut pool = None;
    let queue = match body.queue_config {
        None => None,
        Some(None) => Some(None),
        Some(Some(mut queue)) => {
            pool = wants.pool_in(&mut queue).await?.map(Some);
            Some(Some(queue.checked()?))
        }
    };
    if let Some(said) = body.managed_pool {
        pool = Some(match said {
            Some(said) => {
                let agent = agent_meant(&state, company, said.agent.trim()).await?;
                Some(wants.pool(agent, said.max_concurrency).await?)
            }
            None => None,
        });
    }
    let actor = &caller.actor;
    let change = ChannelChange {
        pool,
        description: checked_description(body.description)?,
        default_project: checked_project(&state, actor, company, body.default_project_id).await?,
        queue,
        archived: body.archived,
    };
    to_the_end(async move {
        let user = user_of(&state, &caller, &program).await?;
        let changed = state.store.change_channel(company, &user, &which, change);
        let channel = changed.await?.map_err(refused)?;
        let details = json!({
            "path": channel.path,
            "archived": channel.archived_at.is_some(),
            "hasManagedPool": channel.has_pool(),
        });
        let on = ("channel", channel.id);
        let action = "channel.updated";
        note_change(&state, &caller.actor, company, action, on, &details).await;
        if channel.has_pool() {
            state.log_bell.ring(company);
        }
        Ok(Json(view_of(&state, &caller, company, channel).await?))
    })
    .await
}

fn member_view(member: &ChannelMember) -> Value {
    json!({
        "id": member.id,
        "channelId": member.channel,
        "subjectType": member.kind,
        "subjectId": member.subject,
        "displayName": member.name,
        "createdAt": member.created_at,
    })
}

async fn members(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Query(query): Query<Which>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some("read")).await?;
    let which = channel_ref(query.channel.as_deref())?;
    let channel = known_channel(&state, &caller, &program, &which).await?;
    let all = state.store.channel_members(company, channel.id).await?;
    let items: Vec<Value> = all.iter().map(member_view).collect();
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MemberBody {
    channel: Option<String>,
    agent: Option<String>,
    user_id: Option<String>,
    subject_type: Option<String>,
    subject_id: Option<String>,
}

impl MemberBody {
    /// Whether an agent is meant, and which name or id was given.
    fn subject(&self) -> Result<(bool, &str), ApiError> {
        let kind = self.subject_type.as_deref();
        let found = match (self.agent.as_deref(), self.user_id.as_deref()) {
            (Some(agent), _) => Some((true, agent)),
            (None, Some(user)) => Some((false, user)),
            (None, None) => match (kind, self.subject_id.as_deref()) {
                (Some("agent"), Some(id)) => Some((true, id)),
                (Some("user"), Some(id)) => Some((false, id)),
                _ => None,
            },
        };
        found
            .map(|(is_agent, name)| (is_agent, name.trim()))
            .filter(|(_, name)| !name.is_empty())
            .ok_or_else(|| {
                ApiError::validation(
                    "Provide 'agent', 'userId', or both 'subjectType' and 'subjectId'",
                )
            })
    }
}

/// An agent at work here, by its id or as people write it, such as `@builder`.
pub(crate) async fn agent_meant(
    state: &AppState,
    company: Uuid,
    name: &str,
) -> Result<Uuid, ApiError> {
    let missing = || {
        let code = "agent_not_found";
        ApiError::detailed(StatusCode::NOT_FOUND, "Agent not found", code, json!({}))
    };
    let name = name.trim_start_matches('@');
    let Ok(id) = Uuid::parse_str(name) else {
        let found = agent_named(state, company, name).await?;
        return found.map(|agent| agent.id).ok_or_else(missing);
    };
    match state.store.get_agent(id).await {
        Ok(agent) if agent.company_id == company && agent.status != AgentStatus::Terminated => {
            Ok(id)
        }
        Ok(_) | Err(StoreError::NotFound(_)) => Err(missing()),
        Err(err) => Err(err.into()),
    }
}

async fn add_member(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some(MANAGE)).await?;
    let body: MemberBody = parsed(body)?;
    let which = channel_ref(body.channel.as_deref())?;
    known_channel(&state, &caller, &program, &which).await?;
    let (kind, id) = match body.subject()? {
        (true, name) => (
            "agent",
            agent_meant(&state, company, name).await?.to_string(),
        ),
        (false, id) => {
            // Somebody else would find themselves in it on joining.
            let is_here = state.store.is_access_subject(company, "user", id).await?;
            if !is_here {
                return Err(ApiError::not_found("User not found"));
            }
            ("user", id.to_owned())
        }
    };
    to_the_end(async move {
        let user = user_of(&state, &caller, &program).await?;
        let store = &state.store;
        let added = store.add_channel_member(company, &user, &which, (kind, &id));
        let (channel, member, is_new) = added.await?.map_err(refused)?;
        if is_new {
            let details = json!({ "path": channel.path, "subjectType": kind, "subjectId": id });
            let on = ("channel", channel.id);
            let action = "channel.member_added";
            note_change(&state, &caller.actor, company, action, on, &details).await;
        }
        Ok((StatusCode::CREATED, Json(member_view(&member))))
    })
    .await
}

async fn remove_member(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Query(query): Query<Which>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some(MANAGE)).await?;
    let mut body: MemberBody = match body {
        Some(Json(body)) if !body.is_null() => parsed(body)?,
        _ => MemberBody::default(),
    };
    body.channel = body.channel.or(query.channel);
    body.agent = body.agent.or(query.agent);
    body.user_id = body.user_id.or(query.user_id);
    let which = channel_ref(body.channel.as_deref())?;
    known_channel(&state, &caller, &program, &which).await?;
    // By its id also one that is no longer here.
    let (kind, id) = match body.subject()? {
        (true, name) => match Uuid::parse_str(name) {
            Ok(id) => ("agent", id.to_string()),
            Err(_) => (
                "agent",
                agent_meant(&state, company, name).await?.to_string(),
            ),
        },
        (false, id) => ("user", id.to_owned()),
    };
    to_the_end(async move {
        let user = user_of(&state, &caller, &program).await?;
        let store = &state.store;
        let removed = store.remove_channel_member(company, &user, &which, (kind, &id));
        let (channel, removed) = removed.await?.map_err(refused)?;
        if removed {
            let details = json!({ "path": channel.path, "subjectType": kind, "subjectId": id });
            let on = ("channel", channel.id);
            let action = "channel.member_removed";
            note_change(&state, &caller.actor, company, action, on, &details).await;
        }
        Ok(Json(json!({ "removed": removed })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};
    use crate::services::task_giving::{Given, may_give};

    /// A company with keys of Ann and Ben.
    struct Place {
        w: World,
        ann: String,
        ben: String,
    }

    impl Place {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let ben = key_of(&w, &w.ben, None).await;
            Self { w, ann, ben }
        }

        async fn does(&self, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/channels{path}", self.w.company);
            asks(&self.w, Some(key), (method, &at), body).await
        }

        async fn names(&self, key: &str) -> Vec<String> {
            let (status, told) = self.does(key, "GET", "", json!({})).await;
            assert_eq!(status, 200, "{told}");
            let all = told["items"].as_array().unwrap();
            all.iter()
                .map(|one| one["path"].as_str().unwrap().to_owned())
                .collect()
        }

        async fn files(&self, title: &str, channel: &Value, private: bool) -> Uuid {
            let task = self.w.task(title, "todo", &self.w.ann, private).await;
            let (id, at) = (task.to_string(), channel.as_str().unwrap().to_owned());
            let sql = "UPDATE issues SET channel_id = ?, project_id = NULL WHERE id = ?";
            self.w.run(sql, &[&at, &id]).await;
            task
        }

        async fn reads(&self, key: &str, task: Uuid) -> bool {
            let at = format!("/api/issues/{task}");
            asks(&self.w, Some(key), ("GET", &at), json!({})).await.0 == 200
        }
    }

    async fn key_of(w: &World, who: &Actor, scopes: Option<Value>) -> String {
        let key = format!("pcp_board_{}", Uuid::new_v4().simple());
        let person = board_user_id(who).parse().unwrap();
        let hash = crate::auth::sha256_hex(&key);
        let scopes = scopes.map(|scopes| scopes.to_string());
        let store = &w.state.store;
        let made = store.create_board_key(
            person,
            Some(w.company),
            "key",
            &hash,
            scopes.as_deref(),
            None,
            None,
        );
        made.await.unwrap();
        key
    }

    #[test]
    fn names_of_channels_are_read_as_people_write_them() {
        assert_eq!(one_channel(" #Team/Build-1 ").unwrap(), "team/build-1");
        assert_eq!(channel_path("team/").unwrap(), ("team".to_owned(), true));
        assert!(one_channel("team/").is_err());
        for wrong in [
            "", "/", "a//b", "-a", "a b", "a/_b", "ü", "a/../b", "%", "a.b",
        ] {
            assert!(channel_path(wrong).is_err(), "{wrong}");
        }
        assert!(channel_path(&"a".repeat(LONGEST_PATH + 1)).is_err());
        let id = Uuid::new_v4();
        let found = channel_ref(Some(&id.to_string())).unwrap();
        assert_eq!(found, ChannelRef::Id(id));
        assert!(channel_ref(Some(" ")).is_err());
    }

    #[tokio::test]
    async fn a_private_channel_is_there_for_its_members_only() {
        let p = Place::new().await;
        let (ann, ben) = (p.ann.as_str(), p.ben.as_str());
        let new = json!({ "path": "#Secret", "visibility": "private", "description": "x" });
        let (status, made) = p.does(ann, "POST", "", new).await;
        assert_eq!(
            (status, &made["path"], &made["visibility"]),
            (201, &json!("secret"), &json!("private")),
            "{made}"
        );
        let new = json!({ "path": "open" });
        assert_eq!(p.does(ann, "POST", "", new).await.0, 201);
        assert_eq!(p.names(ann).await, ["open", "secret"]);
        assert_eq!(p.names(ben).await, ["open"]);

        // Nothing tells Ben that it is there.
        let secret = json!({ "path": "secret", "description": "y" });
        assert_eq!(p.does(ben, "POST", "", secret).await.0, 404);
        let below = json!({ "path": "secret/more" });
        assert_eq!(p.does(ben, "POST", "", below).await.0, 404);
        let change = json!({ "channel": made["id"], "description": "y" });
        assert_eq!(p.does(ben, "PATCH", "", change).await.0, 404);
        let look = "/members?channel=secret";
        assert_eq!(p.does(ben, "GET", look, json!({})).await.0, 404);
        let at = format!("/api/companies/{}/activity", p.w.company);
        let id = made["id"].as_str().unwrap();
        let feed = async |key: &str| {
            let told = asks(&p.w, Some(key), ("GET", &at), json!({})).await;
            assert_eq!(told.0, 200, "{}", told.1);
            told.1.to_string().contains(id)
        };
        assert!(feed(ann).await);
        assert!(!feed(ben).await);

        // Whoever is let in reads it, and does not change it.
        let person = board_user_id(&p.w.ben);
        let member = json!({ "channel": "secret", "userId": person });
        let added = p.does(ann, "POST", "/members", member.clone()).await;
        assert_eq!(added.0, 201, "{}", added.1);
        assert_eq!(p.names(ben).await, ["open", "secret"]);
        let change = json!({ "channel": "secret", "description": "y" });
        assert_eq!(p.does(ben, "PATCH", "", change).await.0, 403);
        let stranger = json!({ "channel": "secret", "userId": Uuid::new_v4() });
        assert_eq!(p.does(ann, "POST", "/members", stranger).await.0, 404);
        let gone = p.does(ann, "DELETE", "/members", member).await;
        assert_eq!(gone.1["removed"], true);
        assert_eq!(p.names(ben).await, ["open"]);
    }

    #[tokio::test]
    async fn what_is_below_a_private_channel_is_private() {
        let p = Place::new().await;
        let ann = p.ann.as_str();
        let make = async |body: Value| p.does(ann, "POST", "", body).await;
        for path in ["team", "team/build", "team/old", "teams"] {
            assert_eq!(make(json!({ "path": path })).await.0, 201);
        }
        let away = json!({ "channel": "team/old", "archived": true });
        assert_eq!(p.does(ann, "PATCH", "", away).await.0, 200);
        let close = json!({ "path": "team", "visibility": "private" });
        assert_eq!(make(close.clone()).await.0, 201);
        assert_eq!(p.names(&p.ben).await, ["teams"]);
        // One that was put away does not come back open.
        let back = json!({ "channel": "team/old", "archived": false });
        let back = p.does(ann, "PATCH", "", back).await;
        assert_eq!(back.1["visibility"], "private");
        assert_eq!(p.names(&p.ben).await, ["teams"]);
        for path in ["team/build", "team/new"] {
            let open = json!({ "path": path, "visibility": "open" });
            assert_eq!(make(open).await.0, 403, "{path}");
        }
        let new = make(json!({ "path": "team/new" })).await;
        assert_eq!(new.1["visibility"], "private");
        // To say what is so already changes nothing.
        let same = make(close).await;
        assert_eq!(same.0, 201);

        // One that is made above others closes them, if they are Ann's.
        for (key, path) in [(ann, "a/b"), (ann, "c/d"), (p.ben.as_str(), "c/e")] {
            let new = json!({ "path": path });
            assert_eq!(p.does(key, "POST", "", new).await.0, 201);
        }
        let above = json!({ "path": "a", "visibility": "private" });
        assert_eq!(make(above).await.0, 201);
        let above = json!({ "path": "c", "visibility": "private" });
        assert_eq!(make(above).await.0, 403);
        assert_eq!(p.names(&p.ben).await, ["c/d", "c/e", "teams"]);
    }

    #[tokio::test]
    async fn whoever_is_not_in_a_private_channel_gets_none_of_its_tasks() {
        let p = Place::new().await;
        let (ann, ben) = (p.ann.as_str(), p.ben.as_str());
        let made = p.does(ann, "POST", "", json!({ "path": "team" })).await.1;
        let task = p.files("One", &made["id"], false).await;
        let person = board_user_id(&p.w.ben);
        let (above, sql) = (
            task.to_string(),
            "UPDATE issues SET assignee_user_id = ? WHERE id = ?",
        );
        p.w.run(sql, &[&person, &above]).await;
        let part = p.w.task("A part", "todo", &p.w.ben, false).await;
        let below = part.to_string();
        let sql = "UPDATE issues SET parent_id = ? WHERE id = ?";
        p.w.run(sql, &[&above, &below]).await;
        let close = json!({ "path": "team", "visibility": "private" });
        assert_eq!(p.does(ann, "POST", "", close).await.0, 201);
        // Neither what is his own nor what is shared with him helps.
        assert!(!p.reads(ben, task).await && !p.reads(ben, part).await);
        let give = json!({ "assigneeAgentId": p.w.writer, "assigneeUserId": null });
        let at = format!("/api/issues/{task}");
        let given = asks(&p.w, Some(ann), ("PATCH", &at), give.clone()).await;
        assert_eq!(given.0, 422, "{}", given.1);
        let new = json!({ "title": "Another part", "assigneeAgentId": p.w.writer });
        let children = format!("/api/issues/{task}/children");
        let made = asks(&p.w, Some(ann), ("POST", &children), new.clone()).await;
        assert_eq!(made.0, 422, "{}", made.1);
        let member = json!({ "channel": "team", "userId": person });
        assert_eq!(p.does(ann, "POST", "/members", member).await.0, 201);
        assert!(p.reads(ben, task).await && p.reads(ben, part).await);
        let member = json!({ "channel": "team", "agent": "Summarizer" });
        assert_eq!(p.does(ann, "POST", "/members", member).await.0, 201);
        let given = asks(&p.w, Some(ann), ("PATCH", &at), give).await;
        assert_eq!(given.0, 200, "{}", given.1);
        let made = asks(&p.w, Some(ann), ("POST", &children), new).await;
        assert_eq!(made.0, 201, "{}", made.1);
    }

    #[tokio::test]
    async fn closing_a_channel_closes_its_tasks_for_all_but_its_members() {
        let p = Place::new().await;
        let (ann, ben) = (p.ann.as_str(), p.ben.as_str());
        let made = p.does(ann, "POST", "", json!({ "path": "team" })).await.1;
        let task = p.files("One", &made["id"], false).await;
        let part = p.w.task("A part", "todo", &p.w.ann, false).await;
        let (above, below) = (task.to_string(), part.to_string());
        let sql = "UPDATE issues SET parent_id = ?, created_by_user_id = NULL, \
                   responsible_user_id = NULL WHERE id = ?";
        p.w.run(sql, &[&above, &below]).await;
        let own = p.files("Ann's own", &made["id"], true).await;
        assert!(p.reads(ben, task).await && !p.reads(ben, own).await);
        let seen = p.does(ben, "GET", "", json!({})).await.1;
        assert_eq!(seen["items"][0]["threadCount"], 1);
        assert_eq!(seen["items"][0]["readyTaskCount"], 1);

        let close = json!({ "path": "team", "visibility": "private" });
        assert_eq!(p.does(ann, "POST", "", close).await.0, 201);
        assert!(!p.reads(ben, task).await && !p.reads(ben, part).await);
        assert!(p.reads(ann, task).await && p.reads(ann, part).await);
        // A member gets to what is private with the channel, and no further.
        let person = board_user_id(&p.w.ben);
        let member = json!({ "channel": "team", "userId": person });
        assert_eq!(p.does(ann, "POST", "/members", member.clone()).await.0, 201);
        assert!(p.reads(ben, task).await && p.reads(ben, part).await);
        assert!(!p.reads(ben, own).await);
        // The task alone does not come out of it.
        let open = json!({ "visibility": "open" });
        let at = format!("/api/issues/{task}");
        let opened = asks(&p.w, Some(ann), ("PATCH", &at), open).await;
        assert_eq!(opened.0, 422, "{}", opened.1);

        // Its members keep what they had when it is opened.
        let open = json!({ "path": "team", "visibility": "open" });
        assert_eq!(p.does(ann, "POST", "", open).await.0, 201);
        assert!(p.reads(ben, task).await && p.reads(ben, part).await);
        assert!(!p.reads(ben, own).await);
        let last = p.w.state.store.create_user("cy", "cy@example.test", None);
        let cy = last.await.unwrap().id.to_string();
        let scope = paperclip_db::resource_visibility::ReadScope::User(cy);
        let ids = BTreeSet::from([task, part, own]);
        let store = &p.w.state.store;
        let read = store.readable_issue_ids(p.w.company, &scope, &ids).await;
        assert!(read.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_task_below_one_of_a_closer_channel_stays_closed_to_others() {
        let p = Place::new().await;
        let (ann, ben) = (p.ann.as_str(), p.ben.as_str());
        let team = p.does(ann, "POST", "", json!({ "path": "team" })).await.1;
        let new = json!({ "path": "team/build" });
        let build = p.does(ann, "POST", "", new).await.1;
        let above = p.files("Above", &build["id"], false).await;
        let below = p.files("Below", &team["id"], false).await;
        let other = p.files("Other", &team["id"], false).await;
        let ids = [above.to_string(), below.to_string()];
        let sql = "UPDATE issues SET parent_id = ?, privacy_parent_issue_id = ? WHERE id = ?";
        p.w.run(sql, &[&ids[0], &ids[0], &ids[1]]).await;
        let close = json!({ "path": "team", "visibility": "private" });
        assert_eq!(p.does(ann, "POST", "", close).await.0, 201);
        let person = board_user_id(&p.w.ben);
        let member = json!({ "channel": "team", "userId": person });
        assert_eq!(p.does(ann, "POST", "/members", member).await.0, 201);
        assert!(p.reads(ben, other).await);
        assert!(!p.reads(ben, above).await && !p.reads(ben, below).await);
        let member = json!({ "channel": "team/build", "userId": person });
        assert_eq!(p.does(ann, "POST", "/members", member).await.0, 201);
        assert!(p.reads(ben, above).await && p.reads(ben, below).await);

        // Without its channel a private task is just private.
        let sql = "UPDATE issues SET channel_id = NULL WHERE id = ?";
        p.w.run(sql, &[&other.to_string()]).await;
        assert!(!p.reads(ben, other).await && p.reads(ann, other).await);
    }

    #[tokio::test]
    async fn a_run_in_a_private_channel_gives_new_work_to_its_members_only() {
        let p = Place::new().await;
        let ann = p.ann.as_str();
        let made = p.does(ann, "POST", "", json!({ "path": "team" })).await.1;
        let task = p.files("One", &made["id"], false).await;
        let (run, at) = (Uuid::new_v4(), task.to_string());
        let sql = "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
                   created_at, updated_at) VALUES (?, ?, ?, 'issue', ?, 'running', '2026-01-01', '2026-01-01')";
        let (company, writer) = (p.w.company.to_string(), p.w.writer.to_string());
        let binds = [&run.to_string(), &company, &writer, &at];
        p.w.run(sql, &binds.map(String::as_str)).await;
        let run = Actor::Agent {
            agent_id: p.w.writer,
            company_id: p.w.company,
            run_id: Some(run),
            responsible_user_id: board_user_id(&p.w.ann),
            relayed_human_user_id: None,
        };
        let close = json!({ "path": "team", "visibility": "private" });
        assert_eq!(p.does(ann, "POST", "", close).await.0, 201);
        // It names no task, so the new one goes below its own.
        let gives = async || {
            let new = Given::New {
                project: None,
                parent: None,
            };
            let to = (Some(p.w.writer), None);
            let given = may_give(&p.w.state, &run, p.w.company, new, to).await;
            given.map_err(|error| error.status().as_u16())
        };
        assert_eq!(gives().await, Err(422));
        let member = json!({ "channel": "team", "agent": "summarizer" });
        assert_eq!(p.does(ann, "POST", "/members", member).await.0, 201);
        assert_eq!(gives().await, Ok(()));
    }

    #[tokio::test]
    async fn a_channel_is_changed_by_whoever_made_it_or_manages_the_company() {
        let p = Place::new().await;
        let (ann, ben) = (p.ann.as_str(), p.ben.as_str());
        let queue = json!({ "defaultLeaseSec": 60, "ordering": "strict_fifo" });
        let project = p.w.project.to_string();
        let new = json!({ "path": "jobs", "queueConfig": queue, "defaultProjectId": "rocket" });
        let made = p.does(ann, "POST", "", new).await.1;
        assert_eq!(made["defaultProjectId"], json!(project), "{made}");
        let change = json!({ "channel": "jobs", "queueConfig": { "maxClaimAttempts": 3 } });
        assert_eq!(p.does(ben, "PATCH", "", change.clone()).await.0, 403);
        let changed = p.does(ann, "PATCH", "", change.clone()).await.1;
        assert_eq!(
            changed["queueConfig"],
            json!({ "defaultLeaseSec": 60, "ordering": "strict_fifo", "maxClaimAttempts": 3 })
        );
        p.w.run(
            "UPDATE company_memberships SET membership_role = 'admin' WHERE principal_id = ?",
            &[&board_user_id(&p.w.ben)],
        )
        .await;
        assert_eq!(p.does(ben, "PATCH", "", change).await.0, 200);
        for (wrong, status) in [
            (json!({ "queueConfig": { "defaultLeaseSec": 1 } }), 422),
            (json!({ "queueConfig": { "more": 1 } }), 422),
            (json!({ "queueConfig": { "managedPool": {} } }), 422),
            (json!({ "queueConfig": { "managedPool": null } }), 422),
            (json!({ "description": "x".repeat(1001) }), 422),
            (json!({ "defaultProjectId": "nothing" }), 404),
            (json!({ "path": "jobs" }), 422),
        ] {
            let mut body = wrong.clone();
            body["channel"] = json!("jobs");
            let got = p.does(ann, "PATCH", "", body).await;
            assert_eq!(got.0, status, "{wrong} {}", got.1);
        }
        let none = json!({ "channel": "jobs", "queueConfig": null, "defaultProjectId": null });
        let none = p.does(ann, "PATCH", "", none).await.1;
        assert_eq!(none["queueConfig"], json!({}));
        assert_eq!(none["defaultProjectId"], Value::Null);
        // A name of a project that one may not read is no name.
        let sql = "UPDATE projects SET visibility = 'private'";
        p.w.run(sql, &[]).await;
        let hidden = json!({ "channel": "jobs", "defaultProjectId": project });
        assert_eq!(p.does(ben, "PATCH", "", hidden).await.0, 404);
    }

    #[tokio::test]
    async fn a_limited_key_gets_to_its_channels_only() {
        let p = Place::new().await;
        for path in ["team/build", "ops"] {
            let new = json!({ "path": path });
            assert_eq!(p.does(&p.ann, "POST", "", new).await.0, 201);
        }
        let scopes = json!({ "channels": ["team/*"], "actions": ["read", "post"] });
        let key = key_of(&p.w, &p.w.ann, Some(scopes)).await;
        assert_eq!(p.names(&key).await, ["team/build"]);
        for (method, path, body, status) in [
            ("POST", "", json!({ "path": "team/new" }), 201),
            ("POST", "", json!({ "path": "sales" }), 403),
            (
                "PATCH",
                "",
                json!({ "channel": "ops", "archived": true }),
                403,
            ),
            // It may not change one, though Ann may.
            (
                "POST",
                "",
                json!({ "path": "team/build", "description": "x" }),
                403,
            ),
            (
                "PATCH",
                "",
                json!({ "channel": "team/build", "archived": true }),
                403,
            ),
            ("GET", "/members?channel=ops", json!({}), 403),
            ("GET", "/members?channel=nothing", json!({}), 403),
            ("GET", "/members?channel=team/build", json!({}), 200),
        ] {
            let got = p.does(&key, method, path, body.clone()).await;
            assert_eq!(got.0, status, "{method} {path} {body} {}", got.1);
        }
        let read = key_of(&p.w, &p.w.ann, Some(json!({ "actions": ["post"] }))).await;
        assert_eq!(p.does(&read, "GET", "", json!({})).await.0, 403);
    }

    #[tokio::test]
    async fn an_agent_and_its_person_are_both_in_its_channel() {
        let p = Place::new().await;
        let new = json!({ "name": "Tool" });
        let told = p.w.connects(&plain(&p.w.ann), new).await.unwrap();
        let (tool, key) = (id_in(&told["agentId"]), told["apiKey"].as_str().unwrap());
        let new = json!({ "path": "bot", "visibility": "private" });
        assert_eq!(p.does(key, "POST", "", new).await.0, 201);
        assert_eq!(p.names(key).await, ["bot"]);
        assert_eq!(p.names(&p.ann).await, ["bot"]);
        assert!(p.names(&p.ben).await.is_empty());
        let inside = p.does(key, "GET", "/members?channel=bot", json!({})).await;
        let inside = inside.1["items"].as_array().unwrap().clone();
        assert_eq!(inside.len(), 2);
        assert!(
            inside
                .iter()
                .any(|one| one["subjectId"] == json!(tool) && one["displayName"] == "Tool")
        );
        let other = json!({ "channel": "bot", "agent": "@summarizer" });
        assert_eq!(p.does(key, "POST", "/members", other).await.0, 201);
        // For somebody else it does not get to what that one may not read.
        let agent = Actor::Agent {
            agent_id: tool,
            company_id: p.w.company,
            run_id: None,
            responsible_user_id: board_user_id(&p.w.ben),
            relayed_human_user_id: None,
        };
        let bot = ChannelRef::Path("bot".to_owned());
        for (who, sees) in [(agent, false), (p.w.ann.clone(), true)] {
            let scope = require_read_scope(&who).unwrap();
            let found = p.w.state.store.channel(p.w.company, &bot, &scope);
            assert_eq!(found.await.unwrap().is_some(), sees);
        }
    }

    #[tokio::test]
    async fn a_viewer_looks_and_makes_nothing() {
        let p = Place::new().await;
        assert_eq!(
            p.does(&p.ann, "POST", "", json!({ "path": "team" }))
                .await
                .0,
            201
        );
        p.w.run(
            "UPDATE company_memberships SET membership_role = 'viewer' WHERE principal_id = ?",
            &[&board_user_id(&p.w.ben)],
        )
        .await;
        assert_eq!(p.names(&p.ben).await, ["team"]);
        let new = json!({ "path": "mine" });
        assert_eq!(p.does(&p.ben, "POST", "", new).await.0, 403);
        let at = format!("/api/companies/{}/channels", p.w.company);
        assert_eq!(asks(&p.w, None, ("GET", &at), json!({})).await.0, 401);
        let other =
            p.w.state
                .store
                .create_company("Other", "OTH")
                .await
                .unwrap();
        let at = format!("/api/companies/{}/channels", other.id);
        let got = asks(&p.w, Some(&p.ann), ("GET", &at), json!({})).await;
        assert_eq!(got.0, 404);
    }
}
