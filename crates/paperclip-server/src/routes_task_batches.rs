//! Many tasks that are made in one go and wait for each other (P63; TS
//! `createBatchIssuesPlan` in `services/headless-labels-batch.ts` and
//! `packages/shared/src/headless/plans.ts`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use paperclip_db::board_events::event_cursor;
use paperclip_db::channel_posts::NewPost;
use paperclip_db::channels::ChannelRef;
use paperclip_db::task_batches::{BatchMade, BatchOnce, BatchTasks};
use paperclip_domain::IssuePriority;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_agent_instructions::{parsed, said};
use crate::routes_core::path_uuid;
use crate::routes_issues::{ReadyIssue, board_user_id, program_task, ready_issue, save_new_issues};
use crate::routes_privacy::note_change;
use crate::routes_program_channels::{agent_meant, one_channel};
use crate::routes_program_posts::{
    LONGEST_KEY, Words, checked_tags, event_actor, project_for, views,
};
use crate::routes_schedules::unless_hidden;
use crate::services::agent_files::to_the_end;
use crate::services::authorization::require_read_scope;
use crate::services::post_schemas::{checked_blocks, known_schema, said_blocks};
use crate::services::program_labels;
use crate::services::programs::{Caller, Program, scope_denied};
use crate::services::task_giving::may_make_many;

const MOST_TASKS: usize = 200;
/// Of what one task waits for.
const MOST_NEEDS: usize = 100;
const LONGEST_NAME: usize = 64;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/companies/{companyId}/issues/batch", post(create))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BatchBody {
    channel: Option<String>,
    /// For all tasks that say nothing else.
    #[serde(default, deserialize_with = "said")]
    project_id: Option<Option<String>>,
    #[serde(default)]
    board: bool,
    idempotency_key: Option<String>,
    tasks: Vec<PartBody>,
}

/// What a task waits for: the key of another one here, or a task that is
/// there already.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Need {
    Named(String),
    Keyed(Keyed),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Keyed {
    key: String,
}

impl Need {
    fn name(&self) -> &str {
        match self {
            Self::Named(name) | Self::Keyed(Keyed { key: name }) => name.trim(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PartBody {
    key: Option<String>,
    title: Option<String>,
    text: Option<String>,
    description: Option<String>,
    #[serde(default, deserialize_with = "said")]
    project_id: Option<Option<String>>,
    priority: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    tag_labels: Vec<String>,
    #[serde(default)]
    needs: Vec<Need>,
    #[serde(rename = "for")]
    to: Option<String>,
    assignee_agent_id: Option<String>,
    result_schema: Option<String>,
    board: Option<bool>,
    blocks: Option<Vec<Value>>,
}

fn refuse(why: String, code: &str, details: Value) -> ApiError {
    ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, why, code, details)
}

fn invalid(why: String) -> ApiError {
    refuse(why, "validation_error", json!({}))
}

/// How a task is called when it is told what is wrong with it.
fn called(at: usize, task: &PartBody) -> String {
    (task.key.clone()).unwrap_or_else(|| format!("tasks[{at}]"))
}

fn is_key(key: &str) -> bool {
    key.len() <= LONGEST_NAME
        && key.starts_with(|c: char| c.is_ascii_alphanumeric())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// What a task waits for: others here by their place, and tasks that are there
/// already by their name.
#[derive(Debug, Default, PartialEq)]
struct Needs {
    here: Vec<usize>,
    there: Vec<String>,
}

/// What each task waits for, and the order in which they can be made: each
/// after those that it waits for, else as they were said.
fn in_order(tasks: &[PartBody]) -> Result<(Vec<usize>, Vec<Needs>), ApiError> {
    let mut places: HashMap<&str, usize> = HashMap::new();
    let mut twice = BTreeSet::new();
    for (at, task) in tasks.iter().enumerate() {
        let Some(key) = task.key.as_deref() else {
            continue;
        };
        if !is_key(key) {
            return Err(invalid(format!(
                "tasks[{at}].key must have 1 to {LONGEST_NAME} letters, digits, '.', '_' and '-'"
            )));
        }
        if places.insert(key, at).is_some() {
            twice.insert(key);
        }
    }
    if !twice.is_empty() {
        let names: Vec<&str> = twice.into_iter().collect();
        return Err(refuse(
            format!("Duplicate task keys in plan: {}", names.join(", ")),
            "duplicate_task_key",
            json!({ "duplicateKeys": names }),
        ));
    }
    let mut all = Vec::with_capacity(tasks.len());
    let mut unknown = Vec::new();
    for (at, task) in tasks.iter().enumerate() {
        if task.needs.len() > MOST_NEEDS {
            return Err(invalid(format!(
                "Task \"{}\" can wait for at most {MOST_NEEDS} others",
                called(at, task)
            )));
        }
        let mut needs = Needs::default();
        for need in &task.needs {
            let name = need.name();
            match places.get(name) {
                Some(other) if *other == at => return Err(circle(&[called(at, task)])),
                Some(other) if needs.here.contains(other) => {}
                Some(other) => needs.here.push(*other),
                None if names_a_task(name) => needs.there.push(name.to_owned()),
                None => unknown.push((called(at, task), name.to_owned())),
            }
        }
        all.push(needs);
    }
    if !unknown.is_empty() {
        let told: Vec<String> = unknown
            .iter()
            .map(|(task, name)| format!("{task} -> {name}"))
            .collect();
        let unknown: Vec<Value> = unknown
            .iter()
            .map(|(task, name)| json!({ "taskKey": task, "dependency": name }))
            .collect();
        return Err(refuse(
            format!("Unknown dependency keys: {}", told.join(", ")),
            "unknown_dependency_key",
            json!({ "unknownDependencies": unknown }),
        ));
    }
    let mut order = Vec::with_capacity(tasks.len());
    let mut is_made = vec![false; tasks.len()];
    while order.len() < tasks.len() {
        let is_ready = |at: &usize| !is_made[*at] && all[*at].here.iter().all(|at| is_made[*at]);
        let Some(next) = (0..tasks.len()).find(is_ready) else {
            let left = (0..tasks.len()).filter(|at| !is_made[*at]);
            let left: Vec<String> = left.map(|at| called(at, &tasks[at])).collect();
            return Err(circle(&left));
        };
        is_made[next] = true;
        order.push(next);
    }
    Ok((order, all))
}

fn circle(names: &[String]) -> ApiError {
    refuse(
        format!(
            "Cyclic dependencies detected among tasks: {}",
            names.join(", ")
        ),
        "cyclic_dependencies",
        json!({ "cycleKeys": names }),
    )
}

/// Whether this can be the id or the name of a task.
fn names_a_task(name: &str) -> bool {
    Uuid::parse_str(name).is_ok()
        || name.split_once('-').is_some_and(|(prefix, number)| {
            prefix.starts_with(|c: char| c.is_ascii_alphabetic())
                && prefix.bytes().all(|byte| byte.is_ascii_alphanumeric())
                && !number.is_empty()
                && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Somebody who makes many tasks.
struct Making<'a> {
    state: &'a AppState,
    caller: &'a Caller,
    program: &'a Program,
    /// Where they are filed, if in a channel.
    path: Option<String>,
    default_project: Option<Uuid>,
    /// Those that are there already, which others are to wait for.
    there: HashMap<String, Uuid>,
}

impl Making<'_> {
    async fn is_there(&mut self, name: &str) -> Result<Uuid, ApiError> {
        if let Some(id) = self.there.get(name) {
            return Ok(*id);
        }
        // They are saved in capitals. An id is read in both.
        let named = name.to_uppercase();
        let (issue, _) = program_task(self.state, self.caller, &named, "tasks.create").await?;
        if issue.company_id != self.program.company.id {
            return Err(ApiError::resource_not_found());
        }
        self.there.insert(name.to_owned(), issue.id);
        Ok(issue.id)
    }

    /// One task that may be made, without those here that it waits for.
    async fn ready(
        &mut self,
        body: &BatchBody,
        task: &PartBody,
        needs: &Needs,
    ) -> Result<ReadyIssue, ApiError> {
        let (state, actor) = (self.state, &self.caller.actor);
        let company = self.program.company.id;
        let blocks = said_blocks(task.blocks.clone(), None)?;
        let blocks = checked_blocks(state, company, &blocks).await?;
        let result_schema = match &task.result_schema {
            Some(said) => Some(known_schema(state, company, said).await?),
            None => None,
        };
        program_labels::checked(&task.labels)?;
        checked_tags(&task.tag_labels)?;
        let text = task.text.as_deref().filter(|text| !text.trim().is_empty());
        let words = Words {
            title: task.title.as_deref(),
            text,
            // Of both, the text counts here.
            description: text.or(task.description.as_deref()),
        };
        let (title, description) = words.read(&blocks)?;
        let priority = task.priority.as_deref().unwrap_or("medium");
        let priority: IssuePriority = priority
            .parse()
            .map_err(|_| invalid("priority is not known".to_owned()))?;
        let to = task.assignee_agent_id.as_deref().or(task.to.as_deref());
        let agent = match to {
            Some(name) => Some(agent_meant(state, company, name.trim()).await?),
            None => None,
        };
        let said = task.project_id.as_ref().or(body.project_id.as_ref());
        let project = project_for(state, actor, company, said, self.default_project).await?;
        let mut there = Vec::new();
        for name in &needs.there {
            there.push(self.is_there(name).await?);
        }
        let new = parsed(json!({
            "title": title,
            "description": description,
            "status": "todo",
            "priority": priority,
            "projectId": project,
            "assigneeAgentId": agent,
            "blockedByIssueIds": there,
        }))?;
        let is_person = matches!(actor, Actor::Board { .. });
        let post = NewPost {
            channel: self.path.clone(),
            scope: require_read_scope(actor)?,
            user: is_person.then(|| board_user_id(actor)),
            labels: task.labels.clone(),
            tags: task.tag_labels.clone(),
            blocks,
            result_schema,
            on_board: self.path.is_none() || task.board.unwrap_or(body.board),
            once: None,
            key: task.key.clone(),
            actor: event_actor(self.caller, self.program),
        };
        let ready = ready_issue(state, actor, company, None, new).await?;
        Ok(ready.posted(post))
    }
}

/// The tasks as they are now, as far as somebody may still read them.
async fn told(
    state: &AppState,
    caller: &Caller,
    company: Uuid,
    made: &BatchTasks,
    is_again: bool,
) -> Result<Json<Value>, ApiError> {
    // First, so that nothing that comes meanwhile is missed.
    let last = state.store.last_event(company).await?;
    let mut all = Vec::with_capacity(made.len());
    let mut keys = Vec::with_capacity(made.len());
    for (key, id) in made {
        if is_again {
            // One can be gone by now, or be private.
            let found = program_task(state, caller, &id.to_string(), "tasks.create").await;
            if unless_hidden(found)?.is_none() {
                continue;
            }
        }
        all.push(state.store.program_task(company, *id).await?);
        keys.push(key);
    }
    let views = views(state, caller, company, &all, last).await?;
    let tasks: Vec<Value> = views
        .into_iter()
        .zip(keys)
        .map(|(view, key)| {
            json!({
                "key": key,
                "id": view["id"],
                "identifier": view["identifier"],
                "cursor": view["cursor"],
                "issue": view,
            })
        })
        .collect();
    Ok(Json(json!({
        "tasks": tasks,
        "cursor": event_cursor(last),
        "idempotentReplay": is_again,
    })))
}

fn key_is_used() -> ApiError {
    ApiError::detailed(
        StatusCode::CONFLICT,
        "Idempotency key already used with a different plan payload",
        "idempotency_conflict",
        json!({}),
    )
}

async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some("tasks.create")).await?;
    let digest = sha256_hex(&body.to_string());
    let body: BatchBody = parsed(body)?;
    if !(1..=MOST_TASKS).contains(&body.tasks.len()) {
        return Err(invalid(format!("tasks must hold 1 to {MOST_TASKS} tasks")));
    }
    let path = body.channel.as_deref().map(one_channel).transpose();
    let path = path.map_err(in_a_plan)?;
    match &path {
        Some(path) => program.require_channel(path)?,
        None if !program.is_everywhere() => {
            return Err(scope_denied(
                "Caller scopes do not allow tasks that are in no channel",
            ));
        }
        None => {}
    }
    let (order, needs) = in_order(&body.tasks)?;
    let once = match &body.idempotency_key {
        Some(key) if !(1..=LONGEST_KEY).contains(&key.chars().count()) => {
            return Err(invalid(format!(
                "idempotencyKey must have 1 to {LONGEST_KEY} characters"
            )));
        }
        Some(key) => Some(BatchOnce {
            author: match &program.agent {
                Some((id, _)) => format!("agent:{id}"),
                None => format!("user:{}", board_user_id(&caller.actor)),
            },
            key: key.clone(),
            digest,
        }),
        None => None,
    };
    // First, as an agent can be gone by now, or these filled a limit.
    if let Some(once) = &once {
        match state.store.batch_before(company, once).await? {
            Some(BatchMade::Before(made)) => {
                let told = told(&state, &caller, company, &made, true).await?;
                return Ok((StatusCode::OK, told));
            }
            Some(_) => return Err(key_is_used()),
            None => {}
        }
    }
    let busy = match &caller.actor {
        Actor::Agent { agent_id, .. } => Some(Busy::begin(*agent_id)?),
        _ => None,
    };
    may_make_many(&state, &caller.actor, company, &vec![None; order.len()]).await?;
    let before = match &path {
        Some(path) => {
            let at = ChannelRef::Path(path.clone());
            let scope = require_read_scope(&caller.actor)?;
            state.store.channel(company, &at, &scope).await?
        }
        None => None,
    };
    let mut making = Making {
        state: &state,
        caller: &caller,
        program: &program,
        path,
        default_project: before.as_ref().and_then(|channel| channel.default_project),
        there: HashMap::new(),
    };
    let mut all: Vec<ReadyIssue> = Vec::with_capacity(order.len());
    let mut names: BatchTasks = Vec::with_capacity(order.len());
    let mut ids: HashMap<usize, Uuid> = HashMap::new();
    for at in order {
        let task = &body.tasks[at];
        let ready = making.ready(&body, task, &needs[at]).await;
        let ready = ready.map_err(|err| about(&called(at, task), err))?;
        let here: Vec<Uuid> = (needs[at].here.iter())
            .filter_map(|at| ids.get(at).copied())
            .collect();
        let ready = ready.after(&here)?;
        ids.insert(at, ready.id());
        names.push((task.key.clone(), ready.id()));
        all.push(ready);
    }
    let agents: Vec<Option<Uuid>> = all.iter().map(ReadyIssue::agent).collect();
    may_make_many(&state, &caller.actor, company, &agents).await?;
    let is_new_channel = before.is_none();
    to_the_end(async move {
        // Until all is filed, by which it is counted.
        let _until_filed = busy;
        let actor = &caller.actor;
        let kept = (once.as_ref(), &names);
        let made = save_new_issues(&state, actor, company, &all, kept).await?;
        match made {
            BatchMade::New(made) => {
                let first = made.first().map(|issue| issue.id);
                if let (true, Some(first)) = (is_new_channel, first)
                    && let Some((id, path)) =
                        state.store.program_task(company, first).await?.channel
                {
                    let (on, details) = (("channel", id), json!({ "path": path }));
                    note_change(&state, actor, company, "channel.created", on, &details).await;
                }
                let told = told(&state, &caller, company, &names, false).await?;
                Ok((StatusCode::CREATED, told))
            }
            BatchMade::Before(made) => {
                let told = told(&state, &caller, company, &made, true).await?;
                Ok((StatusCode::OK, told))
            }
            BatchMade::KeyIsUsed => Err(key_is_used()),
        }
    })
    .await
}

/// Agents that make tasks by a plan right now.
static BUSY: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Mutex::default);

/// An agent makes one plan at a time, as each counts what it made before.
struct Busy(Uuid);

impl Busy {
    fn begin(agent: Uuid) -> Result<Self, ApiError> {
        let mut busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        if busy.insert(agent) {
            return Ok(Self(agent));
        }
        Err(ApiError::detailed(
            StatusCode::TOO_MANY_REQUESTS,
            "Another plan of this agent is made right now. Try again when that is done",
            "batch_in_progress",
            json!({}),
        ))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        busy.remove(&self.0);
    }
}

/// What is wrong with a plan is told in one way.
fn in_a_plan(err: ApiError) -> ApiError {
    match err {
        ApiError::BadRequest(why) => invalid(why),
        ApiError::Detailed {
            status: StatusCode::BAD_REQUEST,
            message,
            code,
            details,
        } => refuse(message, &code, details),
        err => err,
    }
}

/// The same error, which says which task it is about.
fn about(task: &str, err: ApiError) -> ApiError {
    let say = |why: String| format!("Task \"{task}\": {why}");
    match in_a_plan(err) {
        ApiError::NotFound(why) => ApiError::NotFound(say(why)),
        ApiError::Conflict(why) => ApiError::Conflict(say(why)),
        ApiError::Forbidden(why) => ApiError::Forbidden(say(why)),
        ApiError::Validation(why) => ApiError::Validation(say(why)),
        ApiError::Detailed {
            status,
            message,
            code,
            details,
        } => ApiError::Detailed {
            status,
            message: say(message),
            code,
            details,
        },
        err => err,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    fn parts(all: &[(&str, &[&str])]) -> Vec<PartBody> {
        let part = |(key, needs): &(&str, &[&str])| PartBody {
            key: (!key.is_empty()).then(|| (*key).to_owned()),
            needs: needs
                .iter()
                .map(|one| Need::Named((*one).to_owned()))
                .collect(),
            ..PartBody::default()
        };
        all.iter().map(part).collect()
    }

    fn code(err: ApiError) -> String {
        match err {
            ApiError::Detailed { code, .. } => code,
            err => err.to_string(),
        }
    }

    #[test]
    fn tasks_are_made_after_what_they_wait_for() {
        let all = parts(&[
            ("c", &["b", "b"]),
            ("a", &[]),
            ("b", &["a", "SUM-7"]),
            ("", &["c"]),
            ("e", &[]),
        ]);
        let (order, needs) = in_order(&all).unwrap();
        assert_eq!(order, [1, 2, 0, 3, 4]);
        assert_eq!(needs[2].there, ["SUM-7"]);
        assert_eq!(needs[0].here, [2]);
        for (wrong, why) in [
            (parts(&[("a", &[]), ("a", &[])]), "duplicate_task_key"),
            (parts(&[("a", &["a"])]), "cyclic_dependencies"),
            (
                parts(&[("a", &["b"]), ("b", &["a"])]),
                "cyclic_dependencies",
            ),
            (parts(&[("a", &["none"])]), "unknown_dependency_key"),
            (parts(&[("-a", &[])]), "validation_error"),
        ] {
            assert_eq!(code(in_order(&wrong).unwrap_err()), why);
        }
    }

    /// A company with a key of Ann and an agent from outside.
    struct Plant {
        w: World,
        ann: String,
        tool: String,
        agent: Uuid,
    }

    impl Plant {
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

        async fn makes(&self, key: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/issues/batch", self.w.company);
            asks(&self.w, Some(key), ("POST", &at), body).await
        }

        async fn count(&self) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM issues")
                .fetch_one(self.w.state.store.pool())
                .await
                .unwrap()
        }

        async fn ready(&self) -> i64 {
            let sql = "SELECT COUNT(*) FROM board_events WHERE event_type = 'task.ready'";
            let pool = self.w.state.store.pool();
            sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
        }
    }

    #[tokio::test]
    async fn many_tasks_are_made_once_and_wait_for_each_other() {
        let p = Plant::new().await;
        let before = p.w.files_task(&p.w.ann, json!({ "title": "Before" })).await;
        let plan = json!({
            "channel": "plant", "idempotencyKey": "k",
            "tasks": [
                { "key": "last", "title": "Last", "needs": ["first", { "key": "mid" }] },
                { "key": "first", "text": "First\n\nWith more", "labels": { "kind": "x" } },
                { "key": "mid", "title": "Mid", "needs": [before], "tagLabels": ["t"] },
            ],
        });
        let made = p.makes(&p.tool, plan.clone()).await;
        assert_eq!(made.0, 201, "{}", made.1);
        let tasks = made.1["tasks"].as_array().unwrap();
        let keys: Vec<&str> = tasks
            .iter()
            .map(|one| one["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["first", "mid", "last"]);
        assert_eq!(tasks[0]["issue"]["title"], "First");
        assert_eq!(tasks[0]["issue"]["kvLabels"], json!({ "kind": "x" }));
        assert_eq!(tasks[1]["issue"]["tagLabels"], json!(["t"]));
        assert_eq!(tasks[2]["issue"]["channel"], "plant");
        assert_eq!(p.ready().await, 1);
        let (company, last) = (p.w.company, id_in(&tasks[2]["id"]));
        let waits = p.w.state.store.blockers_of(company, last).await.unwrap();
        let mut both = [id_in(&tasks[0]["id"]), id_in(&tasks[1]["id"])];
        both.sort();
        assert_eq!(BTreeSet::from_iter(waits), BTreeSet::from(both));

        let again = p.makes(&p.tool, plan.clone()).await;
        assert_eq!((again.0, &again.1["idempotentReplay"]), (200, &json!(true)));
        assert_eq!(again.1["tasks"][2]["id"], tasks[2]["id"]);
        assert_eq!(p.count().await, 4);
        let mut other = plan.clone();
        other["tasks"][0]["title"] = json!("Other");
        assert_eq!(p.makes(&p.tool, other).await.0, 409);
        // The key of one is nothing to another.
        assert_eq!(p.makes(&p.ann, plan).await.0, 201);
    }

    #[tokio::test]
    async fn all_are_made_or_none() {
        let p = Plant::new().await;
        let given = json!({ "tasks": [
            { "key": "a", "title": "A", "for": "Tool" },
            { "key": "b", "title": "B", "assigneeAgentId": p.agent, "needs": ["a"] },
        ] });
        let made = p.makes(&p.ann, given).await;
        assert_eq!(made.0, 201, "{}", made.1);
        assert_eq!(made.1["tasks"][0]["issue"]["scope"], "board");
        assert_eq!(p.ready().await, 0);
        let count = p.count().await;
        let hidden = p.w.files_task(&p.w.ben, json!({ "title": "Hidden" })).await;
        p.w.run(
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            &[&hidden.to_string()],
        )
        .await;
        let finding = json!([{ "schema": "finding", "version": 1, "data": {} }]);
        for (task, status) in [
            (json!({ "title": "B", "for": "Nobody" }), 404),
            (json!({ "title": "B", "needs": ["SUM-999"] }), 404),
            (json!({ "title": "B", "needs": [hidden] }), 404),
            (json!({ "title": "B", "needs": ["x"] }), 422),
            (json!({ "title": "B", "blocks": finding }), 422),
            (json!({ "title": "B", "resultSchema": "none@1" }), 422),
            (json!({ "title": "B", "projectId": "none" }), 404),
            (json!({ "title": "B", "labels": { "A": "x" } }), 422),
            (json!({ "title": "B", "more": 1 }), 422),
            (json!({}), 422),
        ] {
            let plan = json!({ "tasks": [{ "title": "A" }, task] });
            let done = p.makes(&p.ann, plan).await;
            assert_eq!(done.0, status, "{task}: {}", done.1);
        }
        assert_eq!(p.makes(&p.ann, json!({ "tasks": [] })).await.0, 422);
        assert_eq!(p.count().await, count + 1);

        // What is only seen when the second is saved takes back the first.
        let at = format!("/api/companies/{}/channels", p.w.company);
        let closed = json!({ "path": "closed", "visibility": "private" });
        let made = asks(&p.w, Some(&p.ann), ("POST", &at), closed).await;
        assert_eq!(made.0, 201, "{}", made.1);
        let plan = json!({ "channel": "closed", "tasks": [
            { "title": "A" }, { "title": "B", "for": "Tool" },
        ] });
        let done = p.makes(&p.ann, plan).await;
        assert_eq!(done.0, 409, "{}", done.1);
        assert_eq!(p.count().await, count + 1);
    }

    #[tokio::test]
    async fn long_and_dense_plans_are_made_too() {
        let p = Plant::new().await;
        let chain: Vec<Value> = (0..MOST_TASKS)
            .map(|at| {
                let from = at.saturating_sub(20);
                let needs: Vec<String> = (from..at).map(|at| format!("k{at}")).collect();
                json!({ "key": format!("k{at}"), "title": "One", "needs": needs })
            })
            .collect();
        let made = p.makes(&p.ann, json!({ "tasks": chain })).await;
        assert_eq!(made.0, 201, "{}", made.1);
        assert_eq!(p.ready().await, 1);
        let last = made.1["tasks"][MOST_TASKS - 1]["identifier"].as_str();
        let next = json!({ "tasks": [
            { "title": "Next", "text": "Text", "description": "Other",
                "needs": [last.unwrap().to_lowercase()] },
        ] });
        let next = p.makes(&p.ann, next).await;
        assert_eq!(next.0, 201, "{}", next.1);
        let next = &next.1["tasks"][0]["issue"];
        assert_eq!(next["blockedByIssueIds"].as_array().unwrap().len(), 1);
        assert_eq!(next["description"], "Text");
    }

    #[tokio::test]
    async fn an_agent_without_trust_cannot_have_tasks_wait() {
        let p = Plant::new().await;
        let bound = json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": p.w.company,
                "issueIds": [Uuid::new_v4()],
            } },
        });
        let may = "UPDATE agents SET permissions = ?";
        p.w.run(may, &[&bound.to_string()]).await;
        let plan = json!({ "tasks": [
            { "key": "a", "title": "A" }, { "title": "B", "needs": ["a"] },
        ] });
        let done = p.makes(&p.tool, plan).await;
        assert_eq!(done.0, 403, "{}", done.1);
        assert!(done.1.to_string().contains("waits for"), "{}", done.1);
    }

    #[tokio::test]
    async fn an_agent_makes_no_more_than_it_may_and_a_key_only_where_it_may() {
        let p = Plant::new().await;
        let many = |count: usize| {
            let tasks: Vec<Value> = (0..count).map(|_| json!({ "title": "One" })).collect();
            json!({ "channel": "plant", "tasks": tasks })
        };
        let too_many = p.makes(&p.tool, many(101)).await;
        assert_eq!(too_many.0, 429, "{}", too_many.1);
        assert_eq!(p.count().await, 0);
        // Two at once are not both counted as the first.
        let (one, other) = tokio::join!(p.makes(&p.tool, many(60)), p.makes(&p.tool, many(60)));
        let mut both = [one.0, other.0];
        both.sort_unstable();
        assert_eq!(both, [201, 429]);
        assert_eq!(p.makes(&p.tool, many(41)).await.0, 429);
        assert_eq!(p.makes(&p.ann, many(200)).await.0, 201);
        assert_eq!(p.makes(&p.ann, many(201)).await.0, 422);

        let scopes = json!({ "actions": ["tasks.create"], "channels": ["plant"] });
        let key = p.w.limited_key(Some(scopes), None).await;
        assert_eq!(p.makes(&key, many(1)).await.0, 201);
        let elsewhere = json!({ "channel": "team", "tasks": [{ "title": "A" }] });
        assert_eq!(p.makes(&key, elsewhere).await.0, 403);
        let nowhere = json!({ "tasks": [{ "title": "A" }] });
        assert_eq!(p.makes(&key, nowhere).await.0, 403);
        let scopes = json!({ "actions": ["post"] });
        let key = p.w.limited_key(Some(scopes), None).await;
        assert_eq!(p.makes(&key, many(1)).await.0, 403);
    }
}
