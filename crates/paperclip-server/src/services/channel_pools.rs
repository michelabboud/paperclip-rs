//! Hands the ready tasks of a channel to the agent of its pool (P67; TS
//! `services/headless-managed-pool.ts` and `headless-managed-pool-worker.ts`).
//!
//! A task is given by whoever set the pool up, as they would give it
//! themselves: each time it is looked again whether they still could. But the
//! run speaks for the person of the task, who wrote what it is told.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use paperclip_db::channel_pools::{ChannelPool, HandedOut};
use paperclip_db::channels::ChannelRef;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::task_claims::{Claimant, Outside, Pool, Whose};
use paperclip_db::{StoreError, fmt_time};
use paperclip_domain::{IssueStatus, now};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use super::authorization::require_read_scope;
use super::task_giving::{
    Given, MOST_FOR_OTHERS, MOST_HANDED_ON, is_for_its_person, may_give, refuse_to_reach,
    require_trust,
};
use super::task_wakes::MOST_AMONG_AGENTS;
use super::trust_preset::{agent_has_standard_trust, takes_any_work};
use crate::AppState;
use crate::auth::{Actor, CameWith};
use crate::error::ApiError;

/// So many tasks of a channel an agent can have at a time.
pub(crate) const MOST_AT_ONCE: u32 = 100;
/// How often all are looked at. What rings the bell is looked at right away.
const LOOK: Duration = Duration::from_secs(15);
/// So many tasks that the agent cannot have are passed over in one look at a
/// channel, so that others wait only so long. The next look goes on from there.
const MOST_PASSED: usize = 100;
/// Then they are looked at again, also if they did not change: what they
/// depend on can have.
const FORGET: Duration = Duration::from_secs(600);
/// The same for one with which something went wrong.
const AGAIN: Duration = Duration::from_secs(60);

/// To save a change takes less than this.
const SAVING: time::Duration = time::Duration::seconds(30);

/// What is known of a channel from one look to the next.
#[derive(Default)]
struct Seen {
    /// Why nothing is handed out, as it was last told.
    held: Option<String>,
    /// The settings that the tasks here were passed over with.
    settings: String,
    /// Those that its agent cannot have, and until when that is believed.
    passed: BTreeMap<Uuid, Instant>,
    /// When it was last looked at.
    at: String,
}

type AllSeen = BTreeMap<Uuid, Seen>;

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
) -> Result<Result<(Actor, ReadScope), String>, ApiError> {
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
    let which = ChannelRef::Id(pool.channel);
    let there = state.store.channel(pool.company, &which, &scope).await?;
    if there.is_none() {
        return Ok(Err("Who set it up may not read it any more".to_owned()));
    }
    Ok(Ok((actor, scope)))
}

/// For whom the agent of the pool would work on this task, which is free: a
/// person, or nobody. None when it cannot have it.
async fn may_go(
    state: &AppState,
    by: &Actor,
    pool: &ChannelPool,
    task: Uuid,
) -> Result<Option<Option<String>>, ApiError> {
    let (store, company, agent) = (&state.store, pool.company, pool.agent);
    let policies = store.assignment_policies(company, agent, Some(task));
    if !policies.await?.iter().all(takes_any_work) {
        return Ok(None);
    }
    let person = store.task_people(company, task).await?.responsible;
    // Else it would speak for somebody who did not ask for that.
    if person.is_none() && !store.is_nobodys(company, Some(task), None).await? {
        return Ok(None);
    }
    // It gives it back each time, and would get it again without end.
    if store.runs_without_a_person(company, task).await? >= MOST_AMONG_AGENTS
        || store.times_handed_out(company, task).await? >= MOST_AMONG_AGENTS
    {
        return Ok(None);
    }
    // The same with what agents make for each other.
    let made = store.task_made_by(company, task).await?;
    if let Some(run) = made.run
        && store.handed_on(company, run, MOST_HANDED_ON).await? >= MOST_HANDED_ON
    {
        return Ok(None);
    }
    if made.agent.is_some_and(|maker| maker != agent)
        && store.made_for_others(company, person.as_deref()).await? >= MOST_FOR_OTHERS
    {
        return Ok(None);
    }
    let issue = store.get_issue(task).await?;
    let given = may_give(state, by, company, Given::Task(&issue), (Some(agent), None)).await;
    if unless_refused(given)?.is_err() {
        return Ok(None);
    }
    // It may give itself anything that it may change, which is asked here.
    if matches!(by, Actor::Agent { .. }) {
        if !is_for_its_person(state, by, company, (Some(task), false)).await? {
            return Ok(None);
        }
        let place = (task, issue.project_id);
        let trust = require_trust(state, by, company, place, refuse_to_reach).await;
        if unless_refused(trust)?.is_err() {
            return Ok(None);
        }
    }
    Ok(Some(person))
}

/// Hand out what one channel has, as far as its agent has room. Counts them
/// in `count`. Returns why it does not, if it is not for want of tasks.
async fn hand_out_from(
    state: &AppState,
    pool: &ChannelPool,
    seen: &mut Seen,
    count: &mut usize,
) -> Result<Option<String>, ApiError> {
    let store = &state.store;
    if !store.has_room(pool).await? {
        return Ok(None);
    }
    let (by, scope) = match giver(state, pool).await? {
        Ok(giver) => giver,
        Err(why) => return Ok(Some(why)),
    };
    let settings = format!("{} {}", pool.queue, pool.came_with);
    if seen.settings != settings {
        seen.passed.clear();
        seen.settings = settings;
    }
    // What was being saved during the last look counts too.
    let at = fmt_time(now() - SAVING);
    if !seen.passed.is_empty() {
        for task in store.tasks_changed_in(pool, &seen.at).await? {
            seen.passed.remove(&task);
        }
        seen.passed.retain(|_, until| Instant::now() < *until);
    }
    seen.at = at;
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
        skip: seen.passed.keys().copied().collect(),
    };
    let mut passed = 0;
    while passed < MOST_PASSED && !state.shutdown.is_cancelled() {
        let next = store.free_task(pool.company, &scope, nobody, &ready);
        let Some(task) = next.await? else { break };
        let given = async {
            Ok::<_, ApiError>(match may_go(state, &by, pool, task).await? {
                Some(person) => store.hand_out(pool, task, person.as_deref()).await?,
                None => HandedOut::Not,
            })
        };
        let again = match given.await {
            Ok(HandedOut::Given) => {
                *count += 1;
                continue;
            }
            Ok(HandedOut::Enough) => break,
            Ok(HandedOut::Not) => FORGET,
            // It does not hold up those behind it.
            Err(err) => {
                tracing::warn!(%err, %task, "a task could not be handed out");
                AGAIN
            }
        };
        passed += 1;
        ready.skip.insert(task);
        seen.passed.insert(task, Instant::now() + again);
    }
    Ok(None)
}

/// Hand out what there is, in one company or in all. Returns how many.
async fn hand_out(
    state: &AppState,
    company: Option<Uuid>,
    all: &mut AllSeen,
) -> Result<usize, StoreError> {
    let mut count = 0;
    let pools = state.store.channel_pools(company).await?;
    if company.is_none() {
        all.retain(|channel, _| pools.iter().any(|pool| pool.channel == *channel));
    }
    for pool in pools {
        if state.shutdown.is_cancelled() {
            break;
        }
        let seen = all.entry(pool.channel).or_default();
        let mut given = 0;
        let why = hand_out_from(state, &pool, seen, &mut given).await;
        // One that goes wrong does not hold up the others.
        let why = why.unwrap_or_else(|err| Some(format!("It went wrong: {err}")));
        if given > 0 {
            count += given;
            state.log_bell.ring(pool.company);
        }
        // Else it would be told every few seconds.
        if let Some(why) = why.as_ref().filter(|why| seen.held.as_ref() != Some(*why)) {
            tracing::warn!(channel = %pool.channel, %why, "a channel hands out no tasks");
        }
        seen.held = why;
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
    let mut seen = AllSeen::new();
    loop {
        let companies = tokio::select! {
            () = state.shutdown.cancelled() => return,
            _ = tick.tick() => None,
            companies = rung(&mut rings) => companies,
        };
        let Some(_under_way) = state.drain.wake() else {
            continue;
        };
        let each: Vec<_> = match companies {
            None => vec![None],
            Some(some) => some.into_iter().map(Some).collect(),
        };
        for company in each {
            if let Err(err) = hand_out(&state, company, &mut seen).await {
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
    use crate::routes_program_identity::tests::{asks, plain};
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
            let mut seen = AllSeen::new();
            let company = Some(self.w.company);
            hand_out(&self.w.state, company, &mut seen).await.unwrap()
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
            sqlx::query_scalar("SELECT event_type FROM board_events ORDER BY seq DESC LIMIT 1")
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
            // Its agent is not in it.
            (
                "UPDATE channels SET visibility = 'private'",
                "UPDATE channels SET visibility = 'open'",
            ),
            (
                "UPDATE company_memberships SET status = 'archived' WHERE principal_type = 'user'",
                "UPDATE company_memberships SET status = 'active' WHERE principal_type = 'user'",
            ),
            (
                "UPDATE company_memberships SET membership_role = 'viewer' \
                 WHERE principal_type = 'user'",
                "UPDATE company_memberships SET membership_role = 'operator' \
                 WHERE principal_type = 'user'",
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

    #[tokio::test]
    async fn nobody_is_spoken_for_who_did_not_ask() {
        let s = Shop::new(100).await;
        let task = s.files("From Ben", &s.w.ben).await;
        // Else the run would speak for Ann, who is in the company longest.
        let ben = board_user_id(&s.w.ben);
        let sql = "UPDATE company_memberships SET status = ? WHERE principal_id = ?";
        s.w.run(sql, &["archived", &ben]).await;
        assert_eq!(s.hands_out().await, 0);
        assert!(!s.has(task).await);
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM heartbeat_runs")
            .fetch_one(s.w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(runs, 0);
        s.w.run(sql, &["active", &ben]).await;
        assert_eq!(s.hands_out().await, 1);
    }

    #[tokio::test]
    async fn an_agent_hands_out_only_what_its_person_wants() {
        let s = Shop::new(1).await;
        let tool = json!({ "name": "Tool", "role": "engineer" });
        let told = s.w.connects(&plain(&s.w.ann), tool).await.unwrap();
        let tool = told["apiKey"].as_str().unwrap();
        let at = format!("/api/companies/{}/channels", s.w.company);
        for (path, to) in [
            ("own", told["agentId"].clone()),
            ("others", json!(s.w.writer)),
        ] {
            let pool = json!({ "agentId": to, "maxConcurrency": 9 });
            let new = json!({ "path": path, "queueConfig": { "managedPool": pool } });
            let made = asks(&s.w, Some(tool), ("POST", &at), new).await;
            assert_eq!(made.0, 201, "{}", made.1);
            let channel = made.1["id"].as_str().unwrap().to_owned();
            let mut tasks = Vec::new();
            for by in [&s.w.ben, &s.w.ann] {
                let task = s.w.task("Do it", "todo", by, false).await;
                let sql = "UPDATE issues SET channel_id = ? WHERE id = ?";
                s.w.run(sql, &[&channel, &task.to_string()]).await;
                tasks.push(task);
            }
            assert_eq!(s.hands_out().await, 1, "{path}");
            let store = &s.w.state.store;
            let ben = store.get_issue(tasks[0]).await.unwrap();
            assert_eq!(ben.assignee_agent_id, None, "{path}");
            let ann = store.get_issue(tasks[1]).await.unwrap();
            assert_eq!(json!(ann.assignee_agent_id), to, "{path}");
        }
        // Without trust, it hands out nothing any more, and sets nothing up.
        let limits = "UPDATE agents SET permissions = '{\"trustPreset\":\"low_trust_review\"}' \
             WHERE id = ?";
        s.w.run(limits, &[told["agentId"].as_str().unwrap()]).await;
        let sql = "UPDATE issues SET channel_id = (SELECT id FROM channels WHERE path = 'others') \
             WHERE id = ?";
        let late = s.w.task("Late", "todo", &s.w.ann, false).await;
        s.w.run(sql, &[&late.to_string()]).await;
        assert_eq!(s.hands_out().await, 0);
        let new = json!({ "path": "more", "queueConfig": { "managedPool": {
            "agentId": s.w.writer, "maxConcurrency": 1,
        } } });
        let told = asks(&s.w, Some(tool), ("POST", &at), new).await;
        assert_eq!(told.0, 403, "{}", told.1);
    }

    #[tokio::test]
    async fn what_is_passed_over_does_not_hold_up_the_rest() {
        let s = Shop::new(100).await;
        for _ in 0..=MOST_PASSED {
            let task = s.files("Not this", &s.w.ann).await;
            s.set(
                "UPDATE issues SET execution_policy = \
                 '{\"authorizationPolicy\":{\"more\":1}}' WHERE id = ?",
                task,
            )
            .await;
        }
        let last = s.files("This", &s.w.ann).await;
        // They did not change just now.
        let long_ago = "UPDATE issues SET updated_at = '2026-01-01T00:00:00.000Z'";
        s.w.run(long_ago, &[]).await;
        let mut seen = AllSeen::new();
        let (state, company) = (&s.w.state, Some(s.w.company));
        assert_eq!(hand_out(state, company, &mut seen).await.unwrap(), 0);
        assert_eq!(hand_out(state, company, &mut seen).await.unwrap(), 1);
        assert!(s.has(last).await);
        // One that changed is looked at again.
        let sql = "UPDATE issues SET execution_policy = NULL, updated_at = ? \
             WHERE id = (SELECT id FROM issues WHERE title = 'Not this' LIMIT 1)";
        s.w.run(sql, &[&fmt_time(now())]).await;
        assert_eq!(hand_out(state, company, &mut seen).await.unwrap(), 1);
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
            (json!({ "agentVisibility": "private" }), false),
            (json!({ "trustPreset": null }), false),
            (json!({ "assignmentPolicy": {}, "more": 1 }), false),
            (json!("all"), false),
        ] {
            assert_eq!(takes_any_work(&policy), takes, "{policy}");
        }
    }
}
