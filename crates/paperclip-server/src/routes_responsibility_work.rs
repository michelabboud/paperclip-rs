//! Filing work under a responsibility, handing it to an agent, and what ran
//! for it (W4-30, W4-08; TS `routes/responsibilities.ts`,
//! `routes/responsibility-runs.ts`). Plan:
//! `docs/plans/parity/w4-30-responsibility-work.md`.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::StoreError;
use paperclip_db::responsibility_work::{Delegation, MoveFrom, WorkKind};
use paperclip_domain::{AgentStatus, Issue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::can_assign_agent;
use crate::routes_cases::actor_values;
use crate::routes_issues::sync_issue_title_description;
use crate::routes_privacy::note_change;
use crate::routes_responsibility::{
    LoadedResponsibility, agent_of, assert_enabled, assert_sees_skill, load_responsibility,
    log_change, with_version,
};
use crate::services::authorization::{issue_creator, require_read_scope};
use crate::services::heartbeat;

const MOST_ITEMS: usize = 50;
const MOST_TITLE: usize = 200;
const MOST_TEXT: usize = 10_000;
const RUNS: i64 = 8;
const MOST_RUNS: i64 = 20;

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/responsibilities/{id}/file", post(file))
        .route("/api/responsibilities/{id}/unfile", post(unfile))
        .route("/api/responsibilities/{id}/delegate", post(delegate))
        .route("/api/responsibilities/{id}/runs", get(runs))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ItemKind {
    Project,
    Task,
    Routine,
    Skill,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    kind: ItemKind,
    id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FileBody {
    items: Vec<Item>,
    move_from: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnfileBody {
    items: Vec<Item>,
}

/// How the agent works with the person.
#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    PlanWithMe,
    PrepareIDecide,
    HandleAndTellMe,
    OwnFromNowOn,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DelegateBody {
    title: String,
    instructions: Option<String>,
    assignee_agent_id: Uuid,
    mode: Mode,
    project_id: Option<Uuid>,
}

pub(crate) fn sent<T: serde::de::DeserializeOwned>(body: Value) -> Result<T, ApiError> {
    serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))
}

fn work(items: &[Item]) -> Result<Vec<(WorkKind, Uuid)>, ApiError> {
    if items.is_empty() || items.len() > MOST_ITEMS {
        return Err(ApiError::validation(format!(
            "items must name 1 to {MOST_ITEMS} things"
        )));
    }
    let named = items.iter().map(|item| {
        let kind = match item.kind {
            ItemKind::Project => WorkKind::Project,
            ItemKind::Task => WorkKind::Task,
            ItemKind::Routine => WorkKind::Routine,
            ItemKind::Skill => WorkKind::Skill,
        };
        (kind, item.id)
    });
    Ok(named.collect())
}

/// What the store names as missing is told by that name.
pub(crate) fn named_missing(err: StoreError) -> ApiError {
    match err {
        StoreError::NotFound(what) => ApiError::not_found(what),
        other => ApiError::from(other),
    }
}

/// Load it for its owner, or for an agent in a run that they directed. That
/// of somebody else is not found.
async fn owned(
    state: &AppState,
    actor: &Actor,
    id: &str,
) -> Result<(Uuid, LoadedResponsibility), ApiError> {
    assert_enabled(state).await?;
    let loaded = load_responsibility(state, actor, id, false).await?;
    Ok((id_of(id)?, loaded))
}

pub(crate) fn id_of(id: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(id).map_err(|_| ApiError::not_found("Responsibility not found"))
}

/// What a link stands for, as the activity log says it.
fn target(link: &Value) -> Value {
    let kinds = [
        (WorkKind::Project, "projectId"),
        (WorkKind::Task, "issueId"),
        (WorkKind::Routine, "routineId"),
        (WorkKind::Skill, "skillId"),
    ];
    let found = kinds.iter().find(|(_, key)| link[*key].is_string());
    let (kind, id) = found.map_or((None, &Value::Null), |(kind, key)| {
        (Some(kind.as_str()), &link[*key])
    });
    json!({ "linkId": link["id"], "targetType": kind, "targetId": id })
}

async fn note_unfiled(
    state: &AppState,
    actor: &Actor,
    loaded: &LoadedResponsibility,
    links: &[Value],
    moved_to: Option<Uuid>,
) {
    for link in links {
        let from = link["responsibilityId"].as_str();
        let Some(from) = from.and_then(|id| id.parse().ok()) else {
            continue;
        };
        let mut details = target(link);
        if let Some(to) = moved_to {
            details["movedToResponsibilityId"] = json!(to);
        }
        let what = ("responsibility.unlinked", ("responsibility", from));
        let (company, owner) = (loaded.company_id, &loaded.owner);
        log_change(state, actor, company, owner, what, details).await;
    }
}

async fn file(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let (id, loaded) = owned(&state, &actor, &id).await?;
    let company = loaded.company_id;
    let body: FileBody = sent(body)?;
    let work = work(&body.items)?;
    let from = match body.move_from.as_deref() {
        None => MoveFrom::Nowhere,
        Some("all") => MoveFrom::All,
        Some(source) => {
            let wrong = || ApiError::validation("moveFrom must be a UUID or \"all\"");
            let source = Uuid::parse_str(source).map_err(|_| wrong())?;
            let missing = || ApiError::not_found("Responsibility to move from not found");
            let row = state.store.get_responsibility(source).await;
            let row = row.map_err(|err| match err {
                StoreError::NotFound(_) => missing(),
                other => ApiError::from(other),
            })?;
            let is_theirs =
                row["companyId"] == json!(company) && row["ownerUserId"] == loaded.owner.as_str();
            if !is_theirs {
                return Err(missing());
            }
            MoveFrom::One(source)
        }
    };
    for (_, skill) in work.iter().filter(|(kind, _)| *kind == WorkKind::Skill) {
        assert_sees_skill(&state, &actor, company, *skill).await?;
    }
    let scope = require_read_scope(&actor)?;
    let (store, owner) = (&state.store, &loaded.owner);
    let mut change = store
        .change_dashboard(company, owner, agent_of(&actor), &[])
        .await?;
    let done = change.file(id, &work, from, &scope).await;
    let done = done.map_err(named_missing)?;
    let saved = change.keep().await?;
    for (link, _) in done.filed.iter().filter(|(_, is_new)| *is_new) {
        let what = ("responsibility.linked", ("responsibility", id));
        log_change(&state, &actor, company, owner, what, target(link)).await;
    }
    note_unfiled(&state, &actor, &loaded, &done.unfiled, Some(id)).await;
    let filed = done.filed.iter();
    let filed = filed.map(|(link, is_new)| json!({ "link": link, "created": is_new }));
    let answer = Json(json!({
        "filed": filed.collect::<Vec<_>>(),
        "unfiled": done.unfiled,
    }));
    Ok(with_version(answer.into_response(), saved, owner))
}

async fn unfile(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let (id, loaded) = owned(&state, &actor, &id).await?;
    let company = loaded.company_id;
    let body: UnfileBody = sent(body)?;
    let work = work(&body.items)?;
    let (store, owner) = (&state.store, &loaded.owner);
    let mut change = store
        .change_dashboard(company, owner, agent_of(&actor), &[])
        .await?;
    let unfiled = change.unfile(id, &work).await?;
    let saved = change.keep().await?;
    note_unfiled(&state, &actor, &loaded, &unfiled, None).await;
    let answer = Json(json!({ "unfiled": unfiled }));
    Ok(with_version(answer.into_response(), saved, owner))
}

async fn delegate(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let (id, loaded) = owned(&state, &actor, &id).await?;
    if agent_of(&actor).is_some() {
        return Err(ApiError::forbidden("board access required"));
    }
    let company = loaded.company_id;
    let body: DelegateBody = sent(body)?;
    let title = body.title.trim();
    if title.is_empty() || title.chars().count() > MOST_TITLE {
        return Err(ApiError::validation(format!(
            "title must have 1 to {MOST_TITLE} characters"
        )));
    }
    let instructions = body.instructions.as_deref().unwrap_or_default().trim();
    if instructions.chars().count() > MOST_TEXT {
        return Err(ApiError::validation(format!(
            "instructions must have at most {MOST_TEXT} characters"
        )));
    }
    if loaded.row["status"] != "active" {
        return Err(ApiError::validation(
            "Confirm this responsibility before handing work to an agent under it",
        ));
    }
    let agent = body.assignee_agent_id;
    if !can_assign_agent(&state, &actor, company, agent).await? {
        return Err(ApiError::forbidden("You cannot assign work to this agent"));
    }
    assert_works(&state, company, agent).await?;
    if let Some(project) = body.project_id {
        let scope = require_read_scope(&actor)?;
        let is_there = state.store.project_readable(company, &scope, project);
        if !is_there.await? {
            return Err(ApiError::not_found("Project not found"));
        }
    }
    let by = issue_creator(&actor);
    let new = Delegation {
        responsibility: id,
        project: body.project_id,
        title,
        description: &description(body.mode, &loaded.row, instructions),
        agent,
        takes_over: body.mode == Mode::OwnFromNowOn,
        by: &by,
    };
    let (issue, link) = state.store.delegate_responsibility(company, &new).await?;
    tell(&state, &actor, &loaded, &issue, &link, body.mode).await;
    let issue =
        serde_json::to_value(&issue).map_err(|err| ApiError::internal(format!("issue: {err}")))?;
    let answer = json!({ "issue": issue, "link": link });
    Ok((StatusCode::CREATED, Json(answer)))
}

/// Work can wait for an agent that is paused, not for one that was not hired
/// or is gone.
async fn assert_works(state: &AppState, company: Uuid, agent: Uuid) -> Result<(), ApiError> {
    let missing = || ApiError::not_found("Agent not found");
    let agent = match state.store.get_agent(agent).await {
        Ok(agent) if agent.company_id == company => agent,
        Ok(_) | Err(StoreError::NotFound(_)) => return Err(missing()),
        Err(err) => return Err(err.into()),
    };
    match agent.status {
        AgentStatus::PendingApproval => Err(ApiError::conflict(
            "Cannot assign work to pending approval agents",
        )),
        AgentStatus::Terminated => Err(ApiError::conflict(
            "Cannot assign work to terminated agents",
        )),
        _ => Ok(()),
    }
}

/// The task is there: log it and wake the agent. What fails here is not worth
/// a second task.
async fn tell(
    state: &AppState,
    actor: &Actor,
    loaded: &LoadedResponsibility,
    issue: &Issue,
    link: &Value,
    mode: Mode,
) {
    if let Err(err) = sync_issue_title_description(state, issue).await {
        tracing::error!(?err, issue = %issue.id, "references of a delegated task not kept");
    }
    let company = issue.company_id;
    let details =
        json!({ "identifier": issue.identifier, "assigneeAgentId": issue.assignee_agent_id });
    let on = ("issue", issue.id);
    note_change(state, actor, company, "issue.created", on, &details).await;
    let agent = issue.assignee_agent_id;
    let mut details = json!({
        "issueId": issue.id,
        "identifier": issue.identifier,
        "linkId": link["id"],
        "assigneeAgentId": agent,
        "mode": mode,
    });
    if mode == Mode::OwnFromNowOn && loaded.row["runByAgentId"] != json!(agent) {
        details["fromRunByAgentId"] = loaded.row["runByAgentId"].clone();
        details["toRunByAgentId"] = json!(agent);
    }
    if let Some(id) = loaded.row["id"].as_str().and_then(|id| id.parse().ok()) {
        let (action, on) = ("responsibility.delegated", ("responsibility", id));
        note_change(state, actor, company, action, on, &details).await;
    }
    wake_assigned(state, actor, issue, "responsibility.delegate").await;
}

/// Wake the agent that a new task is given to.
pub(crate) async fn wake_assigned(state: &AppState, actor: &Actor, issue: &Issue, source: &str) {
    let Some(agent) = issue.assignee_agent_id else {
        return;
    };
    let payload = json!({
        "issueId": issue.id,
        "reason": "issue_assigned",
        "mutation": "create",
        "source": source,
    });
    let (kind, user, _) = actor_values(actor);
    let woken = heartbeat::wake(
        &state.store,
        issue.company_id,
        agent,
        Some(issue.id),
        "assignment",
        &payload,
        None,
        Some(kind),
        user.as_deref(),
    );
    match woken.await {
        // It finds the task by itself.
        Ok(_) | Err(StoreError::NotStartedByOthers) => {}
        Err(err) => {
            tracing::warn!(%err, %agent, issue = %issue.id, source, "agent not woken for a new task");
        }
    }
}

/// What the agent reads (TS `buildDelegationDescription`).
fn description(mode: Mode, row: &Value, instructions: &str) -> String {
    let how = match mode {
        Mode::PlanWithMe => {
            "Plan this with me. Propose a plan and wait for my approval before you do any of the work."
        }
        Mode::PrepareIDecide => {
            "Prepare this and let me decide. Do the preparation, then bring the decision back to me. Do not make the decision yourself."
        }
        Mode::HandleAndTellMe => {
            "Handle this end to end. Tell me when it is done and what you did."
        }
        Mode::OwnFromNowOn => {
            "Own this from now on as a standing duty. You now run this responsibility: set up whatever recurring routine it needs, file that routine under this responsibility, keep its metric current, and tell me what you set up."
        }
    };
    let said = |key: &str| row[key].as_str().map(str::trim).unwrap_or_default();
    let mut lines = vec![
        format!("**How to work:** {how}"),
        String::new(),
        format!("**Responsibility:** {}", said("title")),
    ];
    if !said("standard").is_empty() {
        lines.push(format!("**What good looks like:** {}", said("standard")));
    }
    if mode == Mode::OwnFromNowOn {
        lines.push(String::new());
        lines.push(format!(
            "To file a routine under this responsibility, link it with \
             `POST /api/responsibilities/{}/links` and `{{ \"routineId\": \"<routine id>\" }}`.",
            said("id")
        ));
    }
    let name = said("metricName");
    if mode == Mode::OwnFromNowOn && !name.is_empty() {
        let (what, value) = match said("metricKind") {
            "yes_no" => (format!("whether \"{name}\" holds"), "true or false"),
            _ => (format!("the latest {name}"), "a number"),
        };
        lines.push(format!(
            "To report {what}, send `PATCH /api/responsibilities/{}` with \
             `{{ \"metricCurrent\": <{value}> }}`.",
            said("id")
        ));
    }
    if !instructions.is_empty() {
        let more = ["", "**Instructions:**", "", instructions];
        lines.extend(more.map(str::to_owned));
    }
    lines.join("\n")
}

async fn runs(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    let id = id_of(&id)?;
    let limit = limit(query.get("limit").map(String::as_str));
    let scope = require_read_scope(&actor)?;
    let runs = state
        .store
        .responsibility_runs(loaded.company_id, id, &scope, limit)
        .await?;
    Ok(Json(json!({
        "responsibilityId": id,
        "runs": runs,
        "limit": limit,
    })))
}

/// As much of it as is a number, like `parseInt`.
fn limit(asked: Option<&str>) -> i64 {
    let asked = asked.unwrap_or_default().trim_start();
    let (sign, digits) = match asked.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, asked.strip_prefix('+').unwrap_or(asked)),
    };
    let end = digits
        .find(|one: char| !one.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return RUNS;
    }
    // More digits than fit are more than the most.
    let number: i64 = digits[..end].parse().unwrap_or(i64::MAX);
    number.saturating_mul(sign).clamp(1, MOST_RUNS)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    async fn json_of(answer: Result<Response, ApiError>) -> Answer {
        let body = axum::body::to_bytes(answer?.into_body(), usize::MAX).await;
        Ok(Json(serde_json::from_slice(&body.unwrap()).unwrap()))
    }

    impl World {
        pub(crate) async fn duties_on(&self) {
            let on = json!({ "enableResponsibilities": true });
            let store = &self.state.store;
            store.set_instance_experimental(&on).await.unwrap();
        }

        pub(crate) async fn duty(&self, of: &Actor, title: &str, status: &str) -> Uuid {
            let new = json!({ "title": title, "status": status, "standard": "Every day" });
            let store = &self.state.store;
            let owner = match of {
                Actor::Board { user_id, .. } => user_id.to_string(),
                _ => unreachable!("only a person has one"),
            };
            let made = store
                .create_responsibility(self.company, &owner, &new)
                .await;
            id_in(&made.unwrap()["id"])
        }

        pub(crate) async fn routine(&self) -> Uuid {
            let id = Uuid::now_v7();
            self.run(
                "INSERT INTO routines (id, company_id, title, created_at, updated_at) \
                 VALUES (?, ?, 'Weekly', '2026-01-01', '2026-01-01')",
                &[&id.to_string(), &self.company.to_string()],
            )
            .await;
            id
        }

        pub(crate) async fn put_under(&self, by: &Actor, duty: Uuid, body: Value) -> Answer {
            let state = State(self.state.clone());
            json_of(file(state, by.clone(), Path(duty.to_string()), Json(body)).await).await
        }

        async fn put_out(&self, by: &Actor, duty: Uuid, body: Value) -> Answer {
            let state = State(self.state.clone());
            json_of(unfile(state, by.clone(), Path(duty.to_string()), Json(body)).await).await
        }

        async fn hand_over(&self, by: &Actor, duty: Uuid, body: Value) -> Result<Value, ApiError> {
            let state = State(self.state.clone());
            let made = delegate(state, by.clone(), Path(duty.to_string()), Json(body)).await;
            made.map(|(_, Json(made))| made)
        }

        async fn ran_for(&self, by: &Actor, duty: Uuid, limit: &str) -> Answer {
            let state = State(self.state.clone());
            let query = HashMap::from([("limit".to_owned(), limit.to_owned())]);
            runs(state, by.clone(), Path(duty.to_string()), Query(query)).await
        }

        /// The tasks, projects and routines under it.
        async fn under(&self, duty: Uuid) -> Vec<String> {
            let store = &self.state.store;
            let links = store.list_responsibility_links(duty).await.unwrap();
            let id = |link: &Value| target(link)["targetId"].as_str().unwrap().to_owned();
            links.iter().map(id).collect()
        }

        /// The agent, in a run on this task that works for `person`.
        pub(crate) async fn at_work(&self, task: Uuid, person: &Actor) -> Actor {
            let run = self.failed_run(self.writer, Some(task)).await;
            self.run(
                "UPDATE heartbeat_runs SET status = 'running' WHERE id = ?",
                &[&run],
            )
            .await;
            Actor::Agent {
                agent_id: self.writer,
                company_id: self.company,
                responsible_user_id: board_user_id(person),
                run_id: Some(run.parse().unwrap()),
                relayed_human_user_id: None,
            }
        }
    }

    fn item(kind: &str, id: Uuid) -> Value {
        json!({ "kind": kind, "id": id })
    }

    #[tokio::test]
    async fn work_is_filed_and_moved() {
        let w = World::new().await;
        w.duties_on().await;
        let one = w.duty(&w.ann, "One", "active").await;
        let two = w.duty(&w.ann, "Two", "proposed").await;
        let past = w.duty(&w.ann, "Past", "let_go").await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let routine = w.routine().await;
        let items = json!([
            item("task", task),
            item("routine", routine),
            item("project", w.project),
        ]);
        let body = json!({ "items": items });
        for duty in [one, past] {
            let done = w.put_under(&w.ann, duty, body.clone()).await.unwrap();
            assert_eq!(done["filed"].as_array().unwrap().len(), 3);
            assert_eq!(done["filed"][0]["created"], true);
            assert_eq!(done["unfiled"], json!([]));
        }
        let again = w.put_under(&w.ann, one, body.clone()).await.unwrap();
        assert_eq!(again["filed"][0]["created"], false);

        // To another one, out of all that are still alive.
        let body = json!({ "items": items, "moveFrom": "all" });
        let moved = w.put_under(&w.ann, two, body).await.unwrap();
        assert_eq!(moved["unfiled"].as_array().unwrap().len(), 3);
        assert_eq!(moved["unfiled"][0]["responsibilityId"], json!(one));
        assert!(w.under(one).await.is_empty());
        assert_eq!(
            (w.under(two).await.len(), w.under(past).await.len()),
            (3, 3)
        );
        // And back from this one alone. From itself nothing moves.
        for (to, from) in [(one, two), (one, one)] {
            let body = json!({ "items": [item("task", task)], "moveFrom": from });
            let _ = w.put_under(&w.ann, to, body).await.unwrap();
        }
        assert_eq!(w.under(one).await, [task.to_string()]);
        assert_eq!(w.under(two).await.len(), 2);

        let body = json!({ "items": [item("task", task), item("routine", routine)] });
        let gone = w.put_out(&w.ann, one, body).await.unwrap();
        assert_eq!(gone["unfiled"].as_array().unwrap().len(), 1);
        assert!(w.under(one).await.is_empty());
    }

    #[tokio::test]
    async fn only_its_owner_files_and_only_what_they_can_read() {
        let w = World::new().await;
        let duty = w.duty(&w.ann, "Hers", "active").await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let own = w.task("His", "todo", &w.ben, true).await;
        let body = |item: Value| json!({ "items": [item] });
        let off = w.put_under(&w.ann, duty, body(item("task", task))).await;
        assert_eq!(status_of(off), 404);
        w.duties_on().await;

        // Nothing is filed when one of them cannot be read.
        let items = json!([item("task", task), item("task", own)]);
        let done = w.put_under(&w.ann, duty, json!({ "items": items })).await;
        assert_eq!(status_of(done), 404);
        assert!(w.under(duty).await.is_empty());

        for (by, status) in [(&w.ben, 404), (&w.viewer(), 403)] {
            let open = || body(item("task", task));
            assert_eq!(status_of(w.put_under(by, duty, open()).await), status);
            assert_eq!(status_of(w.put_out(by, duty, open()).await), status);
            let new = json!({
                "title": "Do", "mode": "plan_with_me", "assigneeAgentId": w.writer,
            });
            assert_eq!(status_of(w.hand_over(by, duty, new).await), status);
        }
        // An agent that Ann directs files for her, and gives nobody work.
        let agent = w.at_work(task, &w.ann).await;
        let open = || body(item("task", task));
        let _ = w.put_under(&agent, duty, open()).await.unwrap();
        assert_eq!(w.under(duty).await, [task.to_string()]);
        let _ = w.put_out(&agent, duty, open()).await.unwrap();
        assert!(w.under(duty).await.is_empty());
        let new = json!({ "title": "Do", "mode": "plan_with_me", "assigneeAgentId": w.writer });
        assert_eq!(status_of(w.hand_over(&agent, duty, new).await), 403);
        let for_ben = w.at_work(task, &w.ben).await;
        assert_ne!(status_of(w.put_under(&for_ben, duty, open()).await), 200);
        let mut stranger = w.ann.clone();
        if let Actor::Board { memberships, .. } = &mut stranger {
            memberships.clear();
        }
        let open = body(item("task", task));
        assert_eq!(status_of(w.put_under(&stranger, duty, open).await), 404);
        let his = w.duty(&w.ben, "His", "active").await;
        let from = json!({ "items": [item("task", task)], "moveFrom": his });
        assert_eq!(status_of(w.put_under(&w.ann, duty, from).await), 404);
        for bad in [
            json!({ "items": [] }),
            json!({ "items": vec![item("task", task); 51] }),
            json!({ "items": [item("other", task)] }),
            json!({ "items": [item("task", task)], "moveFrom": "some" }),
            json!({ "items": [item("task", task)], "more": 1 }),
        ] {
            assert_eq!(status_of(w.put_under(&w.ann, duty, bad).await), 422);
        }
    }

    #[tokio::test]
    async fn an_agent_gets_a_task_under_it() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let body = |mode: &str| {
            json!({
                "title": " Answer ", "instructions": "Be kind", "mode": mode,
                "assigneeAgentId": w.writer, "projectId": w.project,
            })
        };
        let made = w.hand_over(&w.ann, duty, body("own_from_now_on")).await;
        let made = made.unwrap();
        let issue = &made["issue"];
        assert_eq!(issue["title"], "Answer");
        assert_eq!(issue["status"], "todo");
        assert_eq!(issue["assigneeAgentId"], json!(w.writer));
        let told = issue["description"].as_str().unwrap();
        assert!(told.starts_with("**How to work:** Own this from now on"));
        assert!(told.contains(&format!("`POST /api/responsibilities/{duty}/links`")));
        assert!(told.ends_with("**Instructions:**\n\nBe kind"));
        assert_eq!(w.under(duty).await, [issue["id"].as_str().unwrap()]);
        let store = &w.state.store;
        let row = store.get_responsibility(duty).await.unwrap();
        assert_eq!(row["runByAgentId"], json!(w.writer));
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap();
        assert_eq!(json!(run.issue_id), issue["id"]);
        let works_for: Option<String> =
            sqlx::query_scalar("SELECT responsible_user_id FROM issues WHERE id = ?")
                .bind(run.issue_id.unwrap().to_string())
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(works_for, Some(board_user_id(&w.ann)));

        // What stopped meanwhile gets no task.
        let past = w.duty(&w.ann, "Past", "let_go").await;
        let new = Delegation {
            responsibility: past,
            project: None,
            title: "Late",
            description: "",
            agent: w.writer,
            takes_over: true,
            by: &issue_creator(&w.ann),
        };
        let late = store.delegate_responsibility(w.company, &new).await;
        assert!(matches!(late, Err(StoreError::Conflict(_))));
        assert!(w.under(past).await.is_empty());

        let idea = w.duty(&w.ann, "Idea", "proposed").await;
        assert_eq!(
            status_of(w.hand_over(&w.ann, idea, body("plan_with_me")).await),
            422
        );
        for (wrong, status) in [
            (json!({ "title": " " }), 422),
            (json!({ "mode": "other" }), 422),
            (json!({ "projectId": Uuid::now_v7() }), 404),
            (json!({ "assigneeAgentId": Uuid::now_v7() }), 404),
        ] {
            let mut body = body("plan_with_me");
            for (key, value) in wrong.as_object().unwrap() {
                body[key] = value.clone();
            }
            assert_eq!(status_of(w.hand_over(&w.ann, duty, body).await), status);
        }
        w.run("UPDATE agents SET status = 'terminated'", &[]).await;
        assert_eq!(
            status_of(w.hand_over(&w.ann, duty, body("plan_with_me")).await),
            409
        );
    }

    #[tokio::test]
    async fn its_runs_are_those_of_its_work() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Hers", "active").await;
        let empty = w.ran_for(&w.ann, duty, "").await.unwrap();
        assert_eq!(
            empty.0,
            json!({ "responsibilityId": duty, "runs": [], "limit": 8 })
        );

        let (filed, made) = (
            w.task("Filed", "todo", &w.ann, false).await,
            w.task("Made", "todo", &w.ann, false).await,
        );
        let private = w.task("His", "todo", &w.ben, true).await;
        let other = w.task("Other", "todo", &w.ann, false).await;
        let routine = w.routine().await;
        w.run(
            "INSERT INTO routine_runs (id, company_id, routine_id, source, triggered_at, \
             linked_issue_id, created_at, updated_at) \
             VALUES ('r', ?, ?, 'schedule', '2026-01-01', ?, '2026-01-01', '2026-01-01')",
            &[
                &w.company.to_string(),
                &routine.to_string(),
                &made.to_string(),
            ],
        )
        .await;
        let mut ran = Vec::new();
        for task in [filed, made, private, other] {
            ran.push(w.failed_run(w.writer, Some(task)).await);
        }
        // As if it had been open when it was filed.
        w.run(
            "INSERT INTO responsibility_links (id, company_id, responsibility_id, issue_id, \
             created_at) VALUES ('l', ?, ?, ?, '2026-01-01')",
            &[
                &w.company.to_string(),
                &duty.to_string(),
                &private.to_string(),
            ],
        )
        .await;
        let items = json!([item("task", filed), item("routine", routine)]);
        let body = json!({ "items": items });
        let _ = w.put_under(&w.ann, duty, body).await.unwrap();
        let shown = |answer: &Value| -> Vec<(String, Value)> {
            let runs = answer["runs"].as_array().unwrap().iter();
            runs.map(|run| {
                (
                    run["id"].as_str().unwrap().to_owned(),
                    run["routineId"].clone(),
                )
            })
            .collect()
        };
        let seen = shown(&w.ran_for(&w.ann, duty, "500").await.unwrap());
        assert_eq!(
            seen,
            [
                (ran[1].clone(), json!(routine)),
                (ran[0].clone(), Value::Null),
            ]
        );
        assert_eq!(shown(&w.ran_for(&w.ann, duty, "0").await.unwrap()).len(), 1);

        // Another routine made it again, later. It is only told of when it is
        // under the same responsibility.
        let later = w.routine().await;
        w.run(
            "INSERT INTO routine_runs (id, company_id, routine_id, source, triggered_at, \
             linked_issue_id, created_at, updated_at) \
             VALUES ('r2', ?, ?, 'schedule', '2026-01-02', ?, '2026-01-02', '2026-01-02')",
            &[
                &w.company.to_string(),
                &later.to_string(),
                &made.to_string(),
            ],
        )
        .await;
        let seen = shown(&w.ran_for(&w.ann, duty, "").await.unwrap());
        assert_eq!(seen[0].1, json!(routine));
        let body = json!({ "items": [item("routine", later)] });
        let _ = w.put_under(&w.ann, duty, body).await.unwrap();
        let seen = shown(&w.ran_for(&w.ann, duty, "").await.unwrap());
        assert_eq!(seen[0].1, json!(later));

        // Through a project all its tasks are there, but for private ones.
        let whole = w.duty(&w.ann, "Whole", "active").await;
        let body = json!({ "items": [item("project", w.project)] });
        let _ = w.put_under(&w.ann, whole, body).await.unwrap();
        let there: Vec<_> = shown(&w.ran_for(&w.ann, whole, "").await.unwrap())
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(there.contains(&ran[0]) && there.contains(&ran[3]));
        assert!(!there.contains(&ran[2]));

        // The agent sees it when she directed the run, not when Ben did.
        let agent = w.at_work(other, &w.ann).await;
        assert_eq!(shown(&w.ran_for(&agent, duty, "").await.unwrap()).len(), 2);
        let agent = w.at_work(private, &w.ben).await;
        assert_eq!(status_of(w.ran_for(&agent, duty, "").await), 404);
        // Nor when it works for her on a task of his.
        let agent = w.at_work(private, &w.ann).await;
        assert_eq!(status_of(w.ran_for(&agent, duty, "").await), 403);
        assert_eq!(status_of(w.ran_for(&w.ben, duty, "").await), 404);
        // Nor when it is not trusted.
        let agent = w.at_work(other, &w.ann).await;
        w.distrust().await;
        assert_eq!(status_of(w.ran_for(&agent, duty, "").await), 403);
    }

    #[tokio::test]
    async fn the_local_operator_directs_runs_too() {
        let w = World::new().await;
        w.duties_on().await;
        let mut local = w.ann.clone();
        if let Actor::Board {
            user_id, source, ..
        } = &mut local
        {
            (*user_id, *source) = (Uuid::nil(), BoardSource::LocalImplicit);
        }
        let duty = w.duty(&local, "Theirs", "active").await;
        let hers = w.duty(&w.ann, "Hers", "active").await;
        let task = w.task("Open", "todo", &local, false).await;
        for named in ["local-board", "unknown"] {
            let mut agent = w.at_work(task, &local).await;
            if let Actor::Agent {
                responsible_user_id,
                ..
            } = &mut agent
            {
                *responsible_user_id = named.to_owned();
            }
            assert_eq!(status_of(w.ran_for(&agent, duty, "").await), 200);
            assert_eq!(status_of(w.ran_for(&agent, hers, "").await), 404);
            // A run for everybody is nobody's.
            if let Actor::Agent {
                responsible_user_id,
                ..
            } = &mut agent
            {
                *responsible_user_id = crate::auth::EVERYBODY.to_owned();
            }
            assert_eq!(status_of(w.ran_for(&agent, duty, "").await), 403);
        }
        // Nor does it see it in a run on a task that Ann made, or on one that
        // names nobody, as those from a package and a routine do.
        let other = w.task("Other", "todo", &w.ann, false).await;
        let came = w.task("Came", "todo", &Actor::None, false).await;
        for task in [other, came] {
            let agent = w.at_work(task, &local).await;
            assert_eq!(status_of(w.ran_for(&agent, duty, "").await), 403);
        }
        // Where people sign in there is no local operator.
        let agent = w.at_work(task, &local).await;
        assert_eq!(status_of(w.ran_for(&agent, duty, "").await), 200);
        let config = crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_DEPLOYMENT_MODE" => Some("authenticated".to_owned()),
            "PAPERCLIP_SIGNING_SECRET" => Some("w430-test-signing-secret".to_owned()),
            _ => None,
        });
        let mut state = w.state.clone();
        state.config = config.unwrap();
        let path = Path(duty.to_string());
        let ran = runs(State(state), agent, path, Query(HashMap::new())).await;
        assert_eq!(status_of(ran), 403);
    }

    #[tokio::test]
    async fn a_skill_is_filed_too() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Hers", "active").await;
        let skill = Uuid::now_v7();
        w.run(
            "INSERT INTO company_skills (id, company_id, key, slug, name, created_at, updated_at) \
             VALUES (?, ?, 'company/tidy', 'tidy', 'Tidy', '2026-01-01', '2026-01-01')",
            &[&skill.to_string(), &w.company.to_string()],
        )
        .await;
        let body = |id: Uuid| json!({ "items": [item("skill", id)] });
        let done = w.put_under(&w.ann, duty, body(skill)).await.unwrap();
        assert_eq!(done["filed"][0]["link"]["skillId"], json!(skill));
        let unknown = w.put_under(&w.ann, duty, body(Uuid::now_v7())).await;
        assert_eq!(status_of(unknown), 404);
        let gone = w.put_out(&w.ann, duty, body(skill)).await.unwrap();
        assert_eq!(gone["unfiled"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_log_of_a_dashboard_is_for_its_owner() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Hers", "active").await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let body = json!({ "items": [item("task", task)] });
        let _ = w.put_under(&w.ann, duty, body).await.unwrap();
        let agent = w.at_work(task, &w.ann).await;
        for (by, seen) in [(&w.ann, 1), (&w.ben, 0), (&agent, 0)] {
            let scope = require_read_scope(by).unwrap();
            let log = w.state.store.list_activity(w.company, &scope, 50).await;
            let log = log.unwrap();
            let its = log.iter().filter(|one| one["entityId"] == json!(duty));
            assert_eq!(its.count(), seen);
        }
    }

    #[test]
    fn a_limit_is_read_like_a_number() {
        for (asked, limit_of) in [
            (None, 8),
            (Some("nope"), 8),
            (Some("0"), 1),
            (Some("-3"), 1),
            (Some("3.5"), 3),
            (Some(" 12x"), 12),
            (Some("99999999999999999999"), 20),
        ] {
            assert_eq!(limit(asked), limit_of, "{asked:?}");
        }
    }
}
