//! What an agent may do to tasks that are not its own: change them, make new
//! ones and give them to others.
//!
//! The run of a task speaks for the person whose task it is, and does what is
//! written there. So an agent changes only what is its own to work on or
//! belongs to the person it works for; on everything else it can talk.

use axum::http::StatusCode;
use paperclip_db::StoreError;
use paperclip_domain::{HeartbeatRunStatus, Issue, IssueStatus};
use serde_json::json;
use uuid::Uuid;

use super::trust_preset::{IssueTrustContext, resolve_document_write_source_trust};
use crate::AppState;
use crate::auth::{Actor, EVERYBODY, UNKNOWN_RESPONSIBLE_USER};
use crate::error::ApiError;
use crate::routes_access::person_may;

/// How many times one run may change or talk on other tasks than its own (TS
/// `CROSS_ISSUE_INFLUENCE_LIMIT`), and how many tasks it may make.
const MOST_CHANGES: i64 = 20;
const MOST_CREATED: i64 = 100;

/// The person an agent works for now, if it is one in particular.
fn person_of(actor: &Actor) -> Option<&str> {
    let Actor::Agent {
        responsible_user_id,
        ..
    } = actor
    else {
        return None;
    };
    let person = responsible_user_id.trim();
    let is_nobody = ["", UNKNOWN_RESPONSIBLE_USER, EVERYBODY].contains(&person);
    (!is_nobody).then_some(person)
}

fn refuse_to_reach() -> ApiError {
    ApiError::forbidden(
        "A run that is not trusted can change only its own task and give work to nobody else",
    )
}

/// Refuse what a run without trust may not do to a task.
pub(crate) async fn require_trust(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (task, project): (Uuid, Option<Uuid>),
    refused: fn() -> ApiError,
) -> Result<(), ApiError> {
    let context = IssueTrustContext {
        issue_id: task,
        company_id: company,
        project_id: project,
    };
    let trust = resolve_document_write_source_trust(&state.store, &context, actor).await;
    let trust = trust.map_err(|deny| ApiError::forbidden(deny.detail))?;
    match trust.source_trust {
        Some(_) => Err(refused()),
        None => Ok(()),
    }
}

/// Whether an agent may change this task, which it may read. People may.
pub(crate) async fn may_change(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
) -> Result<(), ApiError> {
    let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    else {
        return Ok(());
    };
    if task.assignee_agent_id == Some(*agent_id) {
        return Ok(());
    }
    let (store, company) = (&state.store, task.company_id);
    let people = store.task_people(company, task.id).await?;
    if people.responsible.as_deref() != person_of(actor) || task.conversation_agent_id.is_some() {
        return Err(ApiError::forbidden(
            "An agent can change only its own tasks and those of the person it works for. \
             Say on the task what should be done instead.",
        ));
    }
    let place = (task.id, task.project_id);
    require_trust(state, actor, company, place, refuse_to_reach).await?;
    // Whoever works on it would not learn of it, and lose what they do.
    let mut is_at_work = task.status == IssueStatus::InProgress && task.assignee_agent_id.is_some();
    for run in [task.checkout_run_id, task.execution_run_id] {
        if let Some(run) = run.filter(|run| Some(*run) != *run_id) {
            is_at_work |= match store.get_run(run).await {
                Ok(run) => run.status == HeartbeatRunStatus::Running,
                Err(StoreError::NotFound(_)) => false,
                Err(err) => return Err(err.into()),
            };
        }
    }
    if is_at_work {
        return Err(ApiError::conflict(
            "Another agent works on this task now. Say on the task what should be done instead.",
        ));
    }
    may_reach(state, actor, company, Some(task.id)).await
}

/// Whether a run can still do something to another task, or make one.
pub(crate) async fn may_reach(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    task: Option<Uuid>,
) -> Result<(), ApiError> {
    let Actor::Agent {
        run_id: Some(run), ..
    } = actor
    else {
        return Ok(());
    };
    let store = &state.store;
    if let Some(task) = task
        && store.get_run(*run).await?.issue_id == Some(task)
    {
        return Ok(());
    }
    let reach = store.reach_of_run(company, *run).await?;
    let (count, most, what) = match task {
        Some(_) => (
            reach.changes,
            MOST_CHANGES,
            "changes of and comments on other tasks",
        ),
        None => (reach.created, MOST_CREATED, "new tasks"),
    };
    if count < most {
        return Ok(());
    }
    Err(ApiError::detailed(
        StatusCode::TOO_MANY_REQUESTS,
        format!("One run can make at most {most} {what}. Go on in the next run."),
        "cross_issue_influence_cap_exceeded",
        json!({ "count": count, "cap": most }),
    ))
}

/// Whether a task can be given to an agent or a person. `task` is the one that
/// is there already, and `project` where it is.
pub(crate) async fn may_give(
    state: &AppState,
    actor: &Actor,
    (company, project): (Uuid, Option<Uuid>),
    task: Option<&Issue>,
    (to_agent, to_person): (Option<Uuid>, Option<&str>),
) -> Result<(), ApiError> {
    let store = &state.store;
    if let Some(agent) = to_agent
        && let Err(why) = store.can_be_given_work(company, agent).await?
    {
        return Err(ApiError::validation(why));
    }
    let Actor::Agent { agent_id, .. } = actor else {
        return Ok(());
    };
    if to_agent == Some(*agent_id) || (to_agent.is_none() && to_person.is_none()) {
        return Ok(());
    }
    let person = person_of(actor);
    if let Some(to) = to_person {
        // Back to whoever wanted it.
        let people = match task {
            Some(task) => store.task_people(company, task.id).await?,
            None => Default::default(),
        };
        if [
            person,
            people.responsible.as_deref(),
            people.creator.as_deref(),
        ]
        .contains(&Some(to))
        {
            return Ok(());
        }
    }
    let id = task.map_or_else(Uuid::nil, |task| task.id);
    require_trust(state, actor, company, (id, project), refuse_to_reach).await?;
    // Whoever has it may read it from then on.
    if task.is_some_and(|task| task.visibility != "open") {
        return Err(ApiError::forbidden(
            "A private task can be given to somebody else only by a person who manages its access",
        ));
    }
    if let Some(person) = person
        && !person_may(store, company, person, "tasks:assign").await?
    {
        return Err(ApiError::forbidden(
            "The person this agent works for may not give tasks to others",
        ));
    }
    if let Some(to) = to_person {
        let member = store.find_membership(company, "user", to).await?;
        if !member.is_some_and(|member| member["status"] == "active") {
            return Err(ApiError::validation("assigneeUserId not found"));
        }
    }
    Ok(())
}
