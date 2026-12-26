//! Who is woken when something happens to a task: its agent when it is
//! given, taken up again or talked about, the agents whose tasks it held up,
//! and the agent of the task it was the last part of.
//!
//! None of this fails the change itself, which is saved by then. A run that
//! still waits for the task is not joined by a second one, as it will see
//! everything once it begins; only what people say always gets to a run.
//!
//! When a person gives a task or moves it on, the run speaks for that person:
//! they decide what it is told. The run of a task that others let go on speaks
//! for the person of that task, not for who closed the other: they did not ask
//! for it, and what it does is written by somebody else.

use paperclip_db::fast_responses::FastTurn;
use paperclip_db::idle_runs::SAID_LATER;
use paperclip_db::{StoreError, fmt_time};
use paperclip_domain::{HeartbeatRun, Issue, IssueStatus, now};
use serde_json::{Value, json};
use uuid::Uuid;

use super::task_giving::too_many;
use super::{fast_responses, heartbeat};
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;

/// How many runs a task can have by what agents do, until a person does
/// something about it. Else two that hand it to each other go on for ever.
pub(crate) const MOST_AMONG_AGENTS: i64 = 30;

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
    // Also for who waits for a task to take.
    state.log_bell.ring(task.company_id);
    if let Some(agent) = worker(task) {
        assigned(state, actor, task, agent, "create").await;
    }
}

/// A task somebody changed, which was `before` until then.
pub(crate) async fn changed(state: &AppState, actor: &Actor, before: &Issue, after: &Issue) {
    if before.status != IssueStatus::Done
        && after.status == IssueStatus::Done
        && let Err(err) = state.store.tell_freed(after.company_id, after.id).await
    {
        tracing::warn!(%err, issue = %after.id, "the log does not tell which tasks can begin");
    }
    state.log_bell.ring(after.company_id);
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
    if !is_taken_up {
        return;
    }
    let why = json!({
        "wakeReason": "issue_status_changed",
        "source": "issue.status_change",
        "mutation": "update",
        "from": before.status,
        "to": after.status,
    });
    ask(
        state,
        actor,
        after,
        of_task(after, agent, "automation", why),
    )
    .await;
}

/// Somebody took away what a task had to wait for.
pub(crate) async fn let_go(state: &AppState, actor: &Actor, task: &Issue) {
    state.log_bell.ring(task.company_id);
    let Some(agent) = worker(task) else { return };
    let why = json!({
        "wakeReason": "issue_blockers_resolved",
        "source": "issue.blockers_updated",
        "mutation": "update",
    });
    ask(state, actor, task, of_task(task, agent, "automation", why)).await;
}

/// A task is blocked now, and its agent is named to unblock it.
pub(crate) async fn asked_to_unblock(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    unblock: &Value,
) {
    let agent = worker(task).filter(|agent| unblock["owner"]["agentId"] == json!(agent));
    let Some(agent) = agent else { return };
    let why = json!({
        "wakeReason": "issue_unblock_requested",
        "source": "issue.status_change",
        "mutation": "update",
        "action": unblock["action"],
    });
    ask(state, actor, task, of_task(task, agent, "automation", why)).await;
}

/// Something that was said on a task, which is `task` since then. It was
/// closed or blocked before if that took it up again. `resume` when that was
/// asked for as a new turn, `is_later` when they had it said later: so an
/// agent reminds itself.
pub(crate) async fn commented(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    comment: Uuid,
    (taken_up_from, resume, is_later): (Option<IssueStatus>, bool, bool),
) {
    let Some(agent) = task.assignee_agent_id else {
        return;
    };
    if task.status.is_terminal() {
        return;
    }
    let is_own = matches!(actor, Actor::Agent { agent_id, .. } if *agent_id == agent);
    if is_own && !is_later && !(resume && taken_up_from.is_some()) {
        return;
    }
    if !may_speak_for(state, actor, task, agent).await {
        return;
    }
    let mut why = json!({
        "commentId": comment,
        "wakeReason": "issue_commented",
        "source": "issue.comment",
        "mutation": "comment",
    });
    if is_own && is_later {
        why[SAID_LATER] = json!(true);
    }
    if let Some(from) = taken_up_from {
        why["wakeReason"] = json!("issue_reopened_via_comment");
        why["source"] = json!("issue.comment.reopen");
        why["reopenedFrom"] = json!(from);
    }
    let call = of_task(task, agent, "automation", why);
    // Else agents that talk to each other would start a run for each word.
    if matches!(actor, Actor::Agent { .. }) {
        return send(state, actor, call).await;
    }
    let accepted_at = now();
    // It joins a run that waits for the same person, or gets one of its own.
    let Some(run) = wake(state, actor, call).await else {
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

/// Whether a run on this task may speak for them. Being an administrator does
/// not count there (D82).
pub(crate) async fn may_speak_for(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    agent: Uuid,
) -> bool {
    if !matches!(actor, Actor::Board { .. }) {
        return true;
    }
    let (store, person) = (&state.store, board_user_id(actor));
    let may = store.agent_may_work_for(task.company_id, agent, &person, task.id);
    may.await.unwrap_or_else(|err| {
        tracing::warn!(%err, issue = %task.id, "whom a run may speak for is not known");
        false
    })
}

/// Have an agent work on a task because somebody wants that now.
async fn ask(state: &AppState, actor: &Actor, task: &Issue, mut call: Call) {
    if waits(state, task).await || !may_speak_for(state, actor, task, call.agent).await {
        return;
    }
    if matches!(actor, Actor::Board { .. }) {
        call.why["manualUserWake"] = json!(true);
    }
    send(state, actor, call).await;
}

async fn assigned(state: &AppState, actor: &Actor, task: &Issue, agent: Uuid, mutation: &str) {
    let why = json!({
        "wakeReason": "issue_assigned",
        "source": format!("issue.{mutation}"),
        "mutation": mutation,
    });
    ask(state, actor, task, of_task(task, agent, "assignment", why)).await;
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
            key: Some(closed.key(above)),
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
        Ok(false) if is_among_agents(state, actor, &call).await => {}
        Ok(false) => {
            wake(state, actor, call).await;
        }
        Err(err) => {
            tracing::warn!(%err, issue = %call.task, agent = %call.agent, "agent not woken for a task");
        }
    }
}

/// Whether agents have gone on for so long on a task without a person that this
/// one is not woken by another. Whoever says something there starts it again.
async fn is_among_agents(state: &AppState, actor: &Actor, call: &Call) -> bool {
    let of = (call.company, call.agent, call.task);
    match too_long(state, actor, of, &call.why["wakeReason"]).await {
        Ok(runs) => runs.is_some(),
        Err(err) => {
            tracing::warn!(%err, issue = %call.task, "how long agents go on is not known");
            false
        }
    }
}

/// How many runs a task had without a person, when that is too many for an
/// agent to have another one woken. The log says so then.
async fn too_long(
    state: &AppState,
    actor: &Actor,
    (company, agent, task): (Uuid, Uuid, Uuid),
    why: &Value,
) -> Result<Option<i64>, StoreError> {
    if !matches!(actor, Actor::Agent { .. }) {
        return Ok(None);
    }
    let runs = state.store.runs_without_a_person(company, task).await?;
    if runs < MOST_AMONG_AGENTS {
        return Ok(None);
    }
    let details = json!({
        "agentId": agent,
        "wakeReason": why,
        "runs": runs,
        "cap": MOST_AMONG_AGENTS,
    });
    let (entity, action) = (("issue", task), "issue.wake_held_back");
    note_change(state, actor, company, action, entity, &details).await;
    Ok(Some(runs))
}

/// Refuse an agent to give a task with its case to that other one, when agents
/// did so for too long.
pub(crate) async fn may_go_on(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    to: Uuid,
) -> Result<(), ApiError> {
    let of = (task.company_id, to, task.id);
    match too_long(state, actor, of, &json!("case_handoff")).await? {
        None => Ok(()),
        Some(runs) => Err(too_many(
            format!(
                "This task had {runs} runs without a person. Say on it what should happen, and \
                 wait for one."
            ),
            "agent_run_cap_exceeded",
            (runs, MOST_AMONG_AGENTS),
        )),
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
    store
        .is_run_awaited(call.company, call.agent, call.task)
        .await
}

/// Somebody said something in a chat that is about the task. Tells which run
/// hears it, if one does by itself.
pub(crate) async fn said_in_chat(
    state: &AppState,
    person: &Actor,
    task: &Issue,
    agent: Uuid,
    (comment, delivery): (Uuid, Uuid),
) -> Result<Option<HeartbeatRun>, StoreError> {
    let why = json!({
        "commentId": comment,
        "wakeReason": "external_chat_message",
        "source": paperclip_db::CHAT_WAKE,
        "mutation": "comment",
    });
    let mut call = of_task(task, agent, "automation", why);
    // It is tried again when nobody knows whether this worked.
    call.key = Some(format!("chat-inbound:{delivery}"));
    try_to_wake(state, person, &call).await
}

async fn wake(state: &AppState, actor: &Actor, call: Call) -> Option<HeartbeatRun> {
    match try_to_wake(state, actor, &call).await {
        Ok(run) => run,
        Err(err) => {
            let why = &call.why["wakeReason"];
            tracing::warn!(%err, issue = %call.task, agent = %call.agent, %why, "agent not woken for a task");
            None
        }
    }
}

async fn try_to_wake(
    state: &AppState,
    actor: &Actor,
    call: &Call,
) -> Result<Option<HeartbeatRun>, StoreError> {
    let (kind, who) = match actor {
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::Board { .. } => ("board", board_user_id(actor)),
        Actor::None => return Ok(None),
    };
    let mut payload = call.why.clone();
    payload["issueId"] = json!(call.task);
    let woken = || {
        heartbeat::wake(
            &state.store,
            call.company,
            call.agent,
            Some(call.task),
            call.source,
            &payload,
            call.key.as_deref(),
            Some(kind),
            Some(&who),
        )
    };
    let mut done = woken().await;
    if let Err(StoreError::IssuePaused(gate)) = &done {
        let store = &state.store;
        match store
            .owe_run(call.company, call.agent, call.task, gate)
            .await
        {
            // Made up for when the work goes on.
            Ok(true) => return Ok(None),
            // It went on in between.
            Ok(false) => done = woken().await,
            Err(err) => done = Err(err),
        }
    }
    match done {
        Ok(run) => Ok(Some(run)),
        Err(
            StoreError::NotStartedByOthers
            | StoreError::HasRun { .. }
            | StoreError::HeldBack { .. },
        ) => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use axum::Json;
    use axum::extract::{Path, State};
    use paperclip_db::idle_runs::SAID_LATER;
    use paperclip_db::{StoreError, fmt_time};
    use paperclip_domain::now;
    use serde_json::{Value, json};
    use time::Duration;
    use uuid::Uuid;

    use crate::routes_summary_slots::tests::World;

    impl World {
        /// The run on a task ends well and did nothing.
        async fn does_nothing(&self, task: Uuid) {
            self.on(task).await;
            let ended = fmt_time(now());
            self.run(
                "UPDATE heartbeat_runs SET status = 'succeeded', finished_at = ? \
                 WHERE status = 'running'",
                &[&ended],
            )
            .await;
            self.run(
                "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL",
                &[],
            )
            .await;
        }

        /// Somebody just wants a run on a task.
        async fn wants_a_run(&self, task: Uuid) -> Value {
            let (state, at) = (State(self.state.clone()), Path(self.writer.to_string()));
            let body = Some(Json(json!({ "issueId": task })));
            let asked = crate::routes_core::agent_wakeup(state, self.ann.clone(), at, body);
            asked.await.unwrap().1.0
        }

        /// Another agent wrote on a task. Whether its agent hears of it now.
        async fn hears_an_agent(&self, task: Uuid, more: Value) -> bool {
            let mut why = json!({ "issueId": task, "wakeReason": "issue_commented" });
            for (key, value) in more.as_object().unwrap() {
                why[key] = value.clone();
            }
            let other = Uuid::now_v7().to_string();
            let (store, by) = (&self.state.store, Some("agent"));
            let (company, agent) = (self.company, self.writer);
            let woken = store.enqueue_wakeup(
                company,
                agent,
                Some(task),
                "automation",
                None,
                &why,
                None,
                by,
                Some(&other),
            );
            match woken.await {
                Ok(_) => true,
                Err(StoreError::HeldBack { .. }) => false,
                Err(err) => panic!("{err}"),
            }
        }

        /// A task of the agent on which it did nothing twice.
        async fn is_idle(&self) -> Uuid {
            let new = json!({ "title": "Wait", "assigneeAgentId": self.writer });
            let task = self.files_task(&self.ann, new).await;
            self.does_nothing(task).await;
            self.wants_a_run(task).await;
            self.does_nothing(task).await;
            task
        }
    }

    #[tokio::test]
    async fn an_agent_pauses_where_its_runs_change_nothing() {
        let w = World::new().await;
        let new = json!({ "title": "Wait", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, new).await;
        w.does_nothing(task).await;
        // Once can happen.
        assert_eq!(w.wants_a_run(task).await["status"], "queued");
        w.does_nothing(task).await;
        let told = w.wants_a_run(task).await;
        assert_eq!(told["status"], "skipped", "{told}");
        assert_eq!(told["reason"], "issue_rewake_throttled");
        assert!(told["nextAllowedAt"].as_str().unwrap() > fmt_time(now()).as_str());
        assert!(w.awaits(task).await.is_empty());

        // What a person writes is heard at once.
        let said = w.speaks(&w.ann, task, json!({ "body": "Go on" })).await;
        said.unwrap();
        assert_eq!(w.awaits(task).await, ["issue_commented"]);
        w.does_nothing(task).await;
        // The third time in a row it takes four minutes.
        assert_eq!(w.wants_a_run(task).await["status"], "skipped");
        for (ago, status) in [(3, "skipped"), (5, "queued")] {
            let ended = fmt_time(now() - Duration::minutes(ago));
            w.run("UPDATE heartbeat_runs SET finished_at = ?", &[&ended])
                .await;
            w.run("UPDATE activity_log SET created_at = ?", &[&ended])
                .await;
            assert_eq!(w.wants_a_run(task).await["status"], status, "{ago}");
        }
    }

    #[tokio::test]
    async fn an_agent_does_not_pause_after_it_did_something() {
        let w = World::new().await;
        let task = w.is_idle().await;
        assert_eq!(w.wants_a_run(task).await["status"], "skipped");
        let last = "(SELECT id FROM heartbeat_runs ORDER BY created_at DESC, id DESC LIMIT 1)";
        let sql = format!(
            "UPDATE activity_log SET run_id = {last} \
             WHERE action = 'issue.created' AND entity_id = ?"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(task.to_string())
            .execute(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(w.wants_a_run(task).await["status"], "queued");
    }

    #[tokio::test]
    async fn to_split_a_task_is_to_do_something() {
        let w = World::new().await;
        let task = w.is_idle().await;
        assert!(!w.hears_an_agent(task, json!({})).await);
        let part = json!({ "title": "Part", "parentId": task });
        let part = w.files_task(&w.ann, part).await;
        assert!(!w.hears_an_agent(task, json!({})).await);
        w.run(
            "UPDATE activity_log SET run_id = (SELECT id FROM heartbeat_runs \
             ORDER BY created_at DESC, id DESC LIMIT 1) \
             WHERE action IN ('issue.created', 'issue.child_created') AND entity_id = ?",
            &[&part.to_string()],
        )
        .await;
        assert!(w.hears_an_agent(task, json!({})).await);
    }

    #[tokio::test]
    async fn an_agent_hears_its_reminder_and_what_comes_while_it_works() {
        let w = World::new().await;
        let task = w.is_idle().await;
        assert!(!w.hears_an_agent(task, json!({})).await);
        // The server had it begin by itself, and it asked another one something.
        w.run(
            "UPDATE heartbeat_runs SET status = 'running' WHERE id = (SELECT id \
             FROM heartbeat_runs ORDER BY created_at LIMIT 1)",
            &[],
        )
        .await;
        assert!(w.hears_an_agent(task, json!({})).await);
        w.run(
            "UPDATE heartbeat_runs SET status = 'succeeded' WHERE status = 'running'",
            &[],
        )
        .await;
        assert!(!w.hears_an_agent(task, json!({})).await);
        assert!(w.hears_an_agent(task, json!({ SAID_LATER: true })).await);
    }

    #[tokio::test]
    async fn who_asks_again_and_again_gets_one_run_at_a_time() {
        let w = World::new().await;
        let task = w.is_idle().await;
        let ended = fmt_time(now() - Duration::minutes(3));
        for sql in [
            "UPDATE heartbeat_runs SET finished_at = ?",
            "UPDATE activity_log SET created_at = ?",
        ] {
            w.run(sql, &[&ended]).await;
        }
        // The pause is over.
        assert_eq!(w.wants_a_run(task).await["status"], "queued");
        for _ in 0..2 {
            let told = w.wants_a_run(task).await;
            assert_eq!(told["reason"], "issue_execution_deferred", "{told}");
        }
        w.on(task).await;
        let run = w.state.store.get_issue(task).await.unwrap().checkout_run_id;
        assert_eq!(w.wants_a_run(task).await["executionRunId"], json!(run));
        for _ in 0..2 {
            assert_eq!(w.wants_a_run(task).await["status"], "skipped");
        }
        assert!(w.awaits(task).await.is_empty());
        // Something new came since it began, so one more may follow.
        w.run(
            "UPDATE heartbeat_runs SET started_at = ? WHERE status = 'running'",
            &[&ended],
        )
        .await;
        w.alters(&w.ann, task, json!({ "description": "And this" }))
            .await;
        assert_eq!(w.wants_a_run(task).await["status"], "queued");
        assert_eq!(w.wants_a_run(task).await["status"], "skipped");
        assert_eq!(w.awaits(task).await.len(), 1);
    }
}
