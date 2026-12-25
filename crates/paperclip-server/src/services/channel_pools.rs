//! Hands the ready tasks of a channel to the agent of its pool (P67; TS
//! `services/headless-managed-pool.ts` and `headless-managed-pool-worker.ts`).
//!
//! A task is given by whoever set the pool up, as they would give it
//! themselves: each time it is looked again whether they still could. But the
//! run speaks for the person of the task, who wrote what it is told.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use paperclip_db::StoreError;
use paperclip_db::channel_pools::{ChannelPool, HandedOut};
use paperclip_db::task_claims::{Claimant, Outside, Pool, Whose};
use paperclip_domain::IssueStatus;
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use super::authorization::require_read_scope;
use super::task_giving::{Given, MOST_FOR_OTHERS, MOST_HANDED_ON, may_give};
use super::task_wakes::MOST_AMONG_AGENTS;
use super::trust_preset::{agent_has_standard_trust, takes_any_work};
use crate::AppState;
use crate::auth::{Actor, CameWith};
use crate::error::ApiError;

/// So many tasks of a channel an agent can have at a time.
pub(crate) const MOST_AT_ONCE: u32 = 100;
/// How often all are looked at. What rings the bell is looked at right away.
const LOOK: Duration = Duration::from_secs(15);
/// So many tasks that the agent cannot have are passed over in one look.
const MOST_PASSED: usize = 500;

/// Why nothing is handed out in some channels, as it was last told.
type Held = BTreeMap<Uuid, String>;

/// Whether somebody can have the tasks of a channel handed to this agent.
pub(crate) async fn may_have_it(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    agent: Uuid,
) -> Result<(), ApiError> {
    let store = &state.store;
    actor.require_company(company)?;
    if let Actor::Agent {
        agent_id, run_id, ..
    } = *actor
        && !agent_has_standard_trust(store, company, agent_id, run_id).await?
    {
        return Err(ApiError::forbidden(
            "This agent works with limited trust and cannot have tasks handed out",
        ));
    }
    if let Err(why) = store.can_be_given_work(company, agent).await? {
        return Err(ApiError::validation(why));
    }
    let policies = store.assignment_policies(company, agent, None).await?;
    if !policies.iter().all(takes_any_work) {
        return Err(ApiError::forbidden(
            "Protected or restricted agents cannot be configured as a managed channel pool",
        ));
    }
    Ok(())
}

/// What is refused is an answer here, and not an error.
fn unless_refused(found: Result<(), ApiError>) -> Result<Result<(), String>, ApiError> {
    match found {
        Ok(()) => Ok(Ok(())),
        Err(err) if err.status().is_client_error() => Ok(Err(err.to_string())),
        Err(err) => Err(err),
    }
}

/// Who gives the tasks of this pool, if they still can.
async fn giver(
    state: &AppState,
    pool: &ChannelPool,
) -> Result<Result<(Actor, paperclip_db::resource_visibility::ReadScope), String>, ApiError> {
    let agent = pool.agent.to_string();
    let rules = &pool.rules;
    if !rules.agents.is_empty() && !rules.agents.contains(&agent) {
        return Ok(Err("Its agent is not in allowedAgentIds".to_owned()));
    }
    if !rules.roles.is_empty() && !rules.roles.contains(&pool.role) {
        return Ok(Err(
            "The role of its agent is not in allowedRoles".to_owned()
        ));
    }
    let Ok(came_with) = serde_json::from_str::<CameWith>(&pool.came_with) else {
        return Ok(Err("Who set it up cannot be read any more".to_owned()));
    };
    let actor = match came_with.now(state).await {
        Ok((actor, _limits)) => actor,
        Err(err) if err.status().is_client_error() => return Ok(Err(err.to_string())),
        Err(err) => return Err(err),
    };
    if let Err(why) = unless_refused(may_have_it(state, &actor, pool.company, pool.agent).await)? {
        return Ok(Err(why));
    }
    let scope = require_read_scope(&actor)?;
    // They were put out of it, or it was made private without them.
    let which = paperclip_db::channels::ChannelRef::Id(pool.channel);
    let there = state.store.channel(pool.company, &which, &scope).await?;
    if there.is_none() {
        return Ok(Err("Who set it up may not read it any more".to_owned()));
    }
    Ok(Ok((actor, scope)))
}

/// Whether the agent of the pool can have this task, which is free.
async fn may_go(
    state: &AppState,
    by: &Actor,
    pool: &ChannelPool,
    task: Uuid,
) -> Result<bool, ApiError> {
    let (store, company, agent) = (&state.store, pool.company, pool.agent);
    let policies = store
        .assignment_policies(company, agent, Some(task))
        .await?;
    if !policies.iter().all(takes_any_work) {
        return Ok(false);
    }
    let people = store.task_people(company, task).await?;
    let person = people.responsible.or(people.creator);
    // Else it would speak for somebody who did not ask for that.
    if person.is_none() && !store.is_nobodys(company, Some(task), None).await? {
        return Ok(false);
    }
    let person = person.unwrap_or_default();
    let can_read = store.agent_may_work_for(company, agent, &person, task);
    if !can_read.await? {
        return Ok(false);
    }
    // It gives it back each time, and would get it again without end.
    if store.runs_without_a_person(company, task).await? >= MOST_AMONG_AGENTS {
        return Ok(false);
    }
    // The same with what agents make for each other.
    let made = store.task_made_by(company, task).await?;
    if let Some(run) = made.run
        && store.handed_on(company, run, MOST_HANDED_ON).await? >= MOST_HANDED_ON
    {
        return Ok(false);
    }
    if made.agent.is_some_and(|maker| maker != agent) {
        let person = Some(person.as_str()).filter(|person| !person.is_empty());
        if store.made_for_others(company, person).await? >= MOST_FOR_OTHERS {
            return Ok(false);
        }
    }
    let issue = store.get_issue(task).await?;
    let given = may_give(state, by, company, Given::Task(&issue), (Some(agent), None)).await;
    Ok(unless_refused(given)?.is_ok())
}

/// Hand out what one channel has, as far as its agent has room. Returns how
/// many, or why none are.
async fn hand_out_from(
    state: &AppState,
    pool: &ChannelPool,
) -> Result<Result<usize, String>, ApiError> {
    let store = &state.store;
    if !store.has_room(pool).await? {
        return Ok(Ok(0));
    }
    let (by, scope) = match giver(state, pool).await? {
        Ok(giver) => giver,
        Err(why) => return Ok(Err(why)),
    };
    let nobody = Claimant {
        agent: None,
        user: None,
    };
    let mut ready = Pool {
        statuses: vec![IssueStatus::Todo],
        whose: Whose::Nobodys,
        channels: vec![pool.channel],
        outside: Outside::None,
        project: None,
        labels: Vec::new(),
        with_untrusted: false,
        oldest_first: pool.rules.is_oldest_first,
        skip: BTreeSet::new(),
    };
    let mut count = 0;
    while ready.skip.len() < MOST_PASSED {
        let next = store.free_task(pool.company, &scope, nobody, &ready);
        let Some(task) = next.await? else { break };
        if may_go(state, &by, pool, task).await? {
            match store.hand_out(pool, task).await? {
                HandedOut::Given => {
                    count += 1;
                    continue;
                }
                HandedOut::Enough => break,
                HandedOut::Not => {}
            }
        }
        ready.skip.insert(task);
    }
    Ok(Ok(count))
}

/// Hand out what there is, in one company or in all. Returns how many.
async fn hand_out(
    state: &AppState,
    company: Option<Uuid>,
    held: &mut Held,
) -> Result<usize, StoreError> {
    let mut count = 0;
    for pool in state.store.channel_pools(company).await? {
        let why = match hand_out_from(state, &pool).await {
            Ok(Ok(0)) => None,
            Ok(Ok(some)) => {
                count += some;
                state.log_bell.ring(pool.company);
                None
            }
            Ok(Err(why)) => Some(why),
            // One that goes wrong does not hold up the others.
            Err(err) => Some(format!("It went wrong: {err}")),
        };
        // Else it would be told every few seconds.
        match why {
            None => {
                held.remove(&pool.channel);
            }
            Some(why) if held.get(&pool.channel) == Some(&why) => {}
            Some(why) => {
                tracing::warn!(channel = %pool.channel, %why, "a channel hands out no tasks");
                held.insert(pool.channel, why);
            }
        }
    }
    Ok(count)
}

/// Where something happened, all that rang so far taken together. None is
/// everywhere.
async fn rung(rings: &mut Receiver<Uuid>) -> Option<BTreeSet<Uuid>> {
    let mut all = match rings.recv().await {
        Ok(company) => BTreeSet::from([company]),
        Err(RecvError::Lagged(_)) => return None,
        // The server ends.
        Err(RecvError::Closed) => return std::future::pending().await,
    };
    while let Ok(company) = rings.try_recv() {
        all.insert(company);
    }
    Some(all)
}

/// Hand out tasks as soon as there are some, until the server stops.
pub async fn watch(state: AppState) {
    let mut rings = state.log_bell.listen_to_all();
    let mut tick = tokio::time::interval(LOOK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut held = Held::new();
    loop {
        let companies = tokio::select! {
            () = state.shutdown.cancelled() => return,
            _ = tick.tick() => None,
            companies = rung(&mut rings) => companies,
        };
        let each: Vec<_> = match companies {
            None => vec![None],
            Some(some) => some.into_iter().map(Some).collect(),
        };
        for company in each {
            if let Err(err) = hand_out(&state, company, &mut held).await {
                tracing::error!(%err, "tasks of channels are not handed out");
            }
        }
    }
}
