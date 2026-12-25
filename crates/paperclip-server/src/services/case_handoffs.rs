//! Giving over the cases that somebody handed on (P94; TS
//! `case-handoff-delivery.ts` and `case-handoff-authority.ts`).
//!
//! What was asked for is saved. Here somebody looks every few seconds whether
//! it can be done by now: the run that gave a task away has to end, whoever
//! asked still has to be allowed to, then the new agent is woken.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use paperclip_db::StoreError;
use paperclip_db::case_handoffs::{Handoff, Look, Refused, STILL_RUNS};
use paperclip_db::tree_control::TaskStop;
use paperclip_domain::{Issue, now};
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::heartbeat;
use super::program_scopes::Scopes;
use super::task_giving::{self, Given};
use super::trust_preset::{CASE_TRUST_ERROR, SourceTrustActor, assert_agent_can_write_case};
use crate::AppState;
use crate::auth::{Actor, CameWith};
use crate::error::ApiError;
use crate::routes_cases::{assert_enabled, load_case};
use crate::routes_issues::load_issue;

const EVERY: Duration = Duration::from_secs(5);
const MOST_AT_ONCE: i64 = 25;
/// So long a run that gave its task away has to end by itself.
const TIME_TO_END: time::Duration = time::Duration::minutes(2);

impl From<Refused> for ApiError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Store(err) => err.into(),
            Refused::Missing(what) => Self::not_found(format!("{what} not found")),
            Refused::Invalid(why) => Self::validation(why),
            Refused::Conflict(why) => Self::conflict(why),
            Refused::Forbidden(why) => Self::forbidden(why),
        }
    }
}

/// Refuse a case in which an agent wrote that nobody has to trust: what stands
/// there would be work for others.
pub(crate) async fn require_trusted(
    state: &AppState,
    company: Uuid,
    case: Uuid,
    project: Option<Uuid>,
) -> Result<(), ApiError> {
    let (writers, has_untrusted) = state.store.writers_of_case(case).await?;
    if has_untrusted {
        return Err(ApiError::forbidden(CASE_TRUST_ERROR));
    }
    for agent in writers {
        let writer = SourceTrustActor {
            agent_id: Some(agent),
            run_id: None,
        };
        assert_agent_can_write_case(&state.store, company, project, None, &writer)
            .await
            .map_err(|deny| ApiError::forbidden(deny.detail))?;
    }
    Ok(())
}

/// Whether a run may still ask for this: one that gave its task away has to
/// end. That is asked of every request of a run, so that no address is left
/// out. What it cost and what it has to say about its work it can still tell.
pub(crate) async fn may_ask(
    state: &AppState,
    run: Uuid,
    method: &Method,
    path: &str,
) -> Result<(), ApiError> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }
    let parts: Vec<_> = path.split('/').skip(1).collect();
    match parts.as_slice() {
        // Asked again, it is told what became of it.
        [
            "api",
            "companies",
            _,
            "case-handoffs" | "cost-events" | "agent-commentary",
        ]
        | ["api", "agents", "me", ..] => return Ok(()),
        ["api", ..] => {}
        _ => return Ok(()),
    }
    if state.store.has_given_away(run).await? {
        return Err(task_giving::must_end());
    }
    Ok(())
}

/// Whether somebody may give this task, with its case, to that agent.
pub(crate) async fn may_hand_on(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    to: Uuid,
) -> Result<(), ApiError> {
    // Having it, the agent may read it from then on.
    let is_new = task.assignee_agent_id != Some(to);
    if is_new && matches!(actor, Actor::Board { .. }) && task.visibility != "open" {
        crate::routes_privacy::require_issue_privacy_manager(state, actor, task).await?;
    }
    let given = Given::Task(task);
    task_giving::may_give(state, actor, task.company_id, given, (Some(to), None)).await
}

/// Whoever asked for it, if they still may.
async fn still_may(state: &AppState, handoff: &Handoff) -> Result<(), ApiError> {
    let came_with: CameWith = serde_json::from_str(&handoff.came_with)
        .map_err(|_| ApiError::forbidden("Who asked for this cannot be read any more"))?;
    // A name that goes with the key is no limit here, as when it was asked.
    let (actor, limits) = came_with.now(state).await?;
    if limits.scopes.as_ref().is_some_and(Scopes::is_narrow) {
        return Err(ApiError::forbidden("The key is only for some things now"));
    }
    // It is there, so that they only may not see it any more.
    let hidden = |err: ApiError| match err {
        ApiError::NotFound(_) => {
            ApiError::forbidden("Whoever asked for this cannot read the case or its task any more")
        }
        err => err,
    };
    actor.require_company(handoff.company).map_err(hidden)?;
    let case = load_case(state, &actor, &handoff.case.to_string()).await;
    let case = case.map_err(hidden)?;
    let task = load_issue(state, &actor, handoff.task).await;
    let task = task.map_err(hidden)?;
    let project = case.row["projectId"]
        .as_str()
        .and_then(|id| id.parse().ok());
    require_trusted(state, handoff.company, handoff.case, project).await?;
    match handoff.to {
        Some(to) => may_hand_on(state, &actor, &task, to).await,
        None => Ok(()),
    }
}

/// Wake the agent that has the task now.
async fn wake(state: &AppState, handoff: &Handoff) -> Result<(), ApiError> {
    let Some(to) = handoff.to else {
        return Ok(());
    };
    let why = json!({
        "issueId": handoff.task, "wakeReason": "case_handoff", "mutation": "case_handoff",
        "source": "case_handoff", "caseId": handoff.case, "handoffId": handoff.id,
        "commentId": handoff.comment, "wakeCommentId": handoff.comment,
    });
    let kind = match handoff.actor_kind.as_str() {
        "agent" => "agent",
        _ => "board",
    };
    let key = handoff.wake_key();
    let woken = || {
        heartbeat::wake(
            &state.store,
            handoff.company,
            to,
            Some(handoff.task),
            "assignment",
            &why,
            Some(&key),
            Some(kind),
            Some(&handoff.actor_id),
        )
    };
    let mut done = woken().await;
    if let Err(StoreError::IssuePaused(gate)) = &done {
        let owed = state.store.owe_run(handoff.company, to, handoff.task, gate);
        if owed.await? {
            // Made up for when the work goes on.
            state.store.handoff_delivered(handoff.id).await?;
            state.log_bell.ring(handoff.company);
            return Ok(());
        }
        // It went on in between.
        done = woken().await;
    }
    match done {
        // Those that others do not start look for their tasks themselves.
        Ok(_) | Err(StoreError::NotStartedByOthers) => {
            state.store.handoff_delivered(handoff.id).await?;
            state.log_bell.ring(handoff.company);
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Have a run end that gave its task away a while ago.
async fn end_run(state: &AppState, handoff: &Handoff, at: OffsetDateTime) -> Result<(), ApiError> {
    let asked = OffsetDateTime::parse(&handoff.created_at, &Rfc3339);
    let asked = asked.map_err(|err| ApiError::internal(err.to_string()))?;
    if at - asked < TIME_TO_END {
        return Ok(());
    }
    let (company, task, why) = (handoff.company, handoff.task, TaskStop::Reassigned);
    let stopped = state
        .store
        .stop_run_of_task(company, task, handoff.from, None, why)
        .await?;
    if let Some(run) = stopped {
        heartbeat::signal_cancel(&run);
        tracing::info!(%run, handoff = %handoff.id, "a run that gave its task away was ended");
    }
    Ok(())
}

/// What went wrong, for those who read the history of the case.
fn words(err: &ApiError) -> String {
    match err {
        ApiError::Internal(_) => {
            tracing::error!(%err, "a handoff could not be done");
            "Something went wrong on the server".to_owned()
        }
        ApiError::NotFound(why)
        | ApiError::Conflict(why)
        | ApiError::Unauthorized(why)
        | ApiError::Forbidden(why)
        | ApiError::Validation(why) => why.clone(),
        _ => err.to_string(),
    }
}

/// Whether what went wrong can never be right later.
fn is_over(err: &ApiError) -> bool {
    [
        StatusCode::CONFLICT,
        StatusCode::NOT_FOUND,
        StatusCode::UNPROCESSABLE_ENTITY,
    ]
    .contains(&err.status())
}

/// See to one that is open, as far as it goes now.
pub(crate) async fn see_to(state: &AppState, id: Uuid) -> Result<(), ApiError> {
    let (store, at) = (&state.store, now());
    let (handoff, done) = match store.look_at_handoff(id, at).await? {
        Look::Nothing => return Ok(()),
        Look::Waits(handoff, run) => {
            let ended = end_run(state, &handoff, at).await;
            let why = match ended {
                Ok(()) => format!("Waiting for run {run} to end"),
                Err(err) => words(&err),
            };
            store.handoff_later(id, at, (STILL_RUNS, &why)).await?;
            return Ok(());
        }
        Look::Wakes(handoff) => {
            // Its task is given over: what is wrong now can only be waited for.
            if let Err(err) = wake(state, &handoff).await {
                let why = words(&err);
                store
                    .handoff_later(id, at, ("wake_not_admitted", &why))
                    .await?;
            }
            return Ok(());
        }
        Look::Ready(handoff) => {
            let done = async {
                still_may(state, &handoff).await?;
                Ok::<_, ApiError>(store.settle_handoff(id).await?)
            };
            let done = done.await;
            (handoff, done)
        }
    };
    match done {
        Ok(Some(settled)) if settled.to.is_some() => {
            state.log_bell.ring(settled.company);
            if let Err(err) = wake(state, &settled).await {
                let why = words(&err);
                store
                    .handoff_later(id, at, ("wake_not_admitted", &why))
                    .await?;
            }
        }
        Ok(Some(settled)) => state.log_bell.ring(settled.company),
        // A run began in between.
        Ok(None) => {
            let why = (STILL_RUNS, "Waiting for a run to end");
            store.handoff_later(id, at, why).await?;
        }
        Err(err) if is_over(&err) => {
            store.cancel_handoff(&handoff, &words(&err), None).await?;
        }
        Err(err) => {
            let code = match err.status() {
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => "access_or_admission_blocked",
                _ => "delivery_failed",
            };
            store.handoff_later(id, at, (code, &words(&err))).await?;
        }
    }
    Ok(())
}

/// See to all for which it is time. While cases are off, none is given over.
pub(crate) async fn see_to_due(state: &AppState, at: OffsetDateTime) -> Result<usize, ApiError> {
    match assert_enabled(state).await {
        Ok(()) => {}
        Err(ApiError::NotFound(_)) => return Ok(0),
        Err(err) => return Err(err),
    }
    let due = state.store.due_handoffs(at, MOST_AT_ONCE).await?;
    for id in &due {
        if let Err(err) = see_to(state, *id).await {
            tracing::error!(%id, %err, "a handoff could not be seen to");
        }
    }
    Ok(due.len())
}

pub async fn watch(state: AppState, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(_under_way) = state.drain.wake() else {
            continue;
        };
        if let Err(err) = see_to_due(&state, now()).await {
            tracing::error!(%err, "could not look which cases are to be given over");
        }
    }
}
