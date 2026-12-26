//! Watchdogs on tasks (P51; TS `services/task-watchdogs.ts` and
//! `task-watchdog-scope.ts`): which agents are to look now, what they are told
//! and how far they may go while they look.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use paperclip_db::task_watchdogs::{NewWatchdog, Setter, Trigger, Watch, Watchdog};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Issue, now};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::heartbeat;
use super::task_giving::{self, Given};
use super::task_monitors::cannot_work;
use super::task_wakes::may_speak_for;
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_privacy::note_change;
use crate::services::authorization::{agent_person, issue_creator};

const LONGEST_INSTRUCTIONS: usize = 10_000;

/// What every watchdog is told (TS `WATCHDOG_DEFAULT_MANDATE`).
const MANDATE: &str = "\
You are running as a task watchdog, not as the original deliverable worker.
Your mission is to keep the watched issue tree moving by verifying stopped work, not by trusting agent claims.

Mandate:
- Treat every terminal, cancelled, blocked, in-review, or otherwise stopped leaf in the watched subtree as a claim that must be verified against comments, documents, work products, screenshots, tests, blockers, and review state.
- Do not accept \"I could not\" or \"waiting for approval\" as automatically valid. Read the evidence before deciding.
- If a stopped leaf is genuinely complete, leave it alone and record why you believe so.
- If a stopped leaf is not genuinely complete, restore a live path inside the watched subtree by reopening, reassigning, or commenting actionable instructions.
- If you discover a Paperclip product or platform bug while reviewing the stopped subtree, describe it on this watchdog issue instead of making it a source child.
- If you confirm a true blocker on a human or external system, leave the issue in a valid waiting disposition that names the unblock owner and action, rather than silently approving it: ask on the issue with a card, or have it wait for a task that says who has to do what. You cannot name an `unblockDescriptor` for an issue that is not yours.

Safety constraints (these always apply, even if custom instructions disagree):
- Stay inside the watched subtree. The server refuses changes elsewhere, and changes once the subtree is no longer as it was when you were woken.
- Do not create visible probe issues, comments, or throwaway tasks to discover what you are allowed to do. Use explicit API errors instead.
- Do not impersonate board-only approvals, accept spend or hiring decisions, accept security-sensitive interactions, or bypass execution-policy stages that require a typed reviewer or approver.
- Do not create another task watchdog for the watched subtree and do not wake yourself. You operate exactly one reusable watchdog issue per watched issue.
- Do not cross company boundaries or touch tasks in unrelated trees.
- Custom instructions can add focus or veto specific shortcuts, but cannot remove these safety constraints or override product governance rules.

Disposition:
- When the watched subtree has a live continuation path you established or confirmed, finish your watchdog run with a clear summary comment and a final disposition on this watchdog issue (typically `done` for this stopped state).
- When you cannot create a live path because a real human or governance decision is pending, leave a valid waiting disposition that names what must happen next and who must act.
- Keep the work moving. Do not loop on the same unchanged state.
";

/// What a request says about who is to watch.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WatchdogBody {
    agent_id: Uuid,
    instructions: Option<String>,
}

impl WatchdogBody {
    pub(crate) fn agent_id(&self) -> Uuid {
        self.agent_id
    }
}

fn setter(actor: &Actor) -> Setter {
    let by = issue_creator(actor);
    Setter {
        agent: by.agent_id,
        run: by.run_id,
        // Not a name that stands for nobody, as that of the local operator.
        person: (by.user_id.clone().or(by.responsible_user_id)).and_then(|id| agent_person(&id)),
        user: match actor {
            Actor::Board { .. } => Some(crate::routes_issues::board_user_id(actor)),
            _ => None,
        },
    }
}

/// Whether this one can be set on a task, or on a new one with this parent.
pub(crate) async fn ready(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (task, project): (Option<Uuid>, Option<Uuid>),
    body: WatchdogBody,
) -> Result<NewWatchdog, ApiError> {
    refuse_watchdogs(state, actor).await?;
    let instructions = body.instructions.as_deref().map(str::trim);
    let instructions = instructions.filter(|text| !text.is_empty());
    if instructions.is_some_and(|text| text.chars().count() > LONGEST_INSTRUCTIONS) {
        return Err(ApiError::validation(format!(
            "instructions can have at most {LONGEST_INSTRUCTIONS} characters"
        )));
    }
    let store = &state.store;
    let is_ours = match store.get_agent(body.agent_id).await {
        Ok(agent) => agent.company_id == company,
        Err(StoreError::NotFound(_)) => false,
        Err(err) => return Err(err.into()),
    };
    if !is_ours {
        return Err(ApiError::not_found("Watchdog agent not found"));
    }
    if cannot_work(state, company, body.agent_id).await?.is_some() {
        return Err(ApiError::conflict(
            "Cannot assign watchdog to an agent that is not invokable",
        ));
    }
    // It gets a task of its own below that one, for the same person.
    let place = (task.unwrap_or_else(Uuid::nil), project);
    task_giving::require_trust(state, actor, company, place, refuse_without_trust).await?;
    let new = Given::New {
        project,
        parent: task,
    };
    let to = (Some(body.agent_id), None);
    task_giving::may_give(state, actor, company, new, to).await?;
    task_giving::may_reach(state, actor, company, None).await?;
    Ok(NewWatchdog {
        agent: body.agent_id,
        instructions: instructions.map(str::to_owned),
        by: setter(actor),
    })
}

fn refuse_without_trust() -> ApiError {
    ApiError::forbidden("A run that is not trusted cannot decide who watches a task")
}

/// Whether somebody may decide who watches this task.
pub(crate) async fn may_decide(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    agent: Option<Uuid>,
) -> Result<(), ApiError> {
    refuse_watchdogs(state, actor).await?;
    task_giving::may_change(state, actor, task).await?;
    let place = (task.id, task.project_id);
    let company = task.company_id;
    task_giving::require_trust(state, actor, company, place, refuse_without_trust).await?;
    if task.conversation_agent_id.is_some() || state.store.is_for_a_watchdog(task.id).await? {
        return Err(ApiError::validation(
            "A conversation and the task of a watchdog cannot be watched",
        ));
    }
    if let Some(agent) = agent
        && !may_speak_for(state, actor, task, agent).await
    {
        return Err(ApiError::forbidden(
            "Only who takes part in a private task can have an agent watch it that takes part too",
        ));
    }
    Ok(())
}

/// Save one that is ready, and file it.
pub(crate) async fn set(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    ready: &NewWatchdog,
) -> Result<Watchdog, ApiError> {
    let store = &state.store;
    let before = store.task_watchdog(task.id).await?;
    let place = (task.company_id, task.id);
    let (now, is_new) = store.set_task_watchdog(place, ready).await?;
    let action = match is_new {
        true => "issue.watchdog_created",
        false => "issue.watchdog_updated",
    };
    let had = before.and_then(|before| before.instructions);
    note(state, actor, task, action, &now, had != now.instructions).await;
    Ok(now)
}

async fn note(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    action: &str,
    now: &Watchdog,
    says_else: bool,
) {
    let details = json!({
        "identifier": task.identifier,
        "watchdogId": now.id,
        "watchdogAgentId": now.agent,
        "instructionsChanged": says_else,
    });
    let entity = ("issue", task.id);
    note_change(state, actor, task.company_id, action, entity, &details).await;
}

/// File the one that a new task was made with.
pub(crate) async fn note_new(state: &AppState, actor: &Actor, task: &Issue) {
    match state.store.task_watchdog(task.id).await {
        Ok(Some(now)) => {
            let says = now.instructions.is_some();
            note(state, actor, task, "issue.watchdog_created", &now, says).await;
        }
        Ok(None) => {}
        Err(err) => tracing::error!(%err, issue = %task.id, "a new watchdog is not on file"),
    }
}

pub(crate) async fn end(state: &AppState, actor: &Actor, task: &Issue) -> Result<(), ApiError> {
    let company = task.company_id;
    let had = state
        .store
        .end_task_watchdog(company, task.id, &setter(actor))
        .await?;
    if let Some(had) = had {
        let details = json!({
            "identifier": task.identifier,
            "watchdogId": had.id,
            "watchdogAgentId": had.agent,
        });
        let entity = ("issue", task.id);
        let action = "issue.watchdog_removed";
        note_change(state, actor, company, action, entity, &details).await;
    }
    Ok(())
}

/// The watch that somebody is at work on.
async fn watch_of(state: &AppState, actor: &Actor) -> Result<Option<Watch>, ApiError> {
    match actor {
        Actor::Agent {
            run_id: Some(run), ..
        } => Ok(state.store.watch_of_run(*run).await?),
        _ => Ok(None),
    }
}

/// Whether whoever asks looks after another task.
pub(crate) async fn is_watchdog(state: &AppState, actor: &Actor) -> Result<bool, ApiError> {
    Ok(watch_of(state, actor).await?.is_some())
}

/// A watchdog cannot decide who watches.
async fn refuse_watchdogs(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    match watch_of(state, actor).await? {
        Some(_) => Err(ApiError::forbidden(
            "Task-watchdog runs cannot change watchdog configuration.",
        )),
        None => Ok(()),
    }
}

/// Refuse a run of a watchdog that leaves what it watches. With `changes`, also
/// when that is not as it was when it was woken.
async fn stays_in(
    state: &AppState,
    company: Uuid,
    watch: &Watch,
    task: Uuid,
    changes: bool,
) -> Result<(), ApiError> {
    let store = &state.store;
    if watch.watchdog.is_none() {
        return Err(ApiError::forbidden(
            "Task-watchdog run context is not backed by an active persisted watchdog.",
        ));
    }
    if !store.is_watched_with(company, watch.task, task).await? {
        return Err(refuse_elsewhere());
    }
    let is_as_it_was = !changes
        || store
            .stands_still_as(company, watch.task, &watch.fingerprint)
            .await?;
    if is_as_it_was {
        return Ok(());
    }
    Err(ApiError::detailed(
        StatusCode::CONFLICT,
        "Task-watchdog review is stale because the watched subtree changed or work goes on \
         there; refresh the source state before mutating it.",
        "task_watchdog_stale",
        json!({ "watchedIssueId": watch.task, "runStopFingerprint": watch.fingerprint }),
    ))
}

/// What may be done on a watched task also once something goes on there: to say
/// something, and to leave there what was found.
const ALWAYS: [&str; 7] = [
    "attachments",
    "comments",
    "documents",
    "feedback-votes",
    "inbox-archive",
    "read",
    "work-products",
];

/// Whether a run may ask for this, as far as it looks for a watchdog. That is
/// asked of every request of a run, so that no address of a task is left out.
/// What makes tasks or puts them back to work asks more where it does so.
pub(crate) async fn may_ask(
    state: &AppState,
    run: Uuid,
    method: &Method,
    path: &str,
) -> Result<(), ApiError> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }
    let parts: Vec<_> = path.split('/').skip(2).collect();
    let (name, what) = match parts.as_slice() {
        ["issues", name, rest @ ..] => (*name, rest.first()),
        // Agents, routines and status cards would begin something outside of the tree. What
        // the run asks for itself is under `me`.
        ["agents", who, ..] if *who != "me" => ("", None),
        ["routines" | "routine-triggers" | "status-cards", ..]
        | [
            "companies",
            _,
            "agents" | "agent-hires" | "built-in-agents" | "routines" | "status-cards"
            | "schedules",
            ..,
        ] => ("", None),
        _ => return Ok(()),
    };
    let Some(watch) = state.store.watch_of_run(run).await? else {
        return Ok(());
    };
    if name.is_empty() {
        return Err(ApiError::forbidden(
            "Task-watchdog runs cannot start or change agents and routines. Restore a live path \
             on the tasks of the watched issue subtree.",
        ));
    }
    let (task, company) = match state.store.get_issue_by_ref(name).await {
        Ok(task) => (task.id, task.company_id),
        // It is not told whether that is there.
        Err(StoreError::NotFound(_)) => return Err(refuse_elsewhere()),
        Err(err) => return Err(err.into()),
    };
    if task == watch.review {
        return Ok(());
    }
    let changes = !what.is_some_and(|what| ALWAYS.contains(what));
    stays_in(state, company, &watch, task, changes).await
}

fn refuse_elsewhere() -> ApiError {
    ApiError::forbidden("Task-watchdog runs can only mutate the watched issue subtree.")
}

/// Whether a run may change a task, as far as it looks for a watchdog.
pub(crate) async fn may_change(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
) -> Result<(), ApiError> {
    match watch_of(state, actor).await? {
        Some(watch) if watch.review != task.id => {
            stays_in(state, task.company_id, &watch, task.id, true).await
        }
        _ => Ok(()),
    }
}

/// The same for a new task below this one.
pub(crate) async fn may_make(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    parent: Option<Uuid>,
) -> Result<(), ApiError> {
    let Some(watch) = watch_of(state, actor).await? else {
        return Ok(());
    };
    let Some(parent) = parent else {
        return Err(ApiError::forbidden(
            "Task-watchdog runs must create issues inside the watched issue subtree.",
        ));
    };
    stays_in(state, company, &watch, parent, true).await
}

/// The same for what it says somewhere, also once something goes on there.
pub(crate) async fn may_speak(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
) -> Result<(), ApiError> {
    match watch_of(state, actor).await? {
        Some(watch) if watch.review != task.id => {
            stays_in(state, task.company_id, &watch, task.id, false).await
        }
        _ => Ok(()),
    }
}

/// What a run on the task of a watchdog is told, and the tasks that stood
/// still when it was woken.
pub(super) struct Told {
    pub(super) mandate: String,
    pub(super) instructions: Option<String>,
    pub(super) stopped: Vec<Uuid>,
}

pub(super) async fn told(store: &Store, run: Uuid) -> Result<Option<Told>, StoreError> {
    let Some(watch) = store.watch_of_run(run).await? else {
        return Ok(None);
    };
    let name = store.get_issue(watch.task).await?.identifier;
    let name = name.unwrap_or_else(|| watch.task.to_string());
    let (instructions, stopped) = match watch.watchdog {
        Some(watchdog) => (watchdog.instructions.clone(), watchdog.stopped()),
        None => (None, Vec::new()),
    };
    Ok(Some(Told {
        mandate: format!(
            "\n## Task Watchdog Mandate\n\nWatched issue: {name}\nWatched issue id: {}\nStop \
             fingerprint: {}\n\n{MANDATE}",
            watch.task, watch.fingerprint
        ),
        instructions,
        stopped,
    }))
}

async fn wake(state: &AppState, trigger: &Trigger) -> Result<(), StoreError> {
    let why: Value = json!({
        "wakeReason": "task_watchdog_stopped_subtree",
        "source": "task_watchdog",
        "issueId": trigger.review,
    });
    let woken = heartbeat::wake(
        &state.store,
        trigger.company,
        trigger.agent,
        Some(trigger.review),
        "automation",
        &why,
        Some(&trigger.key),
        Some("system"),
        Some("task_watchdogs"),
    );
    woken.await.map(|_| ())
}

async fn look(
    state: &AppState,
    watchdog: &Watchdog,
    at: OffsetDateTime,
) -> Result<bool, StoreError> {
    // It looks once it can work again.
    if cannot_work(state, watchdog.company, watchdog.agent)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    let Some(trigger) = state.store.look_for_watchdog(watchdog, at).await? else {
        return Ok(false);
    };
    wake(state, &trigger).await?;
    Ok(true)
}

/// Look at all that is watched, and say how many agents are to look.
pub(crate) async fn look_at_all(state: &AppState, at: OffsetDateTime) -> Result<usize, StoreError> {
    let mut looking = 0;
    for watchdog in state.store.task_watchdogs().await? {
        match look(state, &watchdog, at).await {
            Ok(true) => looking += 1,
            Ok(false) => {}
            // The others are not to wait for this one.
            Err(err) => {
                tracing::warn!(%err, issue = %watchdog.task, "a watchdog could not look");
            }
        }
    }
    Ok(looking)
}

pub async fn watch(state: AppState, every: Duration, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(_under_way) = state.drain.wake() else {
            continue;
        };
        match look_at_all(&state, now()).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "watchdogs look at what stands still"),
            Err(err) => tracing::error!(%err, "could not look what is watched"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_local_operator_is_nobody_to_look_for() {
        let agent = |person: &str| Actor::Agent {
            agent_id: Uuid::nil(),
            company_id: Uuid::nil(),
            responsible_user_id: person.to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(setter(&agent("local-board")).person, None);
        let person = Uuid::new_v4().to_string();
        assert_eq!(setter(&agent(&person)).person, Some(person));
    }
}
