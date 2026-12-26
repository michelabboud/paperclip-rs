//! Labels with values, data, what a result has to be like and the channel of a
//! task, as the board's own addresses take them (P66; TS
//! `services/issue-structured-fields.ts`).

use std::collections::{BTreeMap, BTreeSet};

use axum::http::StatusCode;
use paperclip_db::board_events::ProgramComment;
use paperclip_db::channel_posts::NewPost;
use paperclip_db::channels::ChannelRef;
use paperclip_db::program_changes::{BlocksChange, ProgramChange};
use paperclip_db::task_claims::NewDemand;
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::said;
use crate::routes_issues::board_user_id;
use crate::routes_program_channels::{channel_path, known_channel, one_channel};
use crate::routes_program_posts::{channels_meant, event_actor, labels_in};
use crate::routes_task_claims::{channel_to, label_change, may_move, other_demand};
use crate::routes_task_handling::scope_change;
use crate::services::authorization::require_read_scope;
use crate::services::post_schemas::{
    Block, SchemaRef, checked_blocks, known_schema, none_is_right, said_blocks, schema_named,
};
use crate::services::program_labels;
use crate::services::programs::{Caller, Program};
use crate::services::schema_fences::{fenced, joined};

/// A list can be asked for by so many labels.
const MOST_FILTERS: usize = 16;

/// What can be said of a new task.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewData {
    kv_labels: Option<BTreeMap<String, String>>,
    result_schema_ref: Option<String>,
    schema_blocks: Option<Vec<Value>>,
    channel: Option<String>,
    scope: Option<String>,
    pub(crate) label_ids: Option<BTreeSet<Uuid>>,
}

/// What can be changed of a task, or said with a comment on it.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChangedData {
    /// With null, there is no such label from then on.
    kv_labels: Option<BTreeMap<String, Option<String>>>,
    #[serde(default, deserialize_with = "said")]
    result_schema_ref: Option<Option<String>>,
    schema_blocks: Option<Vec<Value>>,
    #[serde(default, deserialize_with = "said")]
    channel: Option<Option<String>>,
    scope: Option<String>,
    /// All labels that it has from then on.
    label_ids: Option<BTreeSet<Uuid>>,
    pub(crate) comment_kv_labels: Option<BTreeMap<String, String>>,
    pub(crate) comment_schema_blocks: Option<Vec<Value>>,
}

impl ChangedData {
    /// Whether it changes nothing of the task itself.
    pub(crate) fn is_empty(&self) -> bool {
        self.kv_labels.is_none()
            && self.result_schema_ref.is_none()
            && self.schema_blocks.is_none()
            && self.channel.is_none()
            && self.scope.is_none()
            && self.label_ids.is_none()
    }
}

/// Refuse labels that the company does not have.
pub(crate) async fn check_labels(
    state: &AppState,
    company: Uuid,
    labels: &BTreeSet<Uuid>,
) -> Result<(), ApiError> {
    if state.store.has_labels(company, labels).await? {
        return Ok(());
    }
    Err(ApiError::validation(
        "One or more labels are invalid for this company",
    ))
}

/// Who this is where programs ask.
async fn as_program(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<(Caller, Program), ApiError> {
    let caller = Caller::of(actor.clone());
    let program = caller.known(state, company, Some("write")).await?;
    Ok((caller, program))
}

/// The name of a channel that somebody names in this way or by its id.
async fn channel_named(
    state: &AppState,
    caller: &Caller,
    program: &Program,
    said: &str,
) -> Result<String, ApiError> {
    let Ok(id) = Uuid::parse_str(said.trim()) else {
        return one_channel(said);
    };
    let channel = known_channel(state, caller, program, &ChannelRef::Id(id)).await?;
    match channel.archived_at {
        None => Ok(channel.path),
        Some(_) => Err(ApiError::not_found("Channel not found")),
    }
}

async fn demanded(state: &AppState, company: Uuid, said: &str) -> Result<String, ApiError> {
    known_schema(state, company, &said.to_lowercase()).await
}

/// What of a new task has to be saved in another way than all else, if anything.
pub(crate) async fn of_new(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    data: NewData,
    description: Option<&str>,
) -> Result<Option<NewPost>, ApiError> {
    match (data.scope.as_deref(), &data.channel) {
        (None | Some("board"), _) | (Some("channel"), Some(_)) => {}
        _ => {
            return Err(ApiError::validation(
                "scope must be board, or channel with a channel",
            ));
        }
    }
    let labels = data.kv_labels.unwrap_or_default();
    program_labels::checked(&labels)?;
    let mut blocks = said_blocks(data.schema_blocks, None)?;
    blocks.extend(fenced(description.unwrap_or_default(), true)?);
    let demand = data.result_schema_ref;
    if labels.is_empty() && blocks.is_empty() && demand.is_none() && data.channel.is_none() {
        return Ok(None);
    }
    let result_schema = match demand {
        Some(said) => Some(demanded(state, company, &said).await?),
        None => None,
    };
    let blocks = checked_blocks(state, company, &joined(blocks)?).await?;
    let (caller, program) = as_program(state, actor, company).await?;
    let channel = match data.channel {
        Some(said) => Some(channel_named(state, &caller, &program, &said).await?),
        None => None,
    };
    let is_person = matches!(actor, Actor::Board { .. });
    let is_shown = data.scope.as_deref() == Some("board");
    if is_shown && channel.is_some() && !is_person {
        return Err(ApiError::forbidden("Agents cannot change issue scope"));
    }
    Ok(Some(NewPost {
        on_board: channel.is_none() || is_shown,
        channel,
        scope: require_read_scope(actor)?,
        user: is_person.then(|| board_user_id(actor)),
        labels,
        tags: Vec::new(),
        blocks,
        result_schema,
        once: None,
        key: None,
        actor: event_actor(&caller, &program),
    }))
}

/// What changes in the data of a task, if anything.
async fn changed_blocks(
    state: &AppState,
    issue: &Issue,
    said: Option<Vec<Value>>,
    description: Option<&Option<String>>,
) -> Result<Option<BlocksChange>, ApiError> {
    let words = description.filter(|words| **words != issue.description);
    let new = words.and_then(Option::as_deref).unwrap_or_default();
    let new = fenced(new, true)?;
    if let Some(said) = said {
        let mut all = said_blocks(Some(said), None)?;
        all.extend(new);
        let all = checked_blocks(state, issue.company_id, &joined(all)?).await?;
        return Ok(Some(BlocksChange::All(all)));
    }
    if words.is_none() {
        return Ok(None);
    }
    // There can be more in an old text than could be saved now.
    let gone = fenced(issue.description.as_deref().unwrap_or_default(), false)?;
    let gone: Vec<Value> = gone.iter().map(Block::stored).collect();
    let new = checked_blocks(state, issue.company_id, &joined(new)?).await?;
    Ok((gone != new).then_some(BlocksChange::Words { gone, new }))
}

/// What of a change of a task has to be saved in another way than all else.
pub(crate) async fn of_change(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    data: ChangedData,
    description: Option<&Option<String>>,
) -> Result<Option<ProgramChange>, ApiError> {
    let company = issue.company_id;
    let is_nothing = data.is_empty();
    let blocks = changed_blocks(state, issue, data.schema_blocks, description).await?;
    if is_nothing && blocks.is_none() {
        return Ok(None);
    }
    let is_agent = matches!(actor, Actor::Agent { .. });
    let now = state.store.program_task(company, issue.id).await?;
    let (caller, program) = as_program(state, actor, company).await?;
    let labels = match data.kv_labels {
        Some(said) => {
            let (mut set, mut unset) = (BTreeMap::new(), Vec::new());
            for (name, value) in said {
                match value {
                    Some(value) => {
                        set.insert(name, value);
                    }
                    None => unset.push(name),
                }
            }
            Some(label_change(set, unset, BTreeMap::new())?)
        }
        None => None,
    };
    if let Some(labels) = &data.label_ids {
        check_labels(state, company, labels).await?;
    }
    let demand = match data.result_schema_ref {
        Some(Some(said)) => Some(Some(demanded(state, company, &said).await?)),
        said => said,
    };
    let demand = demand.filter(|next| *next != now.result_schema);
    if is_agent && demand.is_some() && now.result_schema.is_some() {
        return Err(other_demand());
    }
    let mut on_board = scope_change(is_agent, &now.scope, data.scope.as_deref())?;
    let is_in_channel = now.scope == "channel";
    let channel = match data.channel {
        None => None,
        Some(_) if issue.conversation_agent_id.is_some() => {
            return Err(ApiError::validation(
                "Conversation issues cannot belong to a channel",
            ));
        }
        Some(None) if now.channel.is_none() => None,
        Some(None) if is_agent => {
            return Err(ApiError::forbidden(
                "Agents cannot take a task out of its channel",
            ));
        }
        Some(None) => {
            on_board = is_in_channel.then_some(true);
            Some(None)
        }
        Some(Some(said)) => {
            may_move(state, actor, issue).await?;
            let path = channel_named(state, &caller, &program, &said).await?;
            if data.scope.is_none() {
                on_board = (!is_in_channel).then_some(false);
            }
            Some(channel_to(&caller, &program, Some(&path))?)
        }
    };
    let change = ProgramChange {
        by: event_actor(&caller, &program),
        labels,
        demand: demand.map(|schema| NewDemand {
            schema,
            only_if_none: is_agent,
        }),
        on_board,
        project: None,
        blocks,
        channel,
        tags: data.label_ids,
    };
    Ok(Some(change).filter(|change| !change.fields().is_empty()))
}

/// The labels and the data that come with a comment of the board, if any.
pub(crate) async fn of_comment(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (labels, blocks): (Option<BTreeMap<String, String>>, Option<Vec<Value>>),
    text: &str,
) -> Result<Option<ProgramComment>, ApiError> {
    let labels = labels.unwrap_or_default();
    program_labels::checked(&labels)?;
    let mut blocks = said_blocks(blocks, None)?;
    blocks.extend(fenced(text, true)?);
    if labels.is_empty() && blocks.is_empty() {
        return Ok(None);
    }
    let blocks = checked_blocks(state, company, &joined(blocks)?).await?;
    let (caller, program) = as_program(state, actor, company).await?;
    Ok(Some(ProgramComment {
        actor: event_actor(&caller, &program),
        labels,
        blocks,
        ..ProgramComment::default()
    }))
}

/// Refuse that an agent ends a task without the result that is asked for.
/// `given` is the data that comes with the end, which was looked at before.
pub(crate) async fn require_result(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    asked: &str,
    given: &[Value],
) -> Result<(), ApiError> {
    let refused = |why: String, mistakes: Vec<String>, schema: Value| {
        let details = json!({
            "requiredResultSchema": asked,
            "jsonSchema": schema,
            "errors": mistakes,
        });
        let code = "result_schema_validation_failed";
        ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, why, code, details)
    };
    let at = SchemaRef::read(asked);
    let schema = match &at {
        Some(at) => schema_named(state, issue.company_id, at).await?,
        None => None,
    };
    let (Some(at), Some(schema)) = (at, schema) else {
        let why = format!("Result schema '{asked}' is not registered");
        return Err(refused(why.clone(), vec![why], Value::Null));
    };
    let is_it = |block: &Value| block["schema"] == at.name && block["version"] == at.version;
    if given.iter().any(is_it) {
        return Ok(());
    }
    let me = match actor {
        Actor::Agent { agent_id, .. } => Some(*agent_id),
        _ => None,
    };
    // Nothing that others say who are not trusted is the result.
    let said = state.store.replies_with_data(issue.id, &at.name, me);
    let said = said.await?;
    let is_there = |blocks: &Value| {
        let blocks = blocks.as_array();
        blocks.is_some_and(|blocks| blocks.iter().any(is_it))
    };
    if said.iter().any(|reply| is_there(&reply.blocks)) {
        return Ok(());
    }
    // What a program or a run wrote was not looked at when it was saved.
    let mut written = Vec::new();
    for reply in &said {
        let blocks = fenced(&reply.body, false)?.into_iter();
        written.extend(blocks.filter(|block| block.schema == at));
    }
    if written.is_empty() {
        let why = format!(
            "The task asks for a result like '{asked}'. Say it in schemaBlocks, or in a comment \
             as a block of code that begins with ```json schema={asked}, before you set it to done"
        );
        let mistake = format!("Missing required result schema block '{asked}'");
        return Err(refused(why, vec![mistake], schema));
    }
    let written = written.into_iter().map(|block| block.data).collect();
    let mistakes = none_is_right(issue.company_id, schema.clone(), written).await?;
    if mistakes.is_empty() {
        return Ok(());
    }
    let why = format!(
        "Result schema '{asked}' validation failed: {}",
        mistakes.join("; ")
    );
    Err(refused(why, mistakes, schema))
}

/// What a list is limited to.
#[derive(Debug, Default)]
pub(crate) struct Chosen {
    /// Without it, to nothing.
    pub tasks: Option<BTreeSet<Uuid>>,
    /// Those that are only in a channel are shown too. That is asked for by a
    /// channel or a label with a value.
    pub with_channels: bool,
}

/// Which tasks a list is limited to by `channel`, `kvLabel` and `labelId`.
pub(crate) async fn chosen(
    state: &AppState,
    caller: &Caller,
    company: Uuid,
    query: &BTreeMap<String, Vec<String>>,
) -> Result<Chosen, ApiError> {
    let labels = match query.get("kvLabel") {
        None => Vec::new(),
        Some(said) => {
            if said.len() > MOST_FILTERS || said.iter().any(|one| one.trim().is_empty()) {
                let why = format!("kvLabel can be there 1 to {MOST_FILTERS} times, with a label");
                let code = "invalid_label_filter";
                let status = StatusCode::BAD_REQUEST;
                return Err(ApiError::detailed(status, why, code, json!({})));
            }
            labels_in(said)?
        }
    };
    let channels = match query.get("channel").and_then(|said| said.first()) {
        None => None,
        Some(said) => {
            let program = caller.known(state, company, Some("read")).await?;
            let said = said.trim();
            let found = match Uuid::parse_str(said) {
                Ok(id) => match known_channel(state, caller, &program, &ChannelRef::Id(id)).await {
                    Ok(channel) if channel.archived_at.is_none() => vec![channel],
                    Ok(_) => Vec::new(),
                    Err(err) if err.status() == StatusCode::NOT_FOUND => Vec::new(),
                    Err(err) => return Err(err),
                },
                Err(_) => {
                    let below = said.strip_suffix("/*").map(|path| format!("{path}/"));
                    let at = channel_path(below.as_deref().unwrap_or(said))?;
                    channels_meant(state, caller, &program, company, &at).await?
                }
            };
            Some(found.iter().map(|one| one.id).collect::<Vec<_>>())
        }
    };
    let labelled = match query.get("labelId").and_then(|said| said.first()) {
        None => None,
        Some(said) if said.trim().is_empty() => None,
        Some(said) => {
            let label = Uuid::parse_str(said.trim())
                .map_err(|_| ApiError::validation("labelId must be a UUID"))?;
            Some(state.store.tasks_labelled(company, label).await?)
        }
    };
    if labels.is_empty() && channels.is_none() {
        return Ok(Chosen {
            tasks: labelled,
            with_channels: false,
        });
    }
    let tasks = state
        .store
        .tasks_with(company, channels.as_deref(), &labels);
    let mut tasks = tasks.await?;
    if let Some(labelled) = labelled {
        tasks.retain(|task| labelled.contains(task));
    }
    Ok(Chosen {
        tasks: Some(tasks),
        with_channels: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    /// A company with a key of Ann and an agent from outside.
    struct Desk {
        w: World,
        ann: String,
        tool: String,
        agent: Uuid,
    }

    /// Data for a schema, in a text.
    fn written(schema: &str, data: &Value) -> String {
        format!("Here:\n\n```json schema={schema}\n{data}\n```")
    }

    fn block(data: &Value) -> Value {
        json!({ "schema": "size", "version": 1, "data": data })
    }

    impl Desk {
        /// With a schema `size@1`.
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let told = w.connects(&plain(&w.ann), json!({ "name": "Tool" })).await;
            let told = told.unwrap();
            let desk = Self {
                ann,
                tool: told["apiKey"].as_str().unwrap().to_owned(),
                agent: id_in(&told["agentId"]),
                w,
            };
            let schema = json!({
                "type": "object",
                "required": ["size"],
                "properties": { "size": { "type": "integer" } },
            });
            let new = json!({ "name": "size", "version": 1, "jsonSchema": schema });
            let at = desk.at("schemas");
            let made = asks(&desk.w, Some(&desk.ann), ("POST", &at), new).await;
            assert!((200..300).contains(&made.0), "{}", made.1);
            desk
        }

        fn at(&self, what: &str) -> String {
            format!("/api/companies/{}/{what}", self.w.company)
        }

        async fn files(&self, key: &str, new: Value) -> (u16, Value) {
            asks(&self.w, Some(key), ("POST", &self.at("issues")), new).await
        }

        async fn task(&self, new: Value) -> Uuid {
            let made = self.files(&self.ann, new).await;
            assert_eq!(made.0, 201, "{}", made.1);
            id_in(&made.1["id"])
        }

        async fn changes(&self, key: &str, task: Uuid, change: Value) -> (u16, Value) {
            let at = format!("/api/issues/{task}");
            asks(&self.w, Some(key), ("PATCH", &at), change).await
        }

        async fn says(&self, key: &str, task: Uuid, body: Value) -> (u16, Value) {
            let at = format!("/api/issues/{task}/comments");
            asks(&self.w, Some(key), ("POST", &at), body).await
        }
    }

    #[tokio::test]
    async fn a_task_of_the_board_has_labels_and_data() {
        let d = Desk::new().await;
        let (one, two) = (json!({ "size": 1 }), json!({ "size": 2 }));
        let made = d
            .files(
                &d.ann,
                json!({
                    "title": "One",
                    "kvLabels": { "env": "prod" },
                    "schemaBlocks": [block(&one)],
                    "description": written("Size@1", &two),
                    "resultSchemaRef": " SIZE@1 ",
                }),
            )
            .await;
        assert_eq!(made.0, 201, "{}", made.1);
        let told = made.1;
        assert_eq!(told["kvLabels"], json!({ "env": "prod" }));
        assert_eq!(told["schemaBlocks"], json!([block(&one), block(&two)]));
        assert_eq!(told["resultSchemaRef"], "size@1");
        assert_eq!(
            (&told["scope"], &told["channelId"]),
            (&json!("board"), &Value::Null)
        );
        let task = id_in(&told["id"]);

        let change = json!({ "kvLabels": { "env": null, "team": "a" }, "resultSchemaRef": null });
        let now = d.changes(&d.ann, task, change).await;
        assert_eq!(now.0, 200, "{}", now.1);
        assert_eq!(now.1["kvLabels"], json!({ "team": "a" }));
        assert_eq!(now.1["resultSchemaRef"], Value::Null);
        // What was written before goes with the words.
        let three = json!({ "size": 3 });
        let change = json!({ "description": written("size@1", &three) });
        let now = d.changes(&d.ann, task, change).await.1;
        assert_eq!(now["schemaBlocks"], json!([block(&one), block(&three)]));
        let now = d
            .changes(&d.ann, task, json!({ "schemaBlocks": [] }))
            .await
            .1;
        assert_eq!(now["schemaBlocks"], json!([]));

        for (new, status) in [
            (json!({ "kvLabels": { "paperclip.x": "1" } }), 400),
            (json!({ "resultSchemaRef": "nothing@1" }), 422),
            (json!({ "schemaBlocks": [block(&json!({}))] }), 422),
            (
                json!({ "description": written("size@1", &json!({ "size": "x" })) }),
                422,
            ),
            (json!({ "description": written("size", &one) }), 422),
            (json!({ "scope": "everywhere" }), 422),
        ] {
            let told = d.changes(&d.ann, task, new.clone()).await;
            assert_eq!(told.0, status, "{new}: {}", told.1);
            let mut new = new;
            new["title"] = json!("Two");
            let told = d.files(&d.ann, new.clone()).await;
            assert_eq!(told.0, status, "{new}: {}", told.1);
        }
    }

    #[tokio::test]
    async fn a_task_of_the_board_goes_into_a_channel_and_out() {
        let d = Desk::new().await;
        let new = json!({ "title": "One", "status": "todo", "channel": "#Team/A" });
        let task = d.task(new).await;
        let told = d
            .changes(&d.ann, task, json!({ "priority": "high" }))
            .await
            .1;
        assert_eq!(
            (&told["channelPath"], &told["scope"]),
            (&json!("team/a"), &json!("channel"))
        );
        // It is not among all others, but there for who asks for its channel.
        let titles = async |query: &str| {
            let at = d.at(&format!("issues{query}"));
            let told = asks(&d.w, Some(&d.ann), ("GET", &at), json!({})).await;
            let all = told.1.as_array().unwrap().clone();
            let title = |one: &Value| one["title"].as_str().unwrap().to_owned();
            all.iter().map(title).collect::<Vec<_>>()
        };
        assert!(titles("").await.is_empty());
        for query in ["?channel=team/a", "?channel=team/*&status=todo"] {
            assert_eq!(titles(query).await, ["One"], "{query}");
        }
        let told = d.changes(&d.ann, task, json!({ "channel": null })).await.1;
        assert_eq!(
            (&told["channelPath"], &told["scope"]),
            (&Value::Null, &json!("board"))
        );
        let into = json!({ "channel": "team/b", "scope": "board" });
        let told = d.changes(&d.ann, task, into).await.1;
        assert_eq!(
            (&told["channelPath"], &told["scope"]),
            (&json!("team/b"), &json!("board"))
        );
        let id = told["channelId"].as_str().unwrap().to_owned();

        d.task(json!({ "title": "Two", "kvLabels": { "env": "prod" } }))
            .await;
        for (query, titles) in [
            ("channel=team/b".to_owned(), vec!["One"]),
            ("channel=team/*".to_owned(), vec!["One"]),
            ("channel=team/a".to_owned(), vec![]),
            ("channel=nowhere".to_owned(), vec![]),
            (format!("channel={id}"), vec!["One"]),
            ("kvLabel=env%3Dprod".to_owned(), vec!["Two"]),
            ("kvLabel=env%3Dtest".to_owned(), vec![]),
        ] {
            let at = d.at(&format!("issues?{query}"));
            let told = asks(&d.w, Some(&d.ann), ("GET", &at), json!({})).await;
            let all = told.1.as_array().unwrap();
            let all: Vec<&str> = all
                .iter()
                .map(|one| one["title"].as_str().unwrap())
                .collect();
            assert_eq!(all, titles, "{query}");
        }
        for query in ["channel=", "kvLabel="] {
            let at = d.at(&format!("issues?{query}"));
            let told = asks(&d.w, Some(&d.ann), ("GET", &at), json!({})).await;
            assert_eq!(told.0, 400, "{query}: {}", told.1);
        }

        let close = "UPDATE channels SET visibility = 'private' WHERE path = 'team/b'";
        d.w.run(close, &[]).await;
        for to in [Value::Null, json!("team/a")] {
            let told = d.changes(&d.ann, task, json!({ "channel": to })).await;
            assert_eq!(told.0, 409, "{}", told.1);
        }
        // An agent has its task shown to no more people than before.
        let mine = json!({ "title": "Mine", "assigneeAgentId": d.agent, "channel": "team/a" });
        let mine = d.task(mine).await;
        for change in [json!({ "channel": null }), json!({ "scope": "board" })] {
            assert_eq!(d.changes(&d.tool, mine, change).await.0, 403);
        }
    }

    #[tokio::test]
    async fn a_comment_of_the_board_has_data() {
        let d = Desk::new().await;
        let task = d.task(json!({ "title": "One" })).await;
        let (one, two) = (json!({ "size": 1 }), json!({ "size": 2 }));
        let both = json!({ "body": written("size@1", &one), "schemaBlocks": [block(&two)] });
        let said = d.says(&d.ann, task, both).await;
        assert_eq!(said.0, 201, "{}", said.1);
        assert_eq!(said.1["schemaBlocks"], json!([block(&two), block(&one)]));
        let labelled = json!({
            "body": written("size@1", &one),
            "kvLabels": { "kind": "note" },
        });
        let said = d.says(&d.ann, task, labelled).await;
        assert_eq!(said.0, 201, "{}", said.1);
        assert_eq!(said.1["kvLabels"], json!({ "kind": "note" }));
        assert_eq!(said.1["schemaBlocks"], json!([block(&one)]));
        let change = json!({
            "priority": "high",
            "comment": "Look",
            "commentKvLabels": { "kind": "note" },
            "commentSchemaBlocks": [block(&one)],
        });
        let told = d.changes(&d.ann, task, change).await;
        assert_eq!(told.0, 200, "{}", told.1);
        let said = &told.1["comment"];
        assert_eq!(said["kvLabels"], json!({ "kind": "note" }));
        assert_eq!(said["schemaBlocks"], json!([block(&one)]));
        for (body, status) in [
            (json!({ "body": written("size@1", &json!({})) }), 422),
            (json!({ "body": "x", "schemaBlocks": [{}] }), 400),
        ] {
            let told = d.says(&d.ann, task, body).await;
            assert_eq!(told.0, status, "{}", told.1);
        }
        let alone = json!({ "priority": "low", "commentKvLabels": { "a": "b" } });
        assert_eq!(d.changes(&d.ann, task, alone).await.0, 400);

        // What an agent without trust said is hidden with its data.
        let mark = r#"{"preset":"low_trust_review","disposition":"quarantined"}"#;
        d.w.run("UPDATE issue_comments SET source_trust = ?", &[mark])
            .await;
        let at = format!("/api/issues/{task}/comments");
        let told = asks(&d.w, Some(&d.tool), ("GET", &at), json!({})).await;
        assert_eq!(told.0, 200, "{}", told.1);
        assert!(!told.1.to_string().contains("size"), "{}", told.1);
    }

    #[tokio::test]
    async fn an_agent_ends_a_task_only_with_its_result() {
        let d = Desk::new().await;
        let right = json!({ "size": 1 });
        let task = async || {
            let new = json!({
                "title": "One",
                "status": "todo",
                "assigneeAgentId": d.agent,
                "resultSchemaRef": "size@1",
                // To show how it is to be.
                "description": written("size@1", &json!({ "size": 0 })),
            });
            d.task(new).await
        };
        let done = json!({ "status": "done" });
        let first = task().await;
        let refused = d.changes(&d.tool, first, done.clone()).await;
        assert_eq!(refused.0, 422, "{}", refused.1);
        assert_eq!(refused.1["code"], "result_schema_validation_failed");
        for free in [json!(null), json!("finding@1")] {
            let told = d
                .changes(&d.tool, first, json!({ "resultSchemaRef": free }))
                .await;
            assert_eq!(told.0, 403, "{}", told.1);
        }
        // Said by somebody who is not trusted it does not count,
        let said = d.says(&d.ann, first, json!({ "body": written("size@1", &right) }));
        assert_eq!(said.await.0, 201);
        let mark = r#"{"preset":"low_trust_review","disposition":"quarantined"}"#;
        let mark_all = "UPDATE issue_comments SET source_trust = ?";
        d.w.run(mark_all, &[mark]).await;
        assert_eq!(d.changes(&d.tool, first, done.clone()).await.0, 422);
        // nor what was written without being looked at and is wrong,
        let wrong = written("size@1", &json!({ "size": "x" }));
        let put = "UPDATE issue_comments SET source_trust = NULL, schema_blocks = '[]', body = ?";
        d.w.run(put, &[&wrong]).await;
        let refused = d.changes(&d.tool, first, done.clone()).await;
        assert_eq!(refused.0, 422, "{}", refused.1);
        assert!(
            refused.1.to_string().contains("expected type"),
            "{}",
            refused.1
        );
        // but it does when it is right.
        d.w.run(put, &[&written("size@1", &right)]).await;
        let ended = d.changes(&d.tool, first, done.clone()).await;
        assert_eq!(ended.0, 200, "{}", ended.1);

        for with in [
            json!({ "comment": written("size@1", &right) }),
            json!({ "comment": "Done", "commentSchemaBlocks": [block(&right)] }),
            json!({ "schemaBlocks": [block(&right)] }),
        ] {
            let mut change = with;
            change["status"] = json!("done");
            let ended = d.changes(&d.tool, task().await, change.clone()).await;
            assert_eq!(ended.0, 200, "{change}: {}", ended.1);
        }
        // A person ends it as they like.
        assert_eq!(d.changes(&d.ann, task().await, done).await.0, 200);
    }

    #[tokio::test]
    async fn a_task_has_the_labels_of_its_company() {
        let d = Desk::new().await;
        let store = &d.w.state.store;
        let mut ids = Vec::new();
        for name in ["Bug", "Art"] {
            let label = store.create_label(d.w.company, name, "#112233").await;
            ids.push(label.unwrap()["id"].as_str().unwrap().to_owned());
        }
        let (bug, art) = (&ids[0], &ids[1]);
        let new = json!({ "title": "One", "status": "blocked", "labelIds": [bug, bug, art] });
        let made = d.files(&d.ann, new).await;
        assert_eq!(made.0, 201, "{}", made.1);
        // By their names.
        assert_eq!(made.1["labelIds"], json!([art, bug]));
        assert_eq!(made.1["labels"][0]["name"], "Art");
        assert_eq!(made.1["labels"][1]["color"], "#112233");
        let task = id_in(&made.1["id"]);
        let plain = d.task(json!({ "title": "Two", "status": "blocked" })).await;

        // What says nothing of them leaves them.
        let now = d.changes(&d.ann, task, json!({ "title": "Uno" })).await.1;
        assert_eq!(now["labelIds"], json!([art, bug]));
        let now = d.changes(&d.ann, task, json!({ "labelIds": [bug] })).await;
        assert_eq!((now.0, &now.1["labelIds"]), (200, &json!([bug])));
        let told: String = sqlx::query_scalar(
            "SELECT details FROM activity_log WHERE action = 'issue.updated' \
             AND details LIKE '%labelIds%'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        let told: Value = serde_json::from_str(&told).unwrap();
        assert_eq!(told["changes"]["labelIds"]["to"], json!([bug]));

        // What is only in a channel is not shown for a label alone.
        let post = json!({ "title": "Post", "channel": "team/a", "labelIds": [bug] });
        d.task(post).await;
        let at = d.at(&format!("issues?labelId={bug}&channel=team/a"));
        let all = asks(&d.w, Some(&d.ann), ("GET", &at), json!({})).await.1;
        assert_eq!(all[0]["title"], "Post", "{all}");

        // One that somebody has to look at.
        let kind = "UPDATE issues SET origin_kind = 'stranded_issue_recovery' WHERE id = ?";
        d.w.run(kind, &[&task.to_string()]).await;
        for (label, titles, count) in [(bug, vec!["Uno"], 1), (art, vec![], 0)] {
            let at = d.at(&format!("issues?labelId={label}"));
            let all = asks(&d.w, Some(&d.ann), ("GET", &at), json!({})).await.1;
            let all = all.as_array().unwrap().iter();
            let all: Vec<&str> = all.map(|one| one["title"].as_str().unwrap()).collect();
            assert_eq!(all, titles);
            let at = d.at(&format!("issues/count?attention=blocked&labelId={label}"));
            let told = asks(&d.w, Some(&d.ann), ("GET", &at), json!({})).await;
            assert_eq!(told.1["count"], count, "{}", told.1);
        }

        let other = store.create_company("Other", "OTH").await.unwrap().id;
        let theirs = store.create_label(other, "Bug", "#112233").await.unwrap();
        for wrong in [theirs["id"].clone(), json!(Uuid::new_v4())] {
            let change = json!({ "labelIds": [bug, wrong] });
            assert_eq!(d.changes(&d.ann, plain, change).await.0, 422);
            let new = json!({ "title": "Three", "labelIds": [wrong] });
            assert_eq!(d.files(&d.ann, new).await.0, 422);
        }
        let now = d.changes(&d.ann, task, json!({ "labelIds": [] })).await.1;
        assert_eq!((&now["labelIds"], &now["labels"]), (&json!([]), &json!([])));
    }
}
