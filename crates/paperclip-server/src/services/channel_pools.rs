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

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::World;

    /// A company with a key of Ann, whose channel `jobs` goes to an agent.
    struct Shop {
        w: World,
        ann: String,
        jobs: String,
    }

    impl Shop {
        async fn new(most: u32) -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let mut shop = Self {
                w,
                ann,
                jobs: String::new(),
            };
            let pool = json!({ "agentId": shop.w.writer, "maxConcurrency": most });
            let new = json!({ "path": "jobs", "queueConfig": { "managedPool": pool } });
            let made = shop.asks("POST", "", new).await;
            assert_eq!(made.0, 201, "{}", made.1);
            assert_eq!(made.1["queueConfig"]["managedPool"], pool);
            shop.jobs = made.1["id"].as_str().unwrap().to_owned();
            shop
        }

        async fn asks(&self, how: &str, more: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/channels{more}", self.w.company);
            asks(&self.w, Some(&self.ann), (how, &at), body).await
        }

        async fn sets(&self, mut change: Value) -> (u16, Value) {
            change["channel"] = json!("jobs");
            self.asks("PATCH", "", change).await
        }

        /// A task that is ready in the channel.
        async fn files(&self, title: &str, by: &Actor) -> Uuid {
            let task = self.w.task(title, "todo", by, false).await;
            let sql = "UPDATE issues SET channel_id = ? WHERE id = ?";
            self.w.run(sql, &[&self.jobs, &task.to_string()]).await;
            task
        }

        async fn hands_out(&self) -> usize {
            let mut held = Held::new();
            let company = Some(self.w.company);
            hand_out(&self.w.state, company, &mut held).await.unwrap()
        }

        async fn has(&self, task: Uuid) -> bool {
            let issue = self.w.state.store.get_issue(task).await.unwrap();
            issue.assignee_agent_id == Some(self.w.writer)
        }

        async fn set(&self, sql: &'static str, task: Uuid) {
            self.w.run(sql, &[&task.to_string()]).await;
        }
    }

    #[tokio::test]
    async fn ready_tasks_go_to_the_agent_as_far_as_it_has_room() {
        let s = Shop::new(1).await;
        let first = s.files("First", &s.w.ann).await;
        let urgent = s.files("Urgent", &s.w.ben).await;
        s.set(
            "UPDATE issues SET priority = 'critical' WHERE id = ?",
            urgent,
        )
        .await;
        assert_eq!(s.hands_out().await, 1);
        assert!(s.has(urgent).await && !s.has(first).await);
        // The run speaks for Ben, who wrote what it is told.
        let person: Option<String> = sqlx::query_scalar(
            "SELECT responsible_user_id FROM heartbeat_runs WHERE issue_id = ? AND status = 'queued'",
        )
        .bind(urgent.to_string())
        .fetch_one(s.w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(person, Some(board_user_id(&s.w.ben)));
        let last: String =
            sqlx::query_scalar("SELECT type FROM board_events ORDER BY seq DESC LIMIT 1")
                .fetch_one(s.w.state.store.pool())
                .await
                .unwrap();
        assert_eq!(last, "task.assigned");

        assert_eq!(s.hands_out().await, 0);
        s.set("UPDATE issues SET status = 'done' WHERE id = ?", urgent)
            .await;
        assert_eq!(s.hands_out().await, 1);
        assert!(s.has(first).await);

        let more = [
            s.files("Third", &s.w.ann).await,
            s.files("Fourth", &s.w.ann).await,
        ];
        let pool = json!({ "agent": "@Summarizer", "maxConcurrency": 3 });
        let told = s.sets(json!({ "managedPool": pool })).await;
        assert_eq!(told.0, 200, "{}", told.1);
        assert_eq!(s.hands_out().await, 2);
        assert!(s.has(more[0]).await && s.has(more[1]).await);
    }

    #[tokio::test]
    async fn some_tasks_are_passed_over() {
        let s = Shop::new(100).await;
        let ann = &s.w.ann;
        for spoil in [
            "UPDATE issues SET source_trust = '{\"level\":\"untrusted\"}' WHERE id = ?",
            "UPDATE issues SET status = 'backlog' WHERE id = ?",
            "UPDATE issues SET channel_id = NULL WHERE id = ?",
            "UPDATE issues SET hidden_at = '2026-01-01T00:00:00.000Z' WHERE id = ?",
            "UPDATE issues SET execution_policy = \
             '{\"authorizationPolicy\":{\"assignmentPolicy\":{\"mode\":\"protected\"}}}' WHERE id = ?",
        ] {
            let task = s.files("Not this", ann).await;
            s.set(spoil, task).await;
            assert_eq!(s.hands_out().await, 0, "{spoil}");
        }
        // Neither Ann nor the agent could read it.
        let private = s.w.task("Private", "todo", &s.w.ben, true).await;
        let sql = "UPDATE issues SET channel_id = ? WHERE id = ?";
        s.w.run(sql, &[&s.jobs, &private.to_string()]).await;
        assert_eq!(s.hands_out().await, 0);

        // What it gives back each time does not go round for ever.
        let task = s.files("Hard", ann).await;
        let mut count = 0;
        while s.hands_out().await == 1 {
            count += 1;
            assert!(count <= MOST_AMONG_AGENTS);
            s.w.end_runs().await;
            s.set(
                "UPDATE issues SET assignee_agent_id = NULL WHERE id = ?",
                task,
            )
            .await;
        }
        assert_eq!(count, MOST_AMONG_AGENTS);
    }

    #[tokio::test]
    async fn it_ends_with_the_right_to_give_tasks() {
        let s = Shop::new(100).await;
        let task = s.files("One", &s.w.ann).await;
        for (stop, go) in [
            (
                "UPDATE agents SET status = 'paused'",
                "UPDATE agents SET status = 'idle'",
            ),
            (
                "UPDATE channels SET archived_at = '2026-01-01T00:00:00.000Z'",
                "UPDATE channels SET archived_at = NULL",
            ),
            (
                "UPDATE channels SET visibility = 'private'",
                "UPDATE channels SET visibility = 'open'",
            ),
            (
                "UPDATE company_memberships SET status = 'archived' WHERE principal_type = 'user'",
                "UPDATE company_memberships SET status = 'active' WHERE principal_type = 'user'",
            ),
            (
                "UPDATE board_api_keys SET revoked_at = '2026-01-01T00:00:00.000Z'",
                "UPDATE board_api_keys SET revoked_at = NULL",
            ),
        ] {
            s.w.run(stop, &[]).await;
            assert_eq!(s.hands_out().await, 0, "{stop}");
            s.w.run(go, &[]).await;
        }
        for rules in [
            json!({ "allowedRoles": ["designer"] }),
            json!({ "allowedRoles": [], "allowedAgentIds": [Uuid::new_v4()] }),
        ] {
            let told = s.sets(json!({ "queueConfig": rules })).await;
            assert_eq!(told.0, 200, "{}", told.1);
            assert!(told.1["queueConfig"]["managedPool"].is_object());
            assert_eq!(s.hands_out().await, 0, "{rules}");
        }
        let told = s.sets(json!({ "queueConfig": { "allowedAgentIds": [] } }));
        assert_eq!(told.await.0, 200);
        assert_eq!(s.hands_out().await, 1);
        assert!(s.has(task).await);

        for none in [
            json!({ "managedPool": null }),
            json!({ "queueConfig": null }),
        ] {
            let told = s.sets(none).await;
            assert_eq!(told.0, 200, "{}", told.1);
            assert!(told.1["queueConfig"].get("managedPool").is_none());
            s.files("More", &s.w.ann).await;
            assert_eq!(s.hands_out().await, 0);
            let pool = json!({ "agent": s.w.writer, "maxConcurrency": 100 });
            assert_eq!(s.sets(json!({ "managedPool": pool })).await.0, 200);
            assert_eq!(s.hands_out().await, 1);
        }
    }

    #[tokio::test]
    async fn who_can_have_tasks_handed_out_to_whom() {
        let s = Shop::new(1).await;
        let pool = json!({ "managedPool": { "agent": s.w.writer } });
        for (wrong, status) in [
            (json!({ "agent": s.w.writer, "maxConcurrency": 0 }), 422),
            (json!({ "agent": s.w.writer, "maxConcurrency": 101 }), 422),
            (json!({ "agent": s.w.writer, "more": 1 }), 422),
            (json!({ "agent": "nobody" }), 404),
            (json!({ "agent": Uuid::new_v4() }), 404),
        ] {
            let told = s.sets(json!({ "managedPool": wrong })).await;
            assert_eq!(told.0, status, "{wrong}: {}", told.1);
        }
        let policy = |policy: Value| json!({ "authorizationPolicy": policy }).to_string();
        let writer = s.w.writer.to_string();
        let sql = "UPDATE agents SET permissions = ? WHERE id = ?";
        let closed = policy(json!({ "protectedAgent": { "blockAssignment": true } }));
        s.w.run(sql, &[&closed, &writer]).await;
        assert_eq!(s.sets(pool.clone()).await.0, 403);
        s.w.run(sql, &["{}", &writer]).await;
        assert_eq!(s.sets(pool.clone()).await.0, 200);

        // Whoever may only file cannot have an agent work on it.
        let limits = json!({ "actions": ["post", "read"] });
        let poster = s.w.limited_key(Some(limits), None).await;
        let at = format!("/api/companies/{}/channels", s.w.company);
        let queue = json!({ "managedPool": { "agentId": s.w.writer, "maxConcurrency": 1 } });
        let new = json!({ "path": "mine", "queueConfig": queue });
        let told = asks(&s.w, Some(&poster), ("POST", &at), new).await;
        assert_eq!(told.0, 403, "{}", told.1);

        // Its agent has to be in a private channel.
        let new = json!({ "path": "closed", "visibility": "private", "queueConfig": queue });
        assert_eq!(s.asks("POST", "", new.clone()).await.0, 403);
        let bare = json!({ "path": "closed", "visibility": "private" });
        assert_eq!(s.asks("POST", "", bare).await.0, 201);
        let member = json!({ "channel": "closed", "agent": s.w.writer });
        assert_eq!(s.asks("POST", "/members", member).await.0, 201);
        let told = s.asks("POST", "", new).await;
        assert_eq!(told.0, 201, "{}", told.1);
    }

    #[test]
    fn a_policy_can_keep_work_away() {
        for (policy, takes) in [
            (json!({}), true),
            (json!({ "assignmentPolicy": {} }), true),
            (
                json!({ "agentVisibility": { "mode": "discoverable" } }),
                true,
            ),
            (json!({ "agentVisibility": { "mode": "private" } }), false),
            (json!({ "agentVisibility": { "mode": "new" } }), false),
            (
                json!({ "assignmentPolicy": { "mode": "protected" } }),
                false,
            ),
            (
                json!({ "protectedAgent": { "requiresApproval": true } }),
                false,
            ),
            (json!({ "managedBy": "x" }), false),
            (json!({ "assignmentPolicy": {}, "more": 1 }), false),
            (json!("all"), false),
        ] {
            assert_eq!(takes_any_work(&policy), takes, "{policy}");
        }
    }
}
