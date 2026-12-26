//! What an agent may do to tasks that are not its own: change them, make new
//! ones and give them to others.
//!
//! The run of a task speaks for the person whose task it is, and does what is
//! written there. So an agent changes only what is its own to work on or
//! belongs to the person it works for; on everything else it can talk.

use axum::http::StatusCode;
use paperclip_domain::Issue;
use serde_json::json;
use uuid::Uuid;

use super::task_watchdogs;
use super::trust_preset::{IssueTrustContext, resolve_document_write_source_trust};
use crate::AppState;
use crate::auth::{Actor, EVERYBODY, UNKNOWN_RESPONSIBLE_USER};
use crate::error::ApiError;
use crate::routes_access::person_may;
use crate::routes_ai_connections::LOCAL_BOARD;

/// How many times one run may change or talk on other tasks than its own (TS
/// `CROSS_ISSUE_INFLUENCE_LIMIT`), and how many tasks it may make. An agent
/// that calls without a run may do as much in an hour.
pub(crate) const MOST_CHANGES: i64 = 20;
const MOST_CREATED: i64 = 100;
/// How many times agents may hand work on to each other as new tasks until a
/// person says something, and how many tasks for others they may make in an
/// hour for one person. Else agents could keep each other busy without end.
pub(crate) const MOST_HANDED_ON: i64 = 10;
pub(crate) const MOST_FOR_OTHERS: i64 = 200;

/// Whom an agent works for now.
enum Person<'a> {
    One(&'a str),
    /// No one in particular, as where only the operator of the computer is.
    Nobody,
    /// Its run reads what everybody may, and does nothing for anyone.
    Everybody,
}

fn person_of(actor: &Actor) -> Person<'_> {
    let Actor::Agent {
        responsible_user_id,
        ..
    } = actor
    else {
        return Person::Nobody;
    };
    match responsible_user_id.trim() {
        "" | UNKNOWN_RESPONSIBLE_USER | LOCAL_BOARD => Person::Nobody,
        EVERYBODY => Person::Everybody,
        person => Person::One(person),
    }
}

/// Whether what an agent writes there is worked on for nobody else than the
/// person it works for now. `task` is the one, or the one above a new one.
pub(crate) async fn is_for_its_person(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (task, is_new): (Option<Uuid>, bool),
) -> Result<bool, ApiError> {
    let store = &state.store;
    Ok(match (person_of(actor), task) {
        (Person::Everybody, _) => false,
        // A new one belongs to that person.
        (Person::One(_), _) if is_new => true,
        (Person::One(person), Some(task)) => {
            let people = store.task_people(company, task).await?;
            people.responsible.as_deref() == Some(person)
        }
        (Person::One(_), None) => false,
        (Person::Nobody, task) => store.is_nobodys(company, task, actor.run_id()).await?,
    })
}

pub(crate) fn refuse_to_reach() -> ApiError {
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

pub(crate) fn must_end() -> ApiError {
    ApiError::detailed(
        StatusCode::CONFLICT,
        "This run handed off the task and must end its turn",
        "case_handoff_yield_required",
        json!({}),
    )
}

/// Refuse what a run still wants to do to a task that it gave to another agent.
async fn has_not_given_away(
    state: &AppState,
    run: Option<Uuid>,
    task: Uuid,
) -> Result<(), ApiError> {
    if let Some(run) = run
        && state.store.is_given_away(run, task).await?
    {
        return Err(must_end());
    }
    Ok(())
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
    has_not_given_away(state, *run_id, task.id).await?;
    task_watchdogs::may_change(state, actor, task).await?;
    if task.assignee_agent_id == Some(*agent_id) {
        return Ok(());
    }
    let (store, company) = (&state.store, task.company_id);
    let is_theirs = is_for_its_person(state, actor, company, (Some(task.id), false)).await?;
    if !is_theirs || task.conversation_agent_id.is_some() {
        return Err(ApiError::forbidden(
            "An agent can change only its own tasks and those of the person it works for. \
             Say on the task what should be done instead.",
        ));
    }
    let place = (task.id, task.project_id);
    require_trust(state, actor, company, place, refuse_to_reach).await?;
    // Whoever works on it would not learn of it, and lose what they do.
    // A task says that it is in progress also when no run is there any more.
    if store.is_worked_on(company, task.id, *run_id).await?
        || store.is_claimed_by_other(task.id, *agent_id).await?
    {
        return Err(ApiError::conflict(
            "Another agent works on this task now. Say on the task what should be done instead.",
        ));
    }
    may_reach(state, actor, company, Some(task)).await
}

fn refuse_to_act_for_another() -> ApiError {
    ApiError::forbidden(
        "An agent can give others only work of the person it works for. Say on the task who \
         should do it instead.",
    )
}

pub(super) fn too_many(what: String, code: &'static str, (count, most): (i64, i64)) -> ApiError {
    let details = json!({ "count": count, "cap": most });
    ApiError::detailed(StatusCode::TOO_MANY_REQUESTS, what, code, details)
}

const CHANGES: &str = "changes of and comments on other tasks";

fn reached_too_far(run: Option<Uuid>, (count, most): (i64, i64), what: &str) -> ApiError {
    too_many(
        match run {
            Some(_) => format!("One run can make at most {most} {what}. Go on in the next run."),
            None => format!("Without a run, an agent can make at most {most} {what} in an hour."),
        },
        "cross_issue_influence_cap_exceeded",
        (count, most),
    )
}

/// A run did all it may on other tasks than its own.
pub(crate) fn too_many_changes(run: Uuid, count: i64) -> ApiError {
    reached_too_far(Some(run), (count, MOST_CHANGES), CHANGES)
}

/// Whether an agent can still do something to another task, or make one.
pub(crate) async fn may_reach(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    task: Option<&Issue>,
) -> Result<(), ApiError> {
    let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    else {
        return Ok(());
    };
    let store = &state.store;
    if let Some(task) = task {
        has_not_given_away(state, *run_id, task.id).await?;
        let is_at_work_on = match run_id {
            Some(run) => store.get_run(*run).await?.issue_id == Some(task.id),
            None => task.assignee_agent_id == Some(*agent_id),
        };
        if is_at_work_on || store.is_made_by(task.id, *agent_id, *run_id).await? {
            return Ok(());
        }
    }
    let reach = store.reach_of(company, *agent_id, *run_id).await?;
    let (count, most, what) = match task {
        Some(_) => (reach.changes, MOST_CHANGES, CHANGES),
        None => (reach.created, MOST_CREATED, "new tasks"),
    };
    if count < most {
        return Ok(());
    }
    Err(reached_too_far(*run_id, (count, most), what))
}

/// Whether an agent can make so many tasks at once, of which so many are for
/// others. That it can make one of each is asked before.
pub(crate) async fn may_make_many(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    to: &[Option<Uuid>],
) -> Result<(), ApiError> {
    let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    else {
        return Ok(());
    };
    let count = |count: usize| i64::try_from(count).unwrap_or(i64::MAX);
    let reach = state.store.reach_of(company, *agent_id, *run_id).await?;
    let all = reach.created.saturating_add(count(to.len()));
    if all > MOST_CREATED {
        return Err(too_many(
            format!(
                "An agent can make at most {MOST_CREATED} new tasks in one run, or in an hour \
                 without one. With these it would be {all}."
            ),
            "cross_issue_influence_cap_exceeded",
            (reach.created, MOST_CREATED),
        ));
    }
    let for_others = to.iter().flatten().filter(|to| *to != agent_id).count();
    if for_others == 0 {
        return Ok(());
    }
    let person = match person_of(actor) {
        Person::One(person) => Some(person),
        Person::Nobody | Person::Everybody => None,
    };
    let before = state.store.made_for_others(company, person).await?;
    let all = before.saturating_add(count(for_others));
    if all <= MOST_FOR_OTHERS {
        return Ok(());
    }
    Err(too_many(
        format!(
            "Agents can make at most {MOST_FOR_OTHERS} tasks for others in an hour. With these it \
             would be {all}."
        ),
        "agent_tasks_for_others_cap_exceeded",
        (before, MOST_FOR_OTHERS),
    ))
}

/// Refuse to hand work to another agent when agents did so for too long.
async fn may_hand_on(state: &AppState, actor: &Actor, company: Uuid) -> Result<(), ApiError> {
    let store = &state.store;
    if let Some(run) = actor.run_id() {
        let count = store.handed_on(company, run, MOST_HANDED_ON).await?;
        if count >= MOST_HANDED_ON {
            return Err(too_many(
                format!(
                    "Agents handed this work on {count} times without a person. Say on your task \
                     what should happen, and wait for one."
                ),
                "agent_hand_on_cap_exceeded",
                (count, MOST_HANDED_ON),
            ));
        }
    }
    let person = match person_of(actor) {
        Person::One(person) => Some(person),
        Person::Nobody | Person::Everybody => None,
    };
    let count = store.made_for_others(company, person).await?;
    if count < MOST_FOR_OTHERS {
        return Ok(());
    }
    Err(too_many(
        format!("Agents made {count} tasks for others in the last hour. Go on later."),
        "agent_tasks_for_others_cap_exceeded",
        (count, MOST_FOR_OTHERS),
    ))
}

/// The task that is given to somebody.
pub(crate) enum Given<'a> {
    /// One that is there already.
    Task(&'a Issue),
    /// One that is about to be made, below that one.
    New {
        project: Option<Uuid>,
        parent: Option<Uuid>,
    },
}

fn has_somebody(task: &Issue) -> bool {
    task.assignee_agent_id.is_some() || task.assignee_user_id.is_some()
}

/// Whether a task can be given to an agent or a person.
pub(crate) async fn may_give(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    given: Given<'_>,
    (to_agent, to_person): (Option<Uuid>, Option<&str>),
) -> Result<(), ApiError> {
    let store = &state.store;
    if let Some(agent) = to_agent
        && let Err(why) = store.can_be_given_work(company, agent).await?
    {
        return Err(ApiError::validation(why));
    }
    // They could not read it, not even as a task of their own.
    let place = match given {
        Given::Task(task) => Some(task.id),
        Given::New {
            parent: Some(parent),
            ..
        } => Some(parent),
        Given::New { .. } => match actor.run_id() {
            Some(run) => store.task_of_run(company, run).await?,
            None => None,
        },
    };
    let agent = to_agent.map(|id| id.to_string());
    let subjects = [("agent", agent.as_deref()), ("user", to_person)];
    for (kind, subject) in subjects {
        if let (Some(place), Some(subject)) = (place, subject)
            && store.is_shut_out(company, place, (kind, subject)).await?
        {
            return Err(ApiError::validation(
                "This task is in a private channel. Let the assignee into that first.",
            ));
        }
    }
    let Actor::Agent { agent_id, .. } = actor else {
        return Ok(());
    };
    let is_new = matches!(given, Given::New { .. });
    if is_new && to_agent.is_some() && matches!(person_of(actor), Person::Everybody) {
        return Err(refuse_to_act_for_another());
    }
    // Its next run would find somebody to speak for there.
    if let Given::New {
        parent: Some(parent),
        ..
    } = given
        && to_agent.is_some()
        && matches!(person_of(actor), Person::Nobody)
        && store.task_people(company, parent).await? != Default::default()
    {
        return Err(refuse_to_act_for_another());
    }
    if to_agent.is_none() && to_person.is_none() {
        // What nobody has, anybody can take, and does what it says there.
        return match given {
            Given::Task(task) if has_somebody(task) => {
                let place = (task.id, task.project_id);
                require_trust(state, actor, company, place, refuse_to_reach).await
            }
            _ => Ok(()),
        };
    }
    if to_agent == Some(*agent_id) {
        return Ok(());
    }
    let (task, below, project) = match given {
        Given::Task(task) => (Some(task), Some(task.id), task.project_id),
        Given::New { project, parent } => (None, parent, project),
    };
    let is_private = task.is_some_and(|task| task.visibility != "open");
    let person = match person_of(actor) {
        Person::One(person) => Some(person),
        Person::Nobody | Person::Everybody => None,
    };
    if let Some(to) = to_person {
        // Back to whoever wanted it.
        let people = match task {
            Some(task) => store.task_people(company, task.id).await?,
            None => Default::default(),
        };
        let its_people = [people.responsible.as_deref(), people.creator.as_deref()];
        if its_people.contains(&Some(to)) || (!is_private && person == Some(to)) {
            return Ok(());
        }
    }
    let id = task.map_or_else(Uuid::nil, |task| task.id);
    require_trust(state, actor, company, (id, project), refuse_to_reach).await?;
    // Whoever has it may read it from then on.
    if is_private {
        return Err(ApiError::forbidden(
            "A private task can be given to somebody else only by a person who manages its access",
        ));
    }
    // Else the next agent would act for somebody who did not ask for that.
    if !is_for_its_person(state, actor, company, (below, is_new)).await? {
        return Err(refuse_to_act_for_another());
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
        return Ok(());
    }
    may_hand_on(state, actor, company).await
}
