//! What programs do with tasks besides working on them (P59; TS
//! `services/headless-task-workflows.ts`, `headless-task-dependencies.ts`):
//! give them to agents, cancel and reopen them, and have them wait for others.
//! Handing off is with the claims, as it ends one.

use std::collections::BTreeSet;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::board_events::{EventActor, LabelChange, ProgramComment, event_cursor};
use paperclip_db::task_claims::{ClaimEnd, Moving, WorkOn};
use paperclip_domain::{Issue, IssueStatus};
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
use crate::routes_program_channels::agent_meant;
use crate::routes_program_posts::{event_actor, filed_view, wrong};
use crate::routes_task_claims::{
    Ending, claim_refused, filled, lost, may_work_on, proof, task_paused,
};
use crate::services::agent_files::to_the_end;
use crate::services::authorization::{issue_creator, require_read_scope};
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
        change_task(&doing.state, doing.actor(), doing.issue.id, change, claims).await?;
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
        change_task(&doing.state, doing.actor(), doing.issue.id, change, claims).await?;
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
            change_task(&doing.state, doing.actor(), doing.issue.id, change, claims).await?;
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
        if is_in_reach(
            &doing.program,
            task.channel.as_ref().map(|(_, path)| path.as_str()),
        ) {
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

/// Whether the key of a program is for tasks in this channel, or in none.
fn is_in_reach(program: &Program, channel: Option<&str>) -> bool {
    match channel {
        Some(channel) => program.may_use(channel),
        None => program.is_everywhere(),
    }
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
        if !is_in_reach(
            &doing.program,
            place.as_ref().map(|(_, path)| path.as_str()),
        ) {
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
            let done = change_task(&d.w.state, ann, d.task, change, Some(before.epoch)).await;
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
