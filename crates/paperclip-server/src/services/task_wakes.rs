//! Who is woken when something happens to a task: its agent when it is
//! given, taken up again or talked about, the agents whose tasks it held up,
//! and the agent of the task it was the last part of.
//!
//! None of this fails the change itself, which is saved by then. A run that
//! still waits for the task is not joined by a second one, as it will see
//! everything once it begins.

use paperclip_db::fast_responses::FastTurn;
use paperclip_db::{StoreError, fmt_time};
use paperclip_domain::{HeartbeatRun, Issue, IssueStatus, now};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{fast_responses, heartbeat};
use crate::AppState;
use crate::auth::Actor;
use crate::routes_issues::board_user_id;

/// Why an agent is woken for a task.
struct Call {
    company: Uuid,
    agent: Uuid,
    task: Uuid,
    source: &'static str,
    /// Without the task, which is added.
    why: Value,
    key: Option<String>,
}

/// For whom the agent of a task can work now, if there is one.
fn worker(task: &Issue) -> Option<Uuid> {
    let rests = task.status == IssueStatus::Backlog || task.status.is_terminal();
    task.assignee_agent_id.filter(|_| !rests)
}

/// A new task.
pub(crate) async fn created(state: &AppState, actor: &Actor, task: &Issue) {
    if let Some(agent) = worker(task) {
        assigned(state, actor, task, agent, "create").await;
    }
}

/// A task somebody changed, which was `before` until then.
pub(crate) async fn changed(state: &AppState, actor: &Actor, before: &Issue, after: &Issue) {
    if let Err(err) = tell_others(state, actor, before, after).await {
        tracing::warn!(%err, issue = %after.id, "nobody was woken for what a change of a task means");
    }
    let Some(agent) = worker(after) else { return };
    let is_given = before.assignee_agent_id != after.assignee_agent_id
        || before.assignee_user_id != after.assignee_user_id;
    if is_given {
        return assigned(state, actor, after, agent, "update").await;
    }
    let is_person = matches!(actor, Actor::Board { .. });
    let is_taken_up = match (before.status, after.status) {
        (from, to) if from == to => false,
        (IssueStatus::Backlog, _) => true,
        (IssueStatus::Blocked | IssueStatus::Done | IssueStatus::Cancelled, IssueStatus::Todo) => {
            true
        }
        // Else its agent would wake itself by taking its work back.
        (IssueStatus::InReview, IssueStatus::Todo) => is_person,
        _ => false,
    };
    if !is_taken_up || waits(state, after).await {
        return;
    }
    let why = json!({
        "wakeReason": "issue_status_changed",
        "source": "issue.status_change",
        "mutation": "update",
        "from": before.status,
        "to": after.status,
    });
    send(state, actor, of_task(after, agent, "automation", why)).await;
}

/// Something that was said on a task, which is `task` since then. It was
/// closed or blocked before if that took it up again.
pub(crate) async fn commented(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    comment: Uuid,
    taken_up_from: Option<IssueStatus>,
) {
    let Some(agent) = task.assignee_agent_id else {
        return;
    };
    if task.status.is_terminal() {
        return;
    }
    let is_own = matches!(actor, Actor::Agent { agent_id, .. } if *agent_id == agent);
    if is_own && taken_up_from.is_none() {
        return;
    }
    // The run would speak for them, and being an administrator does not
    // count there (D82).
    if matches!(actor, Actor::Board { .. }) {
        let (store, person) = (&state.store, board_user_id(actor));
        let may = store.agent_may_work_for(task.company_id, agent, &person, task.id);
        match may.await {
            Ok(true) => {}
            Ok(false) => return,
            Err(err) => {
                tracing::warn!(%err, issue = %task.id, "agent not woken for a comment");
                return;
            }
        }
    }
    let mut why = json!({
        "commentId": comment,
        "wakeReason": "issue_commented",
        "source": "issue.comment",
        "mutation": "comment",
    });
    if let Some(from) = taken_up_from {
        why["wakeReason"] = json!("issue_reopened_via_comment");
        why["source"] = json!("issue.comment.reopen");
        why["reopenedFrom"] = json!(from);
    }
    let accepted_at = now();
    // Each comment goes to a run, one that waits for the same person too.
    let run = wake(state, actor, of_task(task, agent, "automation", why)).await;
    let (Some(run), Actor::Board { .. }) = (run, actor) else {
        return;
    };
    if fmt_time(run.created_at) >= fmt_time(accepted_at) {
        let turn = FastTurn {
            company: task.company_id,
            issue: task.id,
            comment: Some(comment),
            agent,
            run: run.id,
            person: board_user_id(actor),
            accepted_at,
        };
        fast_responses::acknowledge(state, actor, turn);
    }
}

async fn assigned(state: &AppState, actor: &Actor, task: &Issue, agent: Uuid, mutation: &str) {
    if waits(state, task).await {
        return;
    }
    let why = json!({
        "wakeReason": "issue_assigned",
        "source": format!("issue.{mutation}"),
        "mutation": mutation,
    });
    send(state, actor, of_task(task, agent, "assignment", why)).await;
}

/// Whether a task waits for others. Its agent is woken once they are done.
async fn waits(state: &AppState, task: &Issue) -> bool {
    let waits = state.store.waits_for_tasks(task.company_id, task.id).await;
    waits.unwrap_or_else(|err| {
        tracing::warn!(%err, issue = %task.id, "what a task waits for is not known");
        false
    })
}

/// Wake the agents of the tasks this change lets go on.
async fn tell_others(
    state: &AppState,
    actor: &Actor,
    before: &Issue,
    after: &Issue,
) -> Result<(), StoreError> {
    let (store, company) = (&state.store, after.company_id);
    let freed = |task: paperclip_db::task_wakes::FreedTask, source: &str, at: Option<&str>| {
        let why = json!({
            "wakeReason": "issue_blockers_resolved",
            "source": source,
            "blockerIssueIds": task.blockers,
        });
        Call {
            company,
            agent: task.agent,
            task: task.id,
            source: "automation",
            why,
            key: Some(task.key(at)),
        }
    };
    if before.status != IssueStatus::Done && after.status == IssueStatus::Done {
        for task in store.tasks_freed_by(company, after.id).await? {
            let mut call = freed(task, "issue.blockers_resolved", None);
            call.why["resolvedBlockerIssueId"] = json!(after.id);
            send(state, actor, call).await;
        }
    }
    // Blocked by tasks that are done already, so that nothing would ever wake
    // its agent. One that blocks its own task waits for something else.
    let is_given = before.assignee_agent_id != after.assignee_agent_id;
    let by_itself = matches!(actor, Actor::Agent { agent_id, .. }
        if Some(*agent_id) == after.assignee_agent_id);
    let is_blocked = after.status == IssueStatus::Blocked;
    if is_blocked
        && (before.status != IssueStatus::Blocked || is_given)
        && (is_given || !by_itself)
        && let Some(task) = store.freed_task(company, after.id).await?
    {
        let at = fmt_time(after.updated_at);
        let call = freed(task, "issue.blockers_restored", Some(&at));
        send(state, actor, call).await;
    }
    if let Some(above) = after.parent_id
        && !before.status.is_terminal()
        && after.status.is_terminal()
        && let Some(closed) = store.closed_parts(company, above).await?
    {
        // Only which they are: not everyone who reads the task reads them.
        let why = json!({
            "wakeReason": "issue_children_completed",
            "source": "issue.children_completed",
            "completedChildIssueId": after.id,
            "childIssueIds": closed.parts,
        });
        let call = Call {
            company,
            agent: closed.agent,
            task: above,
            source: "automation",
            why,
            key: None,
        };
        send(state, actor, call).await;
    }
    Ok(())
}

fn of_task(task: &Issue, agent: Uuid, source: &'static str, why: Value) -> Call {
    Call {
        company: task.company_id,
        agent,
        task: task.id,
        source,
        why,
        key: None,
    }
}

/// Wake an agent, unless a run of it is there that knows or will see it.
async fn send(state: &AppState, actor: &Actor, call: Call) {
    match is_seen(state, actor, &call).await {
        Ok(true) => {}
        Ok(false) => {
            wake(state, actor, call).await;
        }
        Err(err) => {
            tracing::warn!(%err, issue = %call.task, agent = %call.agent, "agent not woken for a task");
        }
    }
}

async fn is_seen(state: &AppState, actor: &Actor, call: &Call) -> Result<bool, StoreError> {
    let store = &state.store;
    if let Actor::Agent {
        agent_id,
        run_id: Some(run),
        ..
    } = actor
        && *agent_id == call.agent
    {
        // What a run does to its own task it knows.
        let run = store.get_run(*run).await?;
        let is_live = run.status == paperclip_domain::HeartbeatRunStatus::Running;
        if is_live && run.issue_id == Some(call.task) {
            return Ok(true);
        }
    }
    let queued = store.queued_run_for(call.company, call.agent, call.task);
    Ok(queued.await?.is_some())
}

async fn wake(state: &AppState, actor: &Actor, call: Call) -> Option<HeartbeatRun> {
    let (kind, who) = match actor {
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::Board { .. } => ("board", board_user_id(actor)),
        Actor::None => return None,
    };
    let mut payload = call.why;
    payload["issueId"] = json!(call.task);
    let woken = heartbeat::wake(
        &state.store,
        call.company,
        call.agent,
        Some(call.task),
        call.source,
        &payload,
        call.key.as_deref(),
        Some(kind),
        Some(&who),
    );
    match woken.await {
        Ok(run) => Some(run),
        // Kept, and sent when the work goes on.
        Err(StoreError::IssuePaused(_)) => None,
        Err(err) => {
            let why = &payload["wakeReason"];
            tracing::warn!(%err, issue = %call.task, agent = %call.agent, %why, "agent not woken for a task");
            None
        }
    }
}
