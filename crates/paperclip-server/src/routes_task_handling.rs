//! What programs do with tasks besides working on them (P59; TS
//! `services/headless-task-workflows.ts`, `headless-task-dependencies.ts`):
//! give them to agents, cancel and reopen them, and have them wait for others.
//! Handing off is with the claims, as it ends one.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::board_events::{EventActor, LabelChange, ProgramComment, event_cursor};
use paperclip_db::program_changes::ProgramChange;
use paperclip_db::task_claims::{ClaimEnd, Expected, Moving, NewDemand, WorkOn};
use paperclip_domain::{Issue, IssuePriority, IssueStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::{parsed, said};
use crate::routes_issues::{
    CommentBody, ReadyComment, change_task, file_comment, load_issue_by_ref, program_task,
    ready_comment, refuse_to_block, require_trust_of,
};
use crate::routes_program_channels::{agent_meant, project_meant};
use crate::routes_program_posts::{event_actor, filed_view, wrong};
use crate::routes_task_claims::{
    Ending, claim_refused, filled, label_change, lost, may_move, may_work_on, other_demand, proof,
    task_paused,
};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::{issue_creator, require_read_scope};
use crate::services::post_schemas::known_schema;
use crate::services::program_labels::MOST_LABELS;
use crate::services::programs::{Caller, Program};
use crate::services::{task_blockers, task_wakes};

/// So many can be added or removed at once.
const MOST_NAMED: usize = 50;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/issues/{id}/assign", post(assign))
        .route("/api/issues/{id}/cancel", post(cancel))
        .route("/api/issues/{id}/reopen", post(reopen))
        .route(
            "/api/issues/{id}/dependencies",
            get(dependencies).post(change_dependencies),
        )
}

/// Somebody who does something to a task.
struct Doing {
    state: AppState,
    caller: Caller,
    program: Program,
    issue: Issue,
    /// Whether nobody had it and it could be begun.
    was_ready: bool,
}

impl Doing {
    async fn begin(
        state: AppState,
        caller: Caller,
        named: &str,
        action: &str,
    ) -> Result<Self, ApiError> {
        let (issue, program) = program_task(&state, &caller, named, action).await?;
        let was_ready = state.store.is_ready_task(issue.id).await?;
        Ok(Self {
            was_ready,
            state,
            caller,
            program,
            issue,
        })
    }

    fn actor(&self) -> &Actor {
        &self.caller.actor
    }

    fn by(&self) -> EventActor {
        event_actor(&self.caller, &self.program)
    }

    async fn work(&self) -> Result<WorkOn, ApiError> {
        let on = self
            .state
            .store
            .work_on(self.issue.company_id, self.issue.id);
        Ok(on.await?)
    }

    /// What they say with it, before anything is done.
    async fn ready(&self, says: Option<String>) -> Result<Option<ReadyComment>, ApiError> {
        let Some(text) = says else { return Ok(None) };
        let program = ProgramComment {
            actor: self.by(),
            ..ProgramComment::default()
        };
        let body = CommentBody::on_claim(text, program, false);
        let ready = ready_comment(&self.state, self.actor(), &self.issue, body).await?;
        Ok(Some(ready))
    }

    /// Tell what was done, and what they say about it.
    async fn tell(&self, kind: &'static str, payload: Value, says: Option<ReadyComment>) {
        let (state, issue) = (&self.state, &self.issue);
        let on = (issue.company_id, issue.id);
        // It is done by then, whatever becomes of telling it.
        let told = state
            .store
            .tell_of_task(on, &self.by(), (kind, payload), self.was_ready)
            .await;
        if let Err(err) = told {
            tracing::error!(%err, issue = %issue.id, kind, "the log does not tell what was done");
        }
        state.log_bell.ring(issue.company_id);
        if let Some(ready) = says {
            let said = async {
                let now = state.store.get_issue(issue.id).await?;
                file_comment(state, self.actor(), &now, ready, false).await
            };
            if let Err(err) = said.await {
                tracing::error!(%err, issue = %issue.id, kind, "what was said with it is lost");
            }
        }
    }

    async fn view(&self) -> Result<Json<Value>, ApiError> {
        let on = (self.issue.company_id, self.issue.id);
        let view = filed_view(&self.state, &self.caller, on.0, on.1).await?;
        Ok(Json(view))
    }
}

fn is_at_work(work: WorkOn, why: &str) -> ApiError {
    let details = json!({ "claimEpoch": work.epoch, "currentEpoch": work.epoch });
    claim_refused("task_claimed", why, details)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AssignBody {
    /// The name or the id of an agent, or null for nobody.
    #[serde(default, deserialize_with = "said")]
    assignee: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    assignee_agent_id: Option<Option<String>>,
    #[serde(default)]
    unassign: bool,
    /// Else a task that was set aside is to be done now.
    #[serde(default)]
    keep_status: bool,
    /// Also when somebody works on it, who loses it.
    #[serde(default)]
    force: bool,
    comment: Option<String>,
}

async fn assign(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let doing = Doing::begin(state, caller, &id, "tasks.assign").await?;
    let body: AssignBody = parsed(body)?;
    let (issue, company) = (&doing.issue, doing.issue.company_id);
    let to_nobody = body.unassign
        || matches!(body.assignee, Some(None))
        || matches!(body.assignee_agent_id, Some(None));
    let agent = match (body.assignee_agent_id.flatten(), body.assignee.flatten()) {
        _ if to_nobody => None,
        (Some(name), _) | (None, Some(name)) => {
            Some(agent_meant(&doing.state, company, name.trim()).await?)
        }
        (None, None) => {
            return Err(wrong(
                "Provide 'assignee', 'assigneeAgentId', or 'unassign: true'",
            ));
        }
    };
    let work = doing.work().await?;
    let is_at_it = work.is_claimed || work.is_running;
    if is_at_it && !body.force {
        return Err(is_at_work(
            work,
            "Task currently has an active lease or execution run; use force to take it away",
        ));
    }
    may_work_on(&doing.state, doing.actor(), issue, false).await?;
    let says = doing.ready(filled(body.comment)).await?;
    // Nobody would be at work on it.
    let is_left = issue.status == IssueStatus::InProgress && (is_at_it || agent.is_none());
    let is_begun = issue.status == IssueStatus::Backlog && agent.is_some() && !body.keep_status;
    let mut change = json!({ "assigneeAgentId": agent, "assigneeUserId": null });
    if is_left || is_begun {
        change["status"] = json!(IssueStatus::Todo);
    }
    let claims = (!body.force).then_some(work.epoch);
    to_the_end(async move {
        change_task(
            &doing.state,
            doing.actor(),
            doing.issue.id,
            change,
            claims,
            None,
        )
        .await?;
        let after = doing.state.store.get_issue(doing.issue.id).await?;
        let payload = json!({ "assigneeAgentId": agent, "status": after.status });
        doing.tell("task.assigned", payload, says).await;
        doing.view().await
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancelBody {
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
    reason: Option<String>,
    #[serde(default)]
    force: bool,
}

async fn cancel(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    let doing = Doing::begin(state, caller, &id, "tasks.cancel").await?;
    let body: CancelBody = parsed(body.map_or_else(|| json!({}), |Json(body)| body))?;
    let proof = proof(&headers, body.claim_token.as_deref(), body.claim_epoch).1;
    let on = (doing.issue.company_id, doing.issue.id);
    let work = doing.work().await?;
    let reason = filled(body.reason);
    let checked = doing.state.store.check_claim(on, &proof).await?;
    if work.is_claimed && checked.is_ok() {
        let ending = Ending {
            by: doing.by(),
            proof,
            end: ClaimEnd::Cancel,
            says: reason,
            issue: doing.issue,
            caller: doing.caller,
        };
        let state = doing.state;
        let (view, _) = to_the_end(async move { ending.save(&state).await }).await?;
        return Ok(Json(view));
    }
    if !body.force {
        if work.is_claimed {
            let why = "Task has an active lease held by another worker; use force to cancel anyway";
            return Err(is_at_work(work, why));
        }
        if work.is_running {
            let why = "Task has an active execution run; use force to cancel anyway";
            return Err(is_at_work(work, why));
        }
        checked.map_err(|claim| lost(&claim))?;
    }
    may_work_on(&doing.state, doing.actor(), &doing.issue, false).await?;
    if doing.issue.status == IssueStatus::Cancelled {
        return doing.view().await;
    }
    let says = doing.ready(reason).await?;
    let claims = (!body.force).then_some(work.epoch);
    to_the_end(async move {
        let change = json!({ "status": IssueStatus::Cancelled });
        change_task(
            &doing.state,
            doing.actor(),
            doing.issue.id,
            change,
            claims,
            None,
        )
        .await?;
        doing.tell("task.cancelled", json!({}), says).await;
        doing.view().await
    })
    .await
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Again {
    #[default]
    Todo,
    Backlog,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReopenBody {
    #[serde(default)]
    status: Again,
    comment: Option<String>,
}

fn not_theirs_to_reopen(code: &str, why: &str) -> ApiError {
    ApiError::detailed(StatusCode::FORBIDDEN, why, code, json!({}))
}

async fn reopen(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    let doing = Doing::begin(state, caller, &id, "tasks.reopen").await?;
    let body: ReopenBody = parsed(body.map_or_else(|| json!({}), |Json(body)| body))?;
    let (issue, store) = (&doing.issue, &doing.state.store);
    let work = doing.work().await?;
    if work.is_claimed || work.is_running {
        let why = "Cannot reopen a task that currently holds an active lease or run";
        return Err(is_at_work(work, why));
    }
    if matches!(doing.actor(), Actor::Agent { .. }) {
        if issue.status == IssueStatus::Cancelled {
            return Err(not_theirs_to_reopen(
                "restore_authority_required",
                "Cancelled tasks can be reopened only by a person",
            ));
        }
        if store.is_untrusted_task(issue.id).await? {
            return Err(not_theirs_to_reopen(
                "untrusted_source_reopen_denied",
                "Agents cannot reopen untrusted or quarantined tasks",
            ));
        }
    }
    let paused = store.active_issue_tree_pause(issue.company_id, issue.id);
    if paused.await?.is_some() {
        return Err(task_paused());
    }
    may_work_on(&doing.state, doing.actor(), issue, false).await?;
    let says = doing.ready(filled(body.comment)).await?;
    let (before, status) = (
        issue.status,
        match body.status {
            Again::Todo => IssueStatus::Todo,
            Again::Backlog => IssueStatus::Backlog,
        },
    );
    to_the_end(async move {
        if before != status {
            let change = json!({ "status": status });
            let claims = Some(work.epoch);
            change_task(
                &doing.state,
                doing.actor(),
                doing.issue.id,
                change,
                claims,
                None,
            )
            .await?;
        }
        let payload = json!({ "previousStatus": before, "status": status });
        doing.tell("task.reopened", payload, says).await;
        doing.view().await
    })
    .await
}

/// Those of these tasks that a program may read, as it sees them there.
async fn shown(doing: &Doing, ids: Vec<Uuid>) -> Result<Vec<Value>, ApiError> {
    let (store, company) = (&doing.state.store, doing.issue.company_id);
    let scope = require_read_scope(doing.actor())?;
    let all: BTreeSet<Uuid> = ids.iter().copied().collect();
    let readable = store.readable_issue_ids(company, &scope, &all).await?;
    let mut views = Vec::new();
    for id in ids.into_iter().filter(|id| readable.contains(id)) {
        let task = store.program_task(company, id).await?;
        let channel = task.channel.as_ref().map(|(_, path)| path.as_str());
        if doing.program.reaches(channel) {
            views.push(json!({
                "id": task.id,
                "identifier": task.identifier.unwrap_or_else(|| task.id.to_string()),
                "title": task.title,
                "status": task.status,
            }));
        }
    }
    Ok(views)
}

async fn dependencies_view(doing: &Doing) -> Result<Json<Value>, ApiError> {
    let (store, issue) = (&doing.state.store, &doing.issue);
    let (company, id) = (issue.company_id, issue.id);
    let now = store.get_issue(id).await?;
    let (blocked_by, blocks) = (
        store.blockers_of(company, id).await?,
        store.tasks_waiting_for(company, id).await?,
    );
    Ok(Json(json!({
        "issueId": id,
        "identifier": now.identifier.unwrap_or_else(|| id.to_string()),
        "status": now.status,
        "blockedBy": shown(doing, blocked_by).await?,
        "blocks": shown(doing, blocks).await?,
        "cursor": event_cursor(store.last_event(company).await?),
    })))
}

async fn dependencies(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let doing = Doing::begin(state, caller, &id, "read").await?;
    dependencies_view(&doing).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DependenciesBody {
    /// Tasks by their names or ids that this one is to wait for.
    #[serde(default)]
    add: Vec<String>,
    #[serde(default)]
    remove: Vec<String>,
    /// Give the task back, as it cannot go on now.
    #[serde(default)]
    release_lease: bool,
    claim_token: Option<String>,
    claim_epoch: Option<i64>,
    comment: Option<String>,
}

/// The tasks that somebody names, each of which they may read.
async fn meant(doing: &Doing, names: &[String]) -> Result<BTreeSet<Uuid>, ApiError> {
    if names.len() > MOST_NAMED {
        return Err(wrong(&format!(
            "add and remove can each have at most {MOST_NAMED} tasks"
        )));
    }
    let mut ids = BTreeSet::new();
    for name in names.iter().map(|name| name.trim()) {
        let missing = || ApiError::not_found(format!("Issue '{name}' not found"));
        let task = load_issue_by_ref(&doing.state, doing.actor(), name).await?;
        if task.company_id != doing.issue.company_id {
            return Err(missing());
        }
        let store = &doing.state.store;
        let place = store.program_task(task.company_id, task.id).await?.channel;
        let place = place.as_ref().map(|(_, path)| path.as_str());
        if !doing.program.reaches(place) {
            return Err(missing());
        }
        ids.insert(task.id);
    }
    Ok(ids)
}

async fn change_dependencies(
    State(state): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let mut doing = Doing::begin(state, caller, &id, "tasks.dependencies").await?;
    let body: DependenciesBody = parsed(body)?;
    // Also of who has it now: else it could go on without what it waits for.
    require_trust_of(&doing.state, doing.actor(), &doing.issue, refuse_to_block).await?;
    let (added, removed) = (
        meant(&doing, &body.add).await?,
        meant(&doing, &body.remove).await?,
    );
    let (issue, store) = (&doing.issue, &doing.state.store);
    let (company, on) = (issue.company_id, (issue.company_id, issue.id));
    let proof = proof(&headers, body.claim_token.as_deref(), body.claim_epoch).1;
    let work = doing.work().await?;
    let shows = proof.token_hash.is_some() || proof.epoch.is_some();
    if shows || (work.is_claimed && body.release_lease) {
        let checked = store.check_claim(on, &proof).await?;
        checked.map_err(|claim| lost(&claim))?;
    }
    may_work_on(&doing.state, doing.actor(), issue, false).await?;
    let scope = require_read_scope(doing.actor())?;
    // Those that they may not read stay, which `wanted` sees to.
    let now: BTreeSet<Uuid> = store
        .blockers_of(company, issue.id)
        .await?
        .into_iter()
        .collect();
    let now = store.readable_issue_ids(company, &scope, &now).await?;
    let names: BTreeSet<Uuid> = now.union(&added).copied().collect();
    let names: Vec<String> = names.difference(&removed).map(Uuid::to_string).collect();
    let was_waiting = store.waits_for_tasks(company, issue.id).await?;
    let to = task_blockers::wanted(&doing.state, doing.actor(), company, Some(issue.id), &names);
    let blockers = to.await?;
    let gives_back = work.is_claimed && body.release_lease;
    let says = filled(body.comment);
    // With the claim, else after it.
    let (with_it, after_it) = if gives_back {
        (says, None)
    } else {
        (None, says)
    };
    let after_it = doing.ready(after_it).await?;
    // With the end of the claim, it was told already whether it can be begun.
    doing.was_ready |= gives_back;
    to_the_end(async move {
        let state = &doing.state;
        if gives_back {
            let ending = Ending {
                by: doing.by(),
                proof,
                end: ClaimEnd::Release(Box::new(Moving {
                    status: IssueStatus::Todo,
                    labels: LabelChange {
                        most: MOST_LABELS,
                        ..LabelChange::default()
                    },
                    channel: None,
                    agent: None,
                    assign_only_open: false,
                    priority: None,
                    result_schema: None,
                    blockers: blockers.change(),
                    by: issue_creator(doing.actor()),
                })),
                says: with_it,
                issue: doing.issue.clone(),
                caller: doing.caller.clone(),
            };
            ending.save(state).await?;
            if blockers.is_change() {
                task_blockers::file(state, doing.actor(), &doing.issue, &blockers).await;
            }
        } else {
            task_blockers::save(state, doing.actor(), &doing.issue, &blockers).await?;
        }
        let after = state.store.get_issue(doing.issue.id).await?;
        // Which they are is not told, as not everyone who reads this task
        // reads those.
        let payload = json!({ "status": after.status });
        doing
            .tell("task.dependencies_changed", payload, after_it)
            .await;
        if was_waiting && !blockers.is_waiting {
            task_wakes::let_go(state, doing.actor(), &after).await;
        }
        dependencies_view(&doing).await
    })
    .await
}

/// Whether a task is changed here as programs do, and not as on the board. A
/// key that may do everything keeps the answer of the board.
pub(crate) fn is_for_a_program(caller: &Caller, change: &Value) -> bool {
    caller.is_limited()
        || caller.profile.is_some()
        || ["labels", "for", "resultSchema"]
            .iter()
            .any(|name| change.get(name).is_some())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeBody {
    status: Option<IssueStatus>,
    priority: Option<IssuePriority>,
    /// These are added, and the others stay.
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    kv_labels: BTreeMap<String, String>,
    #[serde(rename = "for")]
    to: Option<String>,
    #[serde(default, deserialize_with = "said")]
    assignee_agent_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    result_schema: Option<Option<String>>,
    #[serde(default, deserialize_with = "said")]
    project_id: Option<Option<String>>,
    scope: Option<String>,
    title: Option<String>,
    #[serde(default, deserialize_with = "said")]
    description: Option<Option<String>>,
}

/// Whether a task is shown among all of the company from now on.
pub(crate) fn scope_change(
    is_agent: bool,
    now: &str,
    said: Option<&str>,
) -> Result<Option<bool>, ApiError> {
    let on_board = match said {
        None => return Ok(None),
        Some("board") => true,
        Some("channel") => false,
        Some(_) => return Err(ApiError::validation("scope must be board or channel")),
    };
    if on_board == (now == "board") {
        return Ok(None);
    }
    if is_agent {
        return Err(ApiError::forbidden("Agents cannot change issue scope"));
    }
    Ok(Some(on_board))
}

/// Change a task, or make one of what was only said in a channel (P65; TS
/// `PATCH /issues/:id` in `routes/headless-channels-schemas.ts`).
pub(crate) async fn change(
    state: AppState,
    caller: Caller,
    named: &str,
    mut change: Value,
) -> Result<Value, ApiError> {
    // Whoever has it ends that where claims end.
    if let Some(change) = change.as_object_mut() {
        change.remove("claimToken");
    }
    let body: ChangeBody = parsed(change)?;
    let before = load_issue_by_ref(&state, &caller.actor, named).await?;
    let is_taken_up =
        before.status == IssueStatus::Backlog && body.status == Some(IssueStatus::Todo);
    // To change a task takes more than to make one.
    let action = if is_taken_up { "tasks.create" } else { "write" };
    let doing = Doing::begin(state, caller, named, action).await?;
    let (issue, store) = (&doing.issue, &doing.state.store);
    let company = issue.company_id;
    if issue.status != before.status {
        return Err(ApiError::conflict("Somebody changed this task meanwhile"));
    }
    let next = body.status.filter(|status| *status != issue.status);
    if let Some(IssueStatus::InProgress | IssueStatus::Done) = next {
        let paused = store.active_issue_tree_pause(company, issue.id);
        if paused.await?.is_some() {
            return Err(task_paused());
        }
    }
    let is_agent = matches!(doing.actor(), Actor::Agent { .. });
    let agent = match (body.assignee_agent_id, body.to) {
        (Some(None), _) => Some(None),
        (Some(Some(name)), _) | (None, Some(name)) => {
            Some(Some(agent_meant(&doing.state, company, name.trim()).await?))
        }
        (None, None) => None,
    };
    let work = doing.work().await?;
    let is_moved = body.status.is_some_and(|status| status != issue.status)
        || agent.is_some_and(|agent| agent != issue.assignee_agent_id);
    if is_agent && is_moved && work.is_claimed {
        let why = "Somebody has this task for now. Complete it, give it back or hand it off \
                   with what shows that it is yours.";
        return Err(is_at_work(work, why));
    }
    may_work_on(&doing.state, doing.actor(), issue, false).await?;
    let now = store.program_task(company, issue.id).await?;
    let asked = now.result_schema;
    let demand = match body.result_schema {
        Some(Some(name)) => Some(Some(known_schema(&doing.state, company, &name).await?)),
        said => said,
    };
    let demand = demand.filter(|next| *next != asked);
    if is_agent && demand.is_some() && asked.is_some() {
        return Err(other_demand());
    }
    let asks_for = demand.clone().unwrap_or(asked);
    if let (Some(IssueStatus::Done), Some(schema)) = (body.status, &asks_for)
        && is_moved
    {
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("The task asks for a result like '{schema}'. Complete it with that"),
            "result_schema_validation_failed",
            json!({ "schema": schema }),
        ));
    }
    let project = match &body.project_id {
        Some(Some(name)) => Some(Some(
            project_meant(&doing.state, doing.actor(), company, name).await?,
        )),
        Some(None) => Some(None),
        None => None,
    };
    let project = project.filter(|project| *project != issue.project_id);
    if project.is_some() {
        // What a project says of trust would no longer hold for the task.
        may_move(&doing.state, doing.actor(), issue).await?;
    }
    let mut labels = body.labels;
    labels.extend(body.kv_labels);
    let labels = match labels.is_empty() {
        true => None,
        false => Some(label_change(labels, Vec::new(), BTreeMap::new())?),
    };
    let program = ProgramChange {
        by: doing.by(),
        labels,
        demand: demand.map(|schema| NewDemand {
            schema,
            only_if_none: is_agent,
        }),
        on_board: scope_change(is_agent, &now.scope, body.scope.as_deref())?,
        project,
        ..ProgramChange::default()
    };
    let mut change = json!({});
    if let Some(status) = body.status {
        change["status"] = json!(status);
    }
    if let Some(priority) = body.priority {
        change["priority"] = json!(priority);
    }
    if let Some(title) = filled(body.title) {
        change["title"] = json!(title.trim());
    }
    if let Some(description) = body.description {
        change["description"] = json!(description);
    }
    if let Some(agent) = agent {
        change["assigneeAgentId"] = json!(agent);
        change["assigneeUserId"] = Value::Null;
    }
    // A person can take it from who has it, and nobody from who takes it now.
    let is_exact = is_agent || is_taken_up;
    let expected = Expected {
        claims: is_exact.then_some(work.epoch),
        status: is_exact.then_some(issue.status),
        demand: Some(asks_for),
    };
    to_the_end(async move {
        let program = Some(program).filter(|program| !program.fields().is_empty());
        change_task(
            &doing.state,
            doing.actor(),
            doing.issue.id,
            change,
            expected,
            program,
        )
        .await?;
        if is_taken_up {
            let payload = json!({ "promotedFromBacklog": true });
            doing.tell("task.created", payload, None).await;
        } else {
            doing.state.log_bell.ring(company);
        }
        doing.view().await.map(|Json(view)| view)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    /// A company with a key of Ann, an agent from outside and a task.
    struct Desk {
        w: World,
        ann: String,
        tool: String,
        agent: Uuid,
        task: Uuid,
    }

    impl Desk {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let told = w.connects(&plain(&w.ann), json!({ "name": "Tool" })).await;
            let told = told.unwrap();
            let mut desk = Self {
                ann,
                tool: told["apiKey"].as_str().unwrap().to_owned(),
                agent: id_in(&told["agentId"]),
                task: Uuid::nil(),
                w,
            };
            desk.task = desk.files("One", "todo").await;
            desk
        }

        async fn files(&self, title: &str, status: &str) -> Uuid {
            let at = format!("/api/companies/{}/channels/posts", self.w.company);
            let post = json!({ "channel": "team/a", "title": title, "status": status });
            let filed = asks(&self.w, Some(&self.ann), ("POST", &at), post).await;
            assert_eq!(filed.0, 201, "{}", filed.1);
            id_in(&filed.1["id"])
        }

        async fn does(&self, key: &str, task: Uuid, what: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/issues/{task}/{what}");
            asks(&self.w, Some(key), ("POST", &at), body).await
        }

        async fn changes(&self, key: &str, task: Uuid, change: Value) -> (u16, Value) {
            asks(
                &self.w,
                Some(key),
                ("PATCH", &format!("/api/issues/{task}")),
                change,
            )
            .await
        }

        async fn claims(&self, key: &str) -> (u16, Value) {
            let at = format!("/api/companies/{}/tasks/claim", self.w.company);
            asks(&self.w, Some(key), ("POST", &at), json!({})).await
        }

        async fn last_told(&self) -> String {
            let sql = "SELECT event_type FROM board_events ORDER BY seq DESC LIMIT 1";
            let pool = self.w.state.store.pool();
            sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
        }
    }

    #[tokio::test]
    async fn a_task_is_given_to_an_agent_and_taken_back() {
        let d = Desk::new().await;
        let later = d.files("Later", "backlog").await;
        let given = d
            .does(&d.ann, later, "assign", json!({ "assignee": "@tool" }))
            .await;
        assert_eq!(
            (given.0, &given.1["status"]),
            (200, &json!("todo")),
            "{}",
            given.1
        );
        assert_eq!(given.1["assigneeAgentId"], json!(d.agent));
        assert_eq!(d.last_told().await, "task.assigned");
        let back = json!({ "unassign": true, "comment": "Not now" });
        let back = d.does(&d.ann, later, "assign", back).await;
        assert_eq!(back.1["assigneeAgentId"], Value::Null, "{}", back.1);
        assert_eq!(d.does(&d.ann, later, "assign", json!({})).await.0, 400);
        let nobody = json!({ "assignee": "Nobody" });
        assert_eq!(d.does(&d.ann, later, "assign", nobody).await.0, 404);

        // Only on purpose from who works on it.
        let mine = d.claims(&d.tool).await.1;
        let task = id_in(&mine["issue"]["id"]);
        let to = json!({ "assigneeAgentId": d.w.writer });
        let taken = d.does(&d.ann, task, "assign", to).await;
        assert_eq!((taken.0, &taken.1["code"]), (409, &json!("task_claimed")));
        let to = json!({ "assigneeAgentId": d.w.writer, "force": true });
        let taken = d.does(&d.ann, task, "assign", to).await;
        assert_eq!(
            (taken.0, &taken.1["status"]),
            (200, &json!("todo")),
            "{}",
            taken.1
        );
        assert_eq!(taken.1["claimHolderAgentId"], Value::Null);
        let done = json!({ "claimToken": mine["claimToken"] });
        assert_eq!(d.does(&d.tool, task, "claim/complete", done).await.0, 409);
    }

    #[tokio::test]
    async fn what_was_said_becomes_a_task() {
        let d = Desk::new().await;
        let post = d.files("Broken", "backlog").await;
        let scopes = json!({ "actions": ["tasks.create"], "channels": ["team/*"] });
        let key = d.w.limited_key(Some(scopes), None).await;
        let change = json!({
            "status": "todo", "priority": "high", "labels": { "a": "1" }, "scope": "board",
            "resultSchema": "finding@1",
        });
        let made = d.changes(&key, post, change).await;
        assert_eq!(made.0, 200, "{}", made.1);
        let told = |name: &str| made.1[name].clone();
        assert_eq!(told("status"), "todo");
        assert_eq!(told("priority"), "high");
        assert_eq!(told("scope"), "board");
        assert_eq!(told("kvLabels"), json!({ "a": "1" }));
        assert_eq!(told("resultSchemaRef"), "finding@1");
        let sql = "SELECT event_type FROM board_events WHERE issue_id = ? ORDER BY seq";
        let kinds: Vec<String> = sqlx::query_scalar(sql)
            .bind(post.to_string())
            .fetch_all(d.w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(
            kinds,
            [
                "thread.posted",
                "labels.changed",
                "task.created",
                "task.ready"
            ]
        );
        // It is a task by now, which that key does not change.
        let again = json!({ "priority": "low" });
        assert_eq!(d.changes(&key, post, again).await.0, 403);
        let done = json!({ "status": "done", "labels": { "b": "2" } });
        assert_eq!(d.changes(&d.ann, post, done).await.0, 422);
        let more = json!({ "labels": { "b": "2" }, "resultSchema": null, "title": "New" });
        let more = d.changes(&d.ann, post, more).await;
        assert_eq!(more.0, 200, "{}", more.1);
        assert_eq!(more.1["kvLabels"], json!({ "a": "1", "b": "2" }));
        assert_eq!(more.1["resultSchemaRef"], Value::Null);
        assert_eq!(more.1["title"], "New");
    }

    #[tokio::test]
    async fn an_agent_changes_no_more_than_it_may() {
        let d = Desk::new().await;
        let asks_for = json!({ "resultSchema": "finding@1", "for": "Tool" });
        let given = d.changes(&d.ann, d.task, asks_for).await;
        assert_eq!(given.0, 200, "{}", given.1);
        assert_eq!(given.1["assigneeAgentId"], json!(d.agent));
        for (change, status) in [
            (json!({ "resultSchema": null }), 403),
            (json!({ "resultSchema": "test-report@1" }), 403),
            (json!({ "labels": {}, "scope": "board" }), 403),
            (json!({ "labels": {}, "scope": "chat" }), 422),
            (json!({ "labels": {}, "status": "done" }), 422),
            (json!({ "labels": {}, "other": 1 }), 422),
            (json!({ "labels": {}, "projectId": "none" }), 404),
            (json!({ "labels": { "a": "1" } }), 200),
        ] {
            let done = d.changes(&d.tool, d.task, change.clone()).await;
            assert_eq!(done.0, status, "{change}: {}", done.1);
        }
        // Who has a task for now ends that with what shows it.
        let at = format!("/api/companies/{}/tasks/claim", d.w.company);
        let mine = json!({ "assignee": "me" });
        let taken = asks(&d.w, Some(&d.tool), ("POST", &at), mine).await;
        assert_eq!(taken.0, 200, "{}", taken.1);
        let back = json!({ "labels": {}, "status": "todo" });
        let back = d.changes(&d.tool, d.task, back).await;
        assert_eq!((back.0, &back.1["code"]), (409, &json!("task_claimed")));
    }

    #[tokio::test]
    async fn a_task_moves_only_between_open_projects() {
        let d = Desk::new().await;
        let store = &d.w.state.store;
        let mut ids = Vec::new();
        for name in ["Open", "Closed"] {
            let made = store.create_project(d.w.company, None, name, None).await;
            ids.push(made.unwrap().id);
        }
        let to = |at: usize| json!({ "labels": {}, "projectId": ids[at] });
        let moved = d.changes(&d.ann, d.task, to(0)).await;
        assert_eq!(moved.0, 200, "{}", moved.1);
        assert_eq!(moved.1["projectId"], json!(ids[0]));
        d.w.run(
            "UPDATE projects SET visibility = 'private' WHERE id = ?",
            &[&ids[1].to_string()],
        )
        .await;
        assert!([404, 409].contains(&d.changes(&d.ann, d.task, to(1)).await.0));
        let gone = "UPDATE projects SET visibility = 'open', archived_at = ? WHERE id = ?";
        d.w.run(gone, &["2026-01-01T00:00:00.000Z", &ids[1].to_string()])
            .await;
        assert_eq!(d.changes(&d.ann, d.task, to(1)).await.0, 409);
        assert_eq!(d.claims(&d.tool).await.0, 200);
        let taken = d.changes(&d.ann, d.task, json!({ "labels": {}, "projectId": null }));
        assert_eq!(taken.await.0, 409);
        let free = "UPDATE issues SET status = 'blocked' WHERE id = ?";
        d.w.run(free, &[&d.task.to_string()]).await;
        let out = json!({ "labels": {}, "projectId": null });
        let out = d.changes(&d.ann, d.task, out).await;
        assert_eq!((out.0, &out.1["projectId"]), (200, &Value::Null));
    }

    #[tokio::test]
    async fn an_agent_without_trust_moves_its_task_nowhere() {
        let d = Desk::new().await;
        let store = &d.w.state.store;
        let mut ids = Vec::new();
        for name in ["Strict", "Open"] {
            let made = store.create_project(d.w.company, None, name, None).await;
            ids.push(made.unwrap().id);
        }
        let bound = json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": d.w.company,
                "issueIds": [d.task],
            } },
        });
        let bound = bound.to_string();
        let given = "UPDATE issues SET assignee_agent_id = ?, project_id = ? WHERE id = ?";
        let (agent, task) = (d.agent.to_string(), d.task.to_string());
        d.w.run(given, &[&agent, &ids[0].to_string(), &task]).await;
        let policy = "UPDATE projects SET execution_workspace_policy = ? WHERE id = ?";
        d.w.run(policy, &[&bound, &ids[0].to_string()]).await;
        let tries = async || {
            for to in [Value::Null, json!(ids[1])] {
                let out = json!({ "labels": { "a": "b" }, "projectId": to });
                let out = d.changes(&d.tool, d.task, out).await;
                assert_eq!(out.0, 403, "{}", out.1);
            }
        };
        // Neither where the project says so,
        tries().await;
        d.w.run(policy, &["{}", &ids[0].to_string()]).await;
        let may = "UPDATE agents SET permissions = ? WHERE id = ?";
        d.w.run(may, &[&bound, &agent]).await;
        // nor where the agent itself is not trusted.
        tries().await;
        d.w.run(may, &["{}", &agent]).await;
        let out = json!({ "labels": {}, "projectId": ids[1] });
        let out = d.changes(&d.tool, d.task, out).await;
        assert_eq!(out.0, 200, "{}", out.1);
    }

    #[tokio::test]
    async fn a_change_is_only_for_the_task_that_was_meant() {
        let d = Desk::new().await;
        let store = &d.w.state.store;
        let issue = store.get_issue(d.task).await.unwrap();
        let set = async |expected: Expected, status| {
            store
                .set_expected_status(d.task, status, None, &expected)
                .await
        };
        let demand = |name: &str| Expected {
            demand: Some(Some(name.to_owned())),
            ..Expected::default()
        };
        assert!(set(demand("finding@1"), IssueStatus::Done).await.is_err());
        assert!(set(Some(7).into(), IssueStatus::Blocked).await.is_err());
        let other = Expected {
            status: Some(IssueStatus::Backlog),
            ..Expected::default()
        };
        assert!(set(other, IssueStatus::Blocked).await.is_err());
        let now = store.get_issue(d.task).await.unwrap();
        assert_eq!(now.status, issue.status);
        // Labels come first, and the state is still only for who saw it so.
        let both = json!({ "labels": { "a": "b" }, "status": "blocked" });
        let both = d.changes(&d.ann, d.task, both).await;
        assert_eq!((both.0, &both.1["status"]), (200, &json!("blocked")));
    }

    #[tokio::test]
    async fn a_task_is_cancelled_and_reopened() {
        let d = Desk::new().await;
        let mine = d.claims(&d.tool).await.1;
        let refused = d.does(&d.ann, d.task, "cancel", json!({})).await;
        assert_eq!(
            (refused.0, &refused.1["code"]),
            (409, &json!("task_claimed"))
        );
        let own = json!({ "claimToken": mine["claimToken"], "reason": "Not needed" });
        let own = d.does(&d.tool, d.task, "cancel", own).await;
        assert_eq!(
            (own.0, &own.1["status"]),
            (200, &json!("cancelled")),
            "{}",
            own.1
        );
        assert_eq!(d.does(&d.ann, d.task, "cancel", json!({})).await.0, 200);
        // An agent cannot undo that.
        let undone = d.does(&d.tool, d.task, "reopen", json!({})).await;
        assert_eq!(undone.0, 403);
        let undone = json!({ "comment": "It is, after all" });
        let undone = d.does(&d.ann, d.task, "reopen", undone).await;
        assert_eq!(
            (undone.0, &undone.1["status"]),
            (200, &json!("todo")),
            "{}",
            undone.1
        );
        assert_eq!(d.claims(&d.tool).await.0, 200);
        let by_force = d
            .does(&d.ann, d.task, "cancel", json!({ "force": true }))
            .await;
        assert_eq!(by_force.0, 200, "{}", by_force.1);
        assert_eq!(d.last_told().await, "task.cancelled");
    }

    #[tokio::test]
    async fn a_task_waits_for_others_as_programs_say() {
        let d = Desk::new().await;
        let mine = d.claims(&d.tool).await.1;
        let first = d.files("First", "todo").await;
        let wait = json!({
            "add": [first], "releaseLease": true, "claimToken": mine["claimToken"],
            "comment": "First the other",
        });
        let told = d.does(&d.tool, d.task, "dependencies", wait).await;
        assert_eq!(told.0, 200, "{}", told.1);
        assert_eq!(told.1["status"], "todo");
        assert_eq!(id_in(&told.1["blockedBy"][0]["id"]), first);
        let circle = json!({ "add": [d.task] });
        assert_eq!(d.does(&d.ann, first, "dependencies", circle).await.0, 422);
        assert_eq!(id_in(&d.claims(&d.ann).await.1["issue"]["id"]), first);
        assert_eq!(d.claims(&d.tool).await.0, 204);
        let free = json!({ "remove": [first] });
        let told = d.does(&d.ann, d.task, "dependencies", free).await;
        assert_eq!(told.1["blockedBy"], json!([]), "{}", told.1);
        assert_eq!(d.last_told().await, "task.ready");
        assert_eq!(id_in(&d.claims(&d.tool).await.1["issue"]["id"]), d.task);
        let unknown = json!({ "add": [Uuid::nil()] });
        assert_eq!(d.does(&d.ann, d.task, "dependencies", unknown).await.0, 404);
    }

    #[tokio::test]
    async fn an_agent_without_trust_moves_nothing_on() {
        let d = Desk::new().await;
        let review = d.files("Review", "todo").await;
        let own = d.files("Own", "todo").await;
        let to = json!({ "assigneeAgentId": d.agent, "blockedByIssueIds": [review] });
        d.w.alters(&d.w.ann, own, to).await;
        d.w.distrust().await;
        for (what, body) in [
            ("dependencies", json!({ "remove": [review] })),
            ("handoff", json!({ "unassign": true })),
            ("handoff", json!({ "channel": "ops" })),
            ("assign", json!({ "unassign": true })),
        ] {
            let done = d.does(&d.tool, own, what, body.clone()).await;
            assert_eq!(done.0, 403, "{what} {body}: {}", done.1);
        }
        let store = &d.w.state.store;
        assert_eq!(store.blockers_of(d.w.company, own).await.unwrap(), [review]);
        let now = store.get_issue(own).await.unwrap();
        assert_eq!(now.assignee_agent_id, Some(d.agent));
    }

    #[tokio::test]
    async fn an_agent_hands_on_only_so_many_tasks_of_others() {
        let d = Desk::new().await;
        let mut done = Vec::new();
        for at in 0..21 {
            let task = d.files(&format!("Task {at}"), "todo").await;
            let to = json!({ "channel": "team/b" });
            done.push(d.does(&d.tool, task, "handoff", to).await.0);
        }
        assert_eq!(done[..20], [200; 20]);
        assert_eq!(done[20], 429);
    }

    #[tokio::test]
    async fn a_task_is_taken_from_who_works_on_it_for_all() {
        let d = Desk::new().await;
        assert_eq!(d.claims(&d.tool).await.0, 200);
        let body = json!({ "unassign": true, "force": true });
        let free = d.does(&d.ann, d.task, "assign", body).await;
        assert_eq!(
            (free.0, &free.1["status"]),
            (200, &json!("todo")),
            "{}",
            free.1
        );
        assert_eq!(id_in(&d.claims(&d.ann).await.1["issue"]["id"]), d.task);
    }

    #[tokio::test]
    async fn who_took_a_task_meanwhile_keeps_it() {
        let d = Desk::new().await;
        let store = &d.w.state.store;
        let before = store.work_on(d.w.company, d.task).await.unwrap();
        assert_eq!(d.claims(&d.tool).await.0, 200);
        for change in [
            json!({ "status": "cancelled" }),
            json!({ "status": "backlog" }),
            json!({ "assigneeAgentId": d.w.writer }),
        ] {
            let ann = &d.w.ann;
            let done = change_task(&d.w.state, ann, d.task, change, Some(before.epoch), None).await;
            assert_eq!(done.unwrap_err().status(), StatusCode::CONFLICT);
            let now = store.get_issue(d.task).await.unwrap();
            assert_eq!(now.status, IssueStatus::InProgress);
            assert_eq!(now.assignee_agent_id, None);
        }
    }

    #[tokio::test]
    async fn a_task_is_told_to_be_ready_once() {
        let d = Desk::new().await;
        let told = async || -> i64 {
            let sql = "SELECT COUNT(*) FROM board_events WHERE event_type = 'task.ready'";
            let pool = d.w.state.store.pool();
            sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
        };
        let before = told().await;
        let same = d.does(&d.ann, d.task, "dependencies", json!({})).await;
        assert_eq!(same.0, 200, "{}", same.1);
        assert_eq!(told().await, before);
        let mine = d.claims(&d.tool).await.1;
        let back = json!({ "releaseLease": true, "claimToken": mine["claimToken"] });
        let back = d.does(&d.tool, d.task, "dependencies", back).await;
        assert_eq!(back.0, 200, "{}", back.1);
        assert_eq!(told().await, before + 1);
    }

    #[tokio::test]
    async fn who_was_handed_a_private_task_may_go_on_reading_it() {
        let d = Desk::new().await;
        let private = json!({ "visibility": "private" });
        d.w.alters(&d.w.ann, d.task, private).await;
        let at = format!("/api/issues/{}", d.task);
        let reads = async || asks(&d.w, Some(&d.tool), ("GET", &at), json!({})).await.0;
        assert_eq!(reads().await, 404);
        let to = json!({ "assignee": "@tool" });
        let given = d.does(&d.ann, d.task, "handoff", to).await;
        assert_eq!(given.0, 200, "{}", given.1);
        assert_eq!(reads().await, 200);
        let writer = json!({ "assigneeAgentId": d.w.writer });
        d.w.alters(&d.w.ann, d.task, writer).await;
        assert_eq!(reads().await, 200);
    }

    #[tokio::test]
    async fn a_key_that_may_do_everything_changes_as_the_board_does() {
        let d = Desk::new().await;
        // The company lets nobody work under a name that is not an agent's.
        let named = d.w.limited_key(None, Some("tool-x")).await;
        let all = json!({ "actions": ["*"] });
        let all = d.w.limited_key(Some(all), None).await;
        for key in [named, all] {
            let (status, told) = d.changes(&key, d.task, json!({ "priority": "high" })).await;
            assert_eq!(status, 200, "{told}");
            // Only programs are told this.
            assert!(told.get("claimEpoch").is_none(), "{told}");
        }
    }

    #[tokio::test]
    async fn a_limited_key_does_only_what_it_may() {
        let d = Desk::new().await;
        let scopes = json!({ "channels": ["team/a"], "actions": ["read", "tasks.cancel"] });
        let key = d.w.limited_key(Some(scopes), None).await;
        let to = json!({ "assignee": "Tool" });
        assert_eq!(d.does(&key, d.task, "assign", to).await.0, 403);
        let board = json!({ "title": "Board", "status": "todo" });
        let board = d.w.files_task(&d.w.ann, board).await;
        let blockers = json!({ "blockedByIssueIds": [board] });
        d.w.alters(&d.w.ann, d.task, blockers).await;
        let at = format!("/api/issues/{}/dependencies", d.task);
        let told = asks(&d.w, Some(&key), ("GET", &at), json!({})).await;
        assert_eq!(
            (told.0, &told.1["blockedBy"]),
            (200, &json!([])),
            "{}",
            told.1
        );
        let scopes = json!({ "channels": ["team/a"], "actions": ["tasks.dependencies"] });
        let waits = d.w.limited_key(Some(scopes), None).await;
        for body in [json!({ "add": [board] }), json!({ "remove": [board] })] {
            let told = d.does(&waits, d.task, "dependencies", body).await;
            assert_eq!(told.0, 404, "{}", told.1);
        }
        assert_eq!(d.does(&key, board, "cancel", json!({})).await.0, 403);
        assert_eq!(d.does(&key, d.task, "cancel", json!({})).await.0, 200);
    }
}
