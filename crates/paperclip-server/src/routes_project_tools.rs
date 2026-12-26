//! What agents can do about projects and new tasks as tools of their program
//! (P112; TS `routes/project-tools.ts`, `services/project-tools.ts`). Each is
//! the request of the same name, made as the run, with its rights and rules.
//! Plan: `docs/plans/parity/p112-project-tools.md`.

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use paperclip_db::chat_slack_reading::RunOnTask;
use paperclip_db::new_projects::MAKES_THINGS;
use paperclip_domain::{HeartbeatRun, HeartbeatRunStatus, Issue};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_core::{create_project, list_projects};
use crate::routes_issues::{create_issue, put_issue_title};
use crate::routes_project_repositories::list_repositories;
use crate::services::slack_api::Slack;
use crate::services::{slack_reading, slack_writing};

const PROTOCOL: &str = "2025-03-26";
const LONGEST_KEY: usize = 150;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/mcp/project-tools", post(serve))
}

/// The task that a run works on, and how.
struct Work {
    task: Issue,
    mode: String,
    agent: Uuid,
    run: Uuid,
}

impl Work {
    fn of(&self) -> RunOnTask {
        RunOnTask {
            company: self.task.company_id,
            run: self.run,
            agent: self.agent,
            task: self.task.id,
        }
    }
}

/// The run that asks, if it is one and still works.
pub(crate) async fn run_at_work(
    state: &AppState,
    actor: &Actor,
) -> Result<Option<HeartbeatRun>, ApiError> {
    let Actor::Agent {
        agent_id,
        company_id,
        run_id: Some(run),
        ..
    } = actor
    else {
        return Ok(None);
    };
    let run = state.store.get_run(*run).await?;
    let is_theirs = run.agent_id == *agent_id && run.company_id == *company_id;
    let works = is_theirs && run.status == HeartbeatRunStatus::Running;
    Ok(works.then_some(run))
}

async fn work_of(state: &AppState, actor: &Actor) -> Result<Work, ApiError> {
    let run = run_at_work(state, actor).await?;
    let run = run.ok_or_else(|| {
        ApiError::forbidden("Project tools require an authenticated agent run".to_owned())
    })?;
    let task = run
        .issue_id
        .ok_or_else(|| ApiError::forbidden("Project tools require a task-bound run".to_owned()))?;
    let mode = state.store.task_work_mode(task).await?;
    Ok(Work {
        task: state.store.get_issue(task).await?,
        mode: mode.unwrap_or_else(|| "standard".to_owned()),
        agent: run.agent_id,
        run: run.id,
    })
}

/// Refuse a project to a run that is only to answer or to plan. The task that it
/// works on, if any.
pub(crate) async fn may_make_projects(
    state: &AppState,
    actor: &Actor,
) -> Result<Option<Uuid>, ApiError> {
    let (Some(run), Some(company)) = (actor.run_id(), actor.company_id()) else {
        return Ok(None);
    };
    let Some(task) = state.store.task_of_run(company, run).await? else {
        return Ok(None);
    };
    let mode = state.store.task_work_mode(task).await?;
    if mode.is_some_and(|mode| !MAKES_THINGS.contains(&mode.as_str())) {
        return Err(only_talks());
    }
    Ok(Some(task))
}

pub(crate) fn only_talks() -> ApiError {
    ApiError::forbidden("Project creation is unavailable in Ask or Plan mode")
}

fn tool(name: &str, what: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": what,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        },
    })
}

/// The tools that a run has in this mode.
fn tools(mode: &str) -> Vec<Value> {
    let words = |what: &str, longest: usize| json!({ "type": "string", "minLength": 1, "maxLength": longest, "description": what });
    let maybe = |what: &str| json!({ "type": ["string", "null"], "description": what });
    let mut all = vec![
        tool(
            "list_projects",
            "List company project summaries (IDs, names, status, and up to 1,000 characters of \
             description). Returns up to 50 projects and nextCursor; continue with cursor until it \
             is null. Read a project's API resource for full details.",
            json!({
                "limit": {
                    "type": "integer", "minimum": 1, "maximum": 50,
                    "description": "Page size (default 50).",
                },
                "cursor": words("The nextCursor returned by the previous page.", 36),
            }),
            &[],
        ),
        tool(
            "list_project_repositories",
            "List authorized repositories with their names and addresses. Consider appropriate \
             repositories before creating a project; never invent addresses.",
            json!({}),
            &[],
        ),
        tool(
            "set_task_title",
            "Set a concise, descriptive title for the active task. When its titleNeedsGeneration \
             is true, call this early with onlyIfProvisional: true to replace the initial prompt \
             slice without overwriting a user's title. Use false only for an intentional rename. \
             This changes no task status, ownership, or description.",
            json!({
                "idempotencyKey": words("Reuse this key on retries.", 240),
                "title": words("Short title describing the requested outcome.", 240),
                "onlyIfProvisional": {
                    "type": "boolean",
                    "description": "True for automatic initial naming; preserves any title already \
                                    chosen by a user or agent.",
                },
            }),
            &["idempotencyKey", "title", "onlyIfProvisional"],
        ),
    ];
    if !MAKES_THINGS.contains(&mode) {
        return all;
    }
    all.push(tool(
        "create_project",
        "Create a project after considering existing projects and available repositories. \
         repositoryUrls accepts multiple existing HTTPS GitHub repositories; this registers them \
         with the project and creates none on GitHub. Non-code projects may omit repositories. \
         Reuse the idempotency key on retries.",
        json!({
            "idempotencyKey": words("Caller-stable retry key.", 240),
            "name": words("Project name.", 500),
            "description": maybe("Project outcome and context."),
            "repositoryUrls": {
                "type": "array", "maxItems": 100, "uniqueItems": true,
                "items": { "type": "string", "maxLength": 2000 },
                "description": "Existing HTTPS GitHub repository URLs.",
            },
            "status": { "enum": ["backlog", "planned", "in_progress", "completed", "cancelled"] },
            "visibility": { "enum": ["open", "private"] },
            "goalId": maybe("Goal ID."),
            "leadAgentId": maybe("Lead agent ID."),
        }),
        &["idempotencyKey", "name"],
    ));
    all.push(tool(
        "create_task",
        "Create a task. When the user names an existing teammate or project, resolve their IDs \
         first (list_projects, or GET /api/companies/{companyId}/agents) and set assigneeActorId \
         or projectId in this creation call. A todo task can start its assignee immediately; \
         creating it for yourself and reassigning later can start the wrong agent. Persist \
         initialPlan before execution. Use backlog to save or plan without starting work; backlog \
         tasks never wake an agent. Omitted status means todo, subject to blockers. Include \
         required inputs and constraints in self-contained task instructions.",
        json!({
            "idempotencyKey": words("Caller-stable retry key.", LONGEST_KEY),
            "title": words("Task title.", 500),
            "description": maybe("Task description."),
            "projectId": maybe(
                "Project ID from list_projects. Set the requested project in this creation call.",
            ),
            "initialPlan": maybe(
                "Remaining execution steps to persist as the task plan. Exclude completed \
                 planning, approval, and handoff steps; cite the source plan revision and \
                 approval. A copied plan is not a new approval gate.",
            ),
            "assigneeActorId": maybe(
                "Existing company agent ID. Omit or use null to assign yourself. Mutually \
                 exclusive with assigneeUserId.",
            ),
            "assigneeUserId": maybe(
                "Company person ID. Mutually exclusive with assigneeActorId.",
            ),
            "parentTaskId": maybe(
                "Place it below this task. Omitted, it is below the task you work on, or on its \
                 own when that is a conversation.",
            ),
            "status": {
                "enum": ["backlog", "todo"],
                "description": "Use backlog to save work without execution. Defaults to todo \
                                (blocked when it waits for other tasks).",
            },
            "priority": { "enum": ["critical", "high", "medium", "low"] },
            "blockedByTaskIds": {
                "type": "array", "maxItems": 200, "uniqueItems": true,
                "items": { "type": "string", "minLength": 1 },
                "description": "Tasks that it waits for.",
            },
            "kvLabels": {
                "type": "array", "maxItems": 64,
                "description": "Optional key-value metadata attached to the created task.",
                "items": {
                    "type": "object",
                    "properties": {
                        "key": {
                            "type": "string", "minLength": 1, "maxLength": 64,
                            "pattern": "^[a-z0-9][a-z0-9_.-]{0,63}$",
                        },
                        "value": words("", 256),
                    },
                    "required": ["key", "value"],
                    "additionalProperties": false,
                },
            },
            "resultSchemaRef": maybe(
                "Required completion schema reference (<name>@<version>).",
            ),
            "channel": maybe("Channel path (for example 'build/auth') or channel UUID."),
        }),
        &["idempotencyKey", "title"],
    ));
    all
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageArgs {
    limit: Option<u32>,
    cursor: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectArgs {
    idempotency_key: String,
    name: String,
    description: Option<String>,
    repository_urls: Option<Vec<String>>,
    status: Option<String>,
    visibility: Option<String>,
    goal_id: Option<String>,
    lead_agent_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LabelArg {
    key: String,
    value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskArgs {
    idempotency_key: String,
    title: String,
    description: Option<String>,
    project_id: Option<String>,
    initial_plan: Option<String>,
    assignee_actor_id: Option<String>,
    assignee_user_id: Option<String>,
    parent_task_id: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    blocked_by_task_ids: Option<Vec<String>>,
    kv_labels: Option<Vec<LabelArg>>,
    result_schema_ref: Option<String>,
    channel: Option<String>,
}

/// Programs send empty words for what they leave out.
fn some(said: Option<String>) -> Option<String> {
    said.filter(|said| !said.trim().is_empty())
}

/// What a request for a new task says for these arguments.
fn new_task(work: &Work, args: TaskArgs) -> Result<Value, ApiError> {
    let key = args.idempotency_key.trim();
    if !(1..=LONGEST_KEY).contains(&key.chars().count()) {
        return Err(ApiError::validation(format!(
            "idempotencyKey must have 1 to {LONGEST_KEY} characters"
        )));
    }
    let person = some(args.assignee_user_id);
    let agent = some(args.assignee_actor_id);
    let agent = agent.or_else(|| person.is_none().then(|| work.agent.to_string()));
    let is_talk = work.task.conversation_agent_id.is_some();
    let parent = some(args.parent_task_id);
    let parent = parent.or_else(|| (!is_talk).then(|| work.task.id.to_string()));
    let after = args.blocked_by_task_ids.unwrap_or_default();
    let status = match args.status.as_deref() {
        Some("backlog") => "backlog",
        None | Some("todo") if after.is_empty() => "todo",
        None | Some("todo") => "blocked",
        Some(_) => return Err(ApiError::validation("status must be backlog or todo")),
    };
    let mut labels = BTreeMap::new();
    for LabelArg { key, value } in args.kv_labels.unwrap_or_default() {
        if labels.insert(key, value).is_some() {
            return Err(ApiError::validation("kvLabels has a key twice"));
        }
    }
    let mut body = json!({
        "title": args.title,
        "description": args.description,
        "priority": args.priority,
        "projectId": some(args.project_id),
        "initialPlan": some(args.initial_plan),
        "assigneeAgentId": agent,
        "assigneeUserId": person,
        "parentId": parent,
        "status": status,
        "blockedByIssueIds": after,
        "resultSchemaRef": some(args.result_schema_ref),
        "channel": some(args.channel),
        "idempotencyKey": format!("chat-handoff:{}:{key}", work.task.id),
    });
    if !labels.is_empty() {
        body["kvLabels"] = json!(labels);
    }
    Ok(body)
}

async fn answer_of(response: Response) -> Result<Value, ApiError> {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    let body = body.map_err(|err| ApiError::internal(err.to_string()))?;
    serde_json::from_slice(&body).map_err(|err| ApiError::internal(err.to_string()))
}

async fn call(
    state: &AppState,
    actor: &Actor,
    work: &Work,
    (name, args): (&str, Value),
) -> Result<Value, ApiError> {
    let company = work.task.company_id;
    let (to, by) = (State(state.clone()), actor.clone());
    let at = Path(company.to_string());
    match name {
        "list_projects" => {
            let args: PageArgs = parsed(args)?;
            let mut query = HashMap::from([("view".to_owned(), "summary".to_owned())]);
            let limit = args.limit.map(|limit| ("limit", limit.to_string()));
            let after = args.cursor.map(|after| ("cursor", after.to_string()));
            for (name, value) in limit.into_iter().chain(after) {
                query.insert(name.to_owned(), value);
            }
            let (_, Json(mut told)) = list_projects(to, by, at, Query(query)).await?;
            // Known by its page, a project can be linked in an answer.
            let prefix = state.store.get_company(company).await?.issue_prefix;
            for project in told["projects"].as_array_mut().into_iter().flatten() {
                let id = project["id"].as_str().unwrap_or_default();
                project["href"] = json!(format!("/{prefix}/projects/{id}"));
            }
            Ok(told)
        }
        "list_project_repositories" => {
            let NoArgs {} = parsed(args)?;
            let Json(told) = list_repositories(to, by, at).await?;
            serde_json::to_value(told).map_err(|err| ApiError::internal(err.to_string()))
        }
        "set_task_title" => {
            // Left out, it would write over a title that a person chose.
            if !args["onlyIfProvisional"].is_boolean() {
                return Err(ApiError::validation(
                    "onlyIfProvisional must be true or false",
                ));
            }
            let task = Path(work.task.id.to_string());
            answer_of(put_issue_title(to, by, task, Json(parsed(args)?)).await?).await
        }
        "create_project" => {
            let args: ProjectArgs = parsed(args)?;
            let mut body = json!({
                "idempotencyKey": args.idempotency_key,
                "name": args.name,
                "description": args.description,
                "status": args.status,
                "goalId": some(args.goal_id),
                "leadAgentId": some(args.lead_agent_id),
                "repositoryUrls": args.repository_urls.unwrap_or_default(),
            });
            if let Some(visibility) = args.visibility {
                body["visibility"] = json!(visibility);
            }
            let (_, Json(told)) = create_project(to, by, at, Json(body)).await?;
            Ok(told)
        }
        "create_task" => {
            let body = parsed(new_task(work, parsed(args)?)?)?;
            answer_of(create_issue(to, by, at, Json(body)).await?).await
        }
        _ => Err(ApiError::forbidden("Tool is unavailable in this mode")),
    }
}

async fn serve(
    State(state): State<AppState>,
    actor: Actor,
    Json(message): Json<Value>,
) -> Result<Response, ApiError> {
    let work = work_of(&state, &actor).await?;
    let method = message["method"].as_str().unwrap_or_default();
    let id = &message["id"];
    if method.starts_with("notifications/") {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let result = match method {
        "initialize" => {
            let mut told = json!({
                "protocolVersion": PROTOCOL,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "paperclip-project-tools", "version": "1" },
            });
            if slack_reading::has_tools(&state, work.of()).await? {
                let mut guidance = slack_reading::GUIDANCE.to_owned();
                if work.mode == "standard" {
                    guidance.push_str(slack_writing::GUIDANCE);
                }
                told["instructions"] = json!(guidance);
            }
            told
        }
        "ping" => json!({}),
        "tools/list" => {
            let mut all = tools(&work.mode);
            if slack_reading::has_tools(&state, work.of()).await? {
                all.extend(slack_reading::tools(&work.mode));
            }
            json!({ "tools": all })
        }
        "tools/call" => {
            let params = &message["params"];
            let name = params["name"].as_str().unwrap_or_default();
            let args = match &params["arguments"] {
                Value::Null => json!({}),
                args => args.clone(),
            };
            let is_there = tools(&work.mode).iter().any(|tool| tool["name"] == name);
            let slack = Slack::default();
            let told = match is_there {
                _ if name.starts_with("slack_") => {
                    slack_reading::use_tool(&state, work.of(), (name, args), &slack).await
                }
                true => call(&state, &actor, &work, (name, args)).await,
                false => Err(ApiError::forbidden("Tool is unavailable in this mode")),
            };
            match told {
                Ok(told) => json!({
                    "content": [{ "type": "text", "text": told.to_string() }],
                    "structuredContent": told,
                }),
                Err(err) => {
                    let told = answer_of(err.into_response()).await?;
                    let why = told["error"].as_str().unwrap_or("Project tool failed");
                    json!({ "isError": true, "content": [{ "type": "text", "text": why }] })
                }
            }
        }
        _ => {
            let error = json!({ "code": -32601, "message": "Method not found" });
            let told = json!({ "jsonrpc": "2.0", "id": id, "error": error });
            return Ok(Json(told).into_response());
        }
    };
    Ok(Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    impl World {
        async fn sends(&self, by: &Actor, method: &str, params: Value) -> Result<Value, ApiError> {
            let message = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
            let told = serve(State(self.state.clone()), by.clone(), Json(message)).await?;
            answer_of(told).await
        }

        /// What a tool answers, or why not.
        async fn uses(&self, by: &Actor, name: &str, args: Value) -> Result<Value, String> {
            let params = json!({ "name": name, "arguments": args });
            let told = self.sends(by, "tools/call", params).await.unwrap();
            let result = &told["result"];
            match result["isError"] == true {
                true => Err(result["content"][0]["text"].as_str().unwrap().to_owned()),
                false => Ok(result["structuredContent"].clone()),
            }
        }

        async fn tool_names(&self, by: &Actor) -> Vec<String> {
            let told = self.sends(by, "tools/list", json!({})).await.unwrap();
            let tools = told["result"]["tools"].as_array().unwrap().iter();
            let name = |tool: &Value| tool["name"].as_str().unwrap().to_owned();
            tools.map(name).collect()
        }
    }

    #[tokio::test]
    async fn only_a_run_at_work_has_the_tools_of_its_mode() {
        let w = World::new().await;
        let given = json!({ "title": "One", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        for by in [&w.ann, &w.agent_in(None)] {
            let told = w.sends(by, "tools/list", json!({})).await;
            assert_eq!(status_of(told), 403);
        }
        let by = w.works_for_ann(task).await;
        let told = w.sends(&by, "initialize", json!({})).await.unwrap();
        assert_eq!(told["id"], 7);
        assert_eq!(told["result"]["protocolVersion"], PROTOCOL);
        assert_eq!(w.tool_names(&by).await.len(), 5);
        let told = w.sends(&by, "prompts/list", json!({})).await.unwrap();
        assert_eq!(told["error"]["code"], -32601);

        w.run("UPDATE issues SET work_mode = 'planning'", &[]).await;
        assert_eq!(
            w.tool_names(&by).await,
            [
                "list_projects",
                "list_project_repositories",
                "set_task_title"
            ]
        );
        let new = json!({ "idempotencyKey": "k", "name": "Boat" });
        let told = w.uses(&by, "create_project", new.clone()).await;
        assert_eq!(told.unwrap_err(), "Tool is unavailable in this mode");
        // Nor past the tools.
        let at = Path(w.company.to_string());
        let told = create_project(State(w.state.clone()), by.clone(), at, Json(new)).await;
        assert_eq!(status_of(told), 403);
        w.end_runs().await;
        let told = w.sends(&by, "tools/list", json!({})).await;
        assert_eq!(status_of(told), 403);
    }

    #[tokio::test]
    async fn a_task_is_made_below_the_one_that_is_worked_on() {
        let w = World::new().await;
        let given = json!({ "title": "One", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let by = w.works_for_ann(task).await;
        let new = json!({
            "idempotencyKey": "k", "title": "Part", "initialPlan": "Go", "status": "backlog",
            "kvLabels": [{ "key": "step", "value": "1" }],
        });
        let made = w.uses(&by, "create_task", new.clone()).await.unwrap();
        assert_eq!(made["parentId"], json!(task));
        assert_eq!(made["assigneeAgentId"], json!(w.writer));
        assert_eq!(made["status"], "backlog");
        assert_eq!(made["kvLabels"]["step"], "1");
        let again = w.uses(&by, "create_task", new).await.unwrap();
        assert_eq!(again["id"], made["id"]);
        let part = id_in(&made["id"]);
        let plan = w.state.store.get_issue_document_by_key(part, "plan").await;
        assert_eq!(plan.unwrap().unwrap()["body"], "Go");

        let new = json!({ "idempotencyKey": "l", "title": "Then", "blockedByTaskIds": [part] });
        let then = w.uses(&by, "create_task", new).await.unwrap();
        assert_eq!(then["status"], "blocked");
        for wrong in [
            json!({ "title": "X" }),
            json!({ "idempotencyKey": "m", "title": "X", "requiredQualityReview": {} }),
            json!({ "idempotencyKey": "m", "title": "X", "status": "done" }),
            json!({ "idempotencyKey": "m", "title": "X", "kvLabels": [
                { "key": "a", "value": "1" }, { "key": "a", "value": "2" },
            ] }),
        ] {
            let told = w.uses(&by, "create_task", wrong.clone()).await;
            assert!(told.is_err(), "{wrong}");
        }
        let title = json!({ "idempotencyKey": "t", "title": "Two" });
        let told = w.uses(&by, "set_task_title", title).await;
        assert!(told.unwrap_err().contains("onlyIfProvisional"));
        let title = json!({ "idempotencyKey": "t", "title": "Two", "onlyIfProvisional": false });
        let told = w.uses(&by, "set_task_title", title).await.unwrap();
        assert_eq!(
            (&told["title"], &told["changed"]),
            (&json!("Two"), &json!(true))
        );
    }

    #[tokio::test]
    async fn a_project_is_made_once_and_found_again() {
        let w = World::new().await;
        let given = json!({ "title": "One", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let by = w.works_for_ann(task).await;
        let long = "x".repeat(1_001);
        let new = json!({
            "idempotencyKey": "k", "name": "Boat", "description": long, "status": "planned",
        });
        let made = w.uses(&by, "create_project", new.clone()).await.unwrap();
        assert_eq!(made["status"], "planned");
        let asked = new.clone();
        let again = w.uses(&by, "create_project", new).await.unwrap();
        assert_eq!(again["id"], made["id"]);
        let other = json!({ "idempotencyKey": "k", "name": "Ship" });
        assert!(w.uses(&by, "create_project", other).await.is_err());

        let mut found = Vec::new();
        let mut args = json!({ "limit": 1 });
        loop {
            let page = w.uses(&by, "list_projects", args.clone()).await.unwrap();
            found.extend(page["projects"].as_array().unwrap().iter().cloned());
            if page["nextCursor"].is_null() {
                break;
            }
            args["cursor"] = page["nextCursor"].clone();
        }
        assert_eq!(found.len(), 2, "{found:?}");
        let boat = found.iter().find(|one| one["name"] == "Boat").unwrap();
        assert_eq!(boat["descriptionTruncated"], true);
        assert_eq!(boat["description"].as_str().unwrap().len(), 1_000);
        let page = format!("/projects/{}", made["id"].as_str().unwrap());
        assert!(boat["href"].as_str().unwrap().ends_with(&page));

        w.run("UPDATE projects SET visibility = 'private'", &[])
            .await;
        let none = w.uses(&by, "list_projects", json!({})).await.unwrap();
        assert_eq!(none["projects"], json!([]));
        let again = w.uses(&by, "create_project", asked).await;
        assert!(again.is_err(), "{again:?}");
    }
}
