//! Has agents go on with tasks that nobody works on any more, and says how
//! many there are (P98; TS `services/recovery/assigned-work-sweep.ts`). Plan:
//! `docs/plans/parity/p98-tasks-that-stand-still.md`.

use std::collections::BTreeMap;
use std::time::Duration;

use paperclip_db::StoreError;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::standing_tasks::{Continued, Standing, is_refused};
use paperclip_domain::now;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::AppState;

const EVERY: Duration = Duration::from_secs(60);
/// So many start each time, so that a server that was away for long does not
/// start all at once.
const MOST_AT_ONCE: usize = 10;
/// So many are named where it is said how many stand still.
const MOST_NAMED: usize = 20;

/// Look at all tasks that may stand still, and say how many go on.
pub(crate) async fn sweep(state: &AppState, at: OffsetDateTime) -> Result<usize, StoreError> {
    let store = &state.store;
    let settled = store.settle_standing().await?;
    if settled > 0 {
        tracing::info!(settled, "people were asked about tasks that went on since");
    }
    let mut count = 0;
    for task in store.tasks_that_may_stand(at).await? {
        match store.continue_standing((task.company, task.id), at).await {
            Ok(Continued::Yes) => count += 1,
            Ok(Continued::Asked) => {
                tracing::info!(issue = %task.id, "a person is asked about a task that stands still");
            }
            Ok(Continued::Later | Continued::No) => {}
            Err(err) if is_refused(&err) => {
                tracing::debug!(%err, issue = %task.id, "a task that stands still waits for its agent");
            }
            // The others are not to wait for this one.
            Err(err) => {
                tracing::warn!(%err, issue = %task.id, "a task that stands still did not go on");
            }
        }
        if count >= MOST_AT_ONCE {
            break;
        }
    }
    Ok(count)
}

pub async fn watch(state: AppState, every: Duration, shutdown: CancellationToken) {
    let every = every.max(EVERY);
    // What ran when the server ended is taken up by others first.
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(_under_way) = state.drain.wake() else {
            continue;
        };
        match sweep(&state, now()).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "agents go on with tasks that stood still"),
            Err(err) => tracing::error!(%err, "could not look which tasks stand still"),
        }
    }
}

/// How it is with the open tasks of agents that `scope` may read.
pub(crate) async fn report(
    state: &AppState,
    company: Uuid,
    scope: &ReadScope,
    at: OffsetDateTime,
) -> Result<Value, StoreError> {
    let (tasks, open) = state.store.standing_tasks(company, scope, at).await?;
    let is_cut = open > tasks.len() as i64;
    let (mut fine, mut stuck) = (BTreeMap::new(), BTreeMap::new());
    let (mut settling, mut old, mut count) = (0, 0, 0);
    let mut named = Vec::new();
    for task in &tasks {
        let word = match task.standing {
            Standing::Live => "live_run".to_owned(),
            Standing::Pending(what) => format!("pending:{what}"),
            Standing::Waiting(what) => format!("waiting:{what}"),
            Standing::Settling => {
                settling += 1;
                continue;
            }
            Standing::Old => {
                old += 1;
                continue;
            }
            Standing::Stuck(why) => {
                count += 1;
                *stuck.entry(why).or_insert(0) += 1;
                if named.len() < MOST_NAMED {
                    named.push(json!({
                        "identifier": task.identifier,
                        "status": task.status,
                        "reason": why,
                    }));
                }
                continue;
            }
        };
        *fine.entry(word).or_insert(0) += 1;
    }
    Ok(json!({
        "checked": tasks.len(),
        "openTasks": open,
        "truncated": is_cut,
        "violationCountIsLowerBound": is_cut,
        "ok": fine,
        "violations": stuck,
        "violationCount": count,
        // Nothing else takes up what a person is asked about.
        "heldByRecoveryOwner": 0,
        "staleBlocked": old,
        "settling": settling,
        "sample": named,
        "agentsWithStalledSlots": [],
        "automaticWork": {
            "state": "closed",
            "pausedSince": null,
            "nextTryAt": null,
            "recentAutomaticRuns": 0,
            "failedBeforeStarting": 0,
            "summary": "Automatic work is running normally.",
        },
    }))
}

#[cfg(test)]
mod tests {
    use time::Duration as Span;

    use super::*;
    use crate::routes_summary_slots::tests::World;

    const GIVEN: &str = "UPDATE issues SET assignee_agent_id = ? WHERE id = ?";

    impl World {
        async fn stands_still(&self, title: &str, private: bool) -> Uuid {
            let task = self.task(title, "in_progress", &self.ann, private).await;
            let (agent, id) = (self.writer.to_string(), task.to_string());
            self.run(GIVEN, &[&agent, &id]).await;
            task
        }

        async fn sweeps(&self, minutes: i64) -> usize {
            let at = now() + Span::minutes(minutes);
            sweep(&self.state, at).await.unwrap()
        }

        async fn standing_as(&self, person: ReadScope, minutes: i64) -> Value {
            let at = now() + Span::minutes(minutes);
            let told = report(&self.state, self.company, &person, at).await;
            told.unwrap()
        }

        /// All runs end well, but without a word on the task.
        async fn runs_end(&self) {
            for sql in [
                "UPDATE heartbeat_runs SET status = 'succeeded', finished_at = created_at",
                "UPDATE agent_wakeup_requests SET status = 'completed'",
                "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL",
            ] {
                self.run(sql, &[]).await;
            }
        }

        /// A task about which a person is asked, as its agent never ends it.
        pub(crate) async fn asks_a_person(&self) -> Uuid {
            let task = self.stands_still("Work", false).await;
            for time in 1..=5 {
                assert_eq!(self.sweeps(20 * time).await, 1);
                self.runs_end().await;
            }
            assert_eq!(self.sweeps(120).await, 0);
            task
        }

        async fn ann_did(&self, task: Uuid, action: &str) {
            // Times are told apart by the millisecond.
            tokio::time::sleep(Duration::from_millis(5)).await;
            let (task, nothing) = (task.to_string(), json!({}));
            let filed = self.state.store.log_activity(
                self.company,
                "user",
                "ann",
                action,
                "issue",
                &task,
                None,
                None,
                &nothing,
            );
            filed.await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_task_that_stands_still_goes_on_until_a_person_is_asked() {
        let w = World::new().await;
        let task = w.stands_still("Work", false).await;
        let asked = async || {
            let store = &w.state.store;
            let asked = store.get_active_recovery_action(w.company, task).await;
            asked.unwrap()
        };
        // Something can be about to start.
        assert_eq!(w.sweeps(0).await, 0);
        for time in 1..=5 {
            assert_eq!(w.sweeps(20 * time).await, 1, "{time}");
            let why = match time {
                1 => "issue_assigned",
                _ => "issue_continuation_needed",
            };
            assert_eq!(w.awaits(task).await, [why]);
            assert_eq!(w.sweeps(20 * time).await, 0, "it has a run");
            w.runs_end().await;
            assert_eq!(asked().await, None);
        }
        // Not at once again.
        assert_eq!(w.sweeps(10).await, 0);
        assert_eq!(asked().await, None);
        assert_eq!(w.sweeps(120).await, 0);
        let first = asked().await.unwrap();
        assert_eq!(first["ownerType"], "board");
        assert_eq!(first["attemptCount"], 5);
        let told = w.standing_as(ReadScope::System, 120).await;
        assert_eq!(told["ok"], json!({ "waiting:board_confirmation": 1 }));
        // To look at it says nothing.
        for seen in ["issue.read_marked", "issue.file_resource_availability"] {
            w.ann_did(task, seen).await;
        }
        assert_eq!(w.sweeps(120).await, 0);
        assert_eq!(asked().await.unwrap()["id"], first["id"]);
        w.ann_did(task, "issue.comment_added").await;
        assert_eq!(w.sweeps(140).await, 1);
        assert_eq!(asked().await, None);
    }

    #[tokio::test]
    async fn what_waits_is_left_alone() {
        for (sql, word) in [
            (
                "UPDATE issues SET status = 'blocked'",
                "waiting:assignee_declared_block",
            ),
            (
                "UPDATE agents SET status = 'paused'",
                "waiting:agent_paused",
            ),
            (
                "UPDATE agents SET runtime_config = '{\"heartbeat\":{\"wakeOnDemand\":false}}'",
                "waiting:agent_paused",
            ),
            (
                "UPDATE companies SET status = 'paused'",
                "waiting:company_paused",
            ),
            (
                "UPDATE heartbeat_runs SET status = 'cancelled', error_code = 'operator_interrupted'",
                "waiting:user_stop",
            ),
            (
                "UPDATE heartbeat_runs SET status = 'scheduled_retry'",
                "pending:scheduled_retry",
            ),
            (
                "UPDATE issues SET origin_kind = 'routine_execution'",
                "pending:routine",
            ),
        ] {
            let w = World::new().await;
            let task = w.stands_still("Work", false).await;
            w.failed_run(w.writer, Some(task)).await;
            w.run(sql, &[]).await;
            assert_eq!(w.sweeps(20).await, 0, "{word}");
            let told = w.standing_as(ReadScope::System, 20).await;
            assert_eq!(told["ok"], json!({ word: 1 }), "{word}");
            assert_eq!(told["violationCount"], 0);
        }
    }

    #[tokio::test]
    async fn what_somebody_was_asked_or_holds_is_left_alone() {
        const CARD: &str = "INSERT INTO issue_thread_interactions (id, company_id, issue_id, \
             kind, payload, created_at, updated_at) \
             SELECT 'q', company_id, id, 'ask_user_questions', '{}', created_at, updated_at \
             FROM issues";
        const APPROVAL: &str = "INSERT INTO approvals (id, company_id, type, created_at, \
             updated_at) SELECT 'a', company_id, 'manual', created_at, updated_at FROM issues";
        const LINKED: &str = "INSERT INTO issue_approvals (issue_id, approval_id, company_id, \
             created_at) SELECT id, 'a', company_id, created_at FROM issues";
        const DECISION: &str = "INSERT INTO decisions (id, company_id, origin_agent_id, \
             origin_issue_id, origin_run_id, title, body, options_json, expires_at, signed_spec, \
             target_snapshots_json, continuation_policy, created_at, updated_at) \
             SELECT 'd', i.company_id, r.agent_id, i.id, r.id, 'Which', '', '[]', \
               '2999-01-01T00:00:00.000Z', '', '{}', 'wake_origin_agent', i.created_at, \
               i.updated_at FROM issues i JOIN heartbeat_runs r ON r.issue_id = i.id";
        const PAUSE: &str = "INSERT INTO issue_tree_holds (id, company_id, root_issue_id, mode, \
             created_at, updated_at) SELECT '01900000-0000-7000-8000-000000000001', company_id, \
             id, 'pause', created_at, updated_at FROM issues";
        const LIMIT: &str = "INSERT INTO budget_policies (id, company_id, scope_type, scope_id, \
             window_kind, amount_cents, created_at, updated_at) \
             SELECT '01900000-0000-7000-8000-000000000002', company_id, 'agent', \
               assignee_agent_id, 'lifetime', 1, created_at, updated_at FROM issues";
        const SPENT: &str = "INSERT INTO cost_events (id, company_id, agent_id, provider, model, \
             cost_status, amount_sub_cents, occurred_at, created_at) \
             SELECT '01900000-0000-7000-8000-000000000003', company_id, assignee_agent_id, 'p', \
               'm', 'reported', 1000000000, created_at, created_at FROM issues";
        const HELD: &str = "UPDATE issues SET claim_token_hash = 'held'";
        for (sqls, word) in [
            (&[CARD][..], "waiting:question"),
            (&[APPROVAL, LINKED], "waiting:approval"),
            (&[DECISION], "waiting:question"),
            (&[PAUSE], "waiting:agent_paused"),
            (&[LIMIT, SPENT], "waiting:budget"),
            (&[HELD], "live_run"),
        ] {
            let w = World::new().await;
            let task = w.stands_still("Work", false).await;
            w.failed_run(w.writer, Some(task)).await;
            for sql in sqls {
                w.run(sql, &[]).await;
            }
            assert_eq!(w.sweeps(20).await, 0, "{word}");
            let told = w.standing_as(ReadScope::System, 20).await;
            assert_eq!(told["ok"], json!({ word: 1 }), "{word}");
        }
        // Nobody has to answer an offer, and one that is over cannot be.
        for (sql, change) in [
            (
                CARD,
                "UPDATE issue_thread_interactions SET kind = 'suggest_routine'",
            ),
            (
                DECISION,
                "UPDATE decisions SET expires_at = '2026-01-01T00:00:00.000Z'",
            ),
        ] {
            let w = World::new().await;
            let task = w.stands_still("Work", false).await;
            w.failed_run(w.writer, Some(task)).await;
            w.run(sql, &[]).await;
            w.run(change, &[]).await;
            assert_eq!(w.sweeps(20).await, 1, "{change}");
        }
    }

    #[tokio::test]
    async fn a_run_that_a_person_stopped_counts_though_a_newer_one_never_began() {
        let w = World::new().await;
        let task = w.stands_still("Work", false).await;
        let stopped = w.failed_run(w.writer, Some(task)).await;
        w.run(
            "UPDATE heartbeat_runs SET status = 'cancelled', error = 'cancelled by board' \
             WHERE id = ?",
            &[&stopped],
        )
        .await;
        let newer = w.failed_run(w.writer, Some(task)).await;
        w.run(
            "UPDATE heartbeat_runs SET status = 'cancelled', started_at = NULL, \
             error_code = 'queued_comment_discarded', created_at = '2026-01-02T00:00:00.000Z' \
             WHERE id = ?",
            &[&newer],
        )
        .await;
        assert_eq!(w.sweeps(20).await, 0);
        let told = w.standing_as(ReadScope::System, 20).await;
        assert_eq!(told["ok"], json!({ "waiting:user_stop": 1 }));
    }

    #[tokio::test]
    async fn an_agent_that_is_not_to_go_on_after_all_its_turns_does_not() {
        let w = World::new().await;
        let task = w.stands_still("Work", false).await;
        w.failed_run(w.writer, Some(task)).await;
        for sql in [
            "UPDATE heartbeat_runs SET error_code = 'max_turns_exhausted'",
            "UPDATE agents SET runtime_config = \
             '{\"heartbeat\":{\"maxTurnContinuation\":{\"enabled\":false}}}'",
        ] {
            w.run(sql, &[]).await;
        }
        assert_eq!(w.sweeps(20).await, 0);
        let store = &w.state.store;
        let asked = store.get_active_recovery_action(w.company, task).await;
        let asked = asked.unwrap().unwrap();
        assert_eq!(asked["attemptCount"], 0);
        let next = asked["nextAction"].as_str().unwrap();
        assert!(next.contains("as many turns as it may"), "{next}");
    }

    #[tokio::test]
    async fn what_an_agent_files_changes_nothing_about_how_often_it_goes_on() {
        let w = World::new().await;
        let task = w.stands_still("Work", false).await;
        let (id, nothing) = (task.to_string(), json!({}));
        let writer = w.writer.to_string();
        for action in ["issue.assigned_work_continued", "issue.comment_added"] {
            for _ in 0..6 {
                let filed = w.state.store.log_activity(
                    w.company,
                    "agent",
                    &writer,
                    action,
                    "issue",
                    &id,
                    Some(w.writer),
                    None,
                    &nothing,
                );
                filed.await.unwrap();
            }
        }
        assert_eq!(w.sweeps(20).await, 1);
    }

    #[tokio::test]
    async fn a_task_waits_for_its_parts_and_others() {
        let w = World::new().await;
        let whole = w.stands_still("Whole", false).await.to_string();
        let part = w.task("Part", "todo", &w.ann, false).await.to_string();
        let above = "UPDATE issues SET parent_id = ? WHERE id = ?";
        w.run(above, &[&whole, &part]).await;
        assert_eq!(w.sweeps(20).await, 0);
        let told = w.standing_as(ReadScope::System, 20).await;
        assert_eq!(told["ok"], json!({ "waiting:dependency": 1 }));
        let done = "UPDATE issues SET status = 'done' WHERE id = ?";
        w.run(done, &[&part]).await;
        assert_eq!(w.sweeps(20).await, 1);
    }

    #[tokio::test]
    async fn a_run_that_nobody_stopped_and_that_failed_goes_on() {
        for sql in [
            "UPDATE heartbeat_runs SET error = 'setup'",
            "UPDATE heartbeat_runs SET status = 'cancelled', error = 'agent not runnable'",
            "UPDATE heartbeat_runs SET status = 'cancelled', error_code = 'issue_set_aside'",
        ] {
            let w = World::new().await;
            let task = w.stands_still("Work", false).await;
            w.failed_run(w.writer, Some(task)).await;
            w.run(sql, &[]).await;
            assert_eq!(w.sweeps(20).await, 1, "{sql}");
            assert_eq!(w.awaits(task).await, ["issue_continuation_needed"]);
        }
    }

    #[tokio::test]
    async fn an_old_task_is_only_counted_and_a_private_one_only_for_its_people() {
        let w = World::new().await;
        w.stands_still("Secret", true).await;
        let day = 24 * 60;
        assert_eq!(w.sweeps(8 * day).await, 0);
        let told = w.standing_as(ReadScope::System, 8 * day).await;
        assert_eq!(
            (&told["staleBlocked"], &told["openTasks"]),
            (&json!(1), &json!(1))
        );
        let of = |person: &str| ReadScope::User(person.to_owned());
        let ann = crate::routes_issues::board_user_id(&w.ann);
        let ben = crate::routes_issues::board_user_id(&w.ben);
        let told = w.standing_as(of(&ann), 20).await;
        assert_eq!(told["violations"], json!({ "no_pending_path": 1 }));
        assert_eq!(told["sample"].as_array().unwrap().len(), 1);
        let told = w.standing_as(of(&ben), 20).await;
        assert_eq!(
            (&told["checked"], &told["openTasks"]),
            (&json!(0), &json!(0))
        );
        assert_eq!(told["sample"], json!([]));
    }

    #[tokio::test]
    async fn not_all_start_at_once() {
        let w = World::new().await;
        for number in 0..MOST_AT_ONCE + 2 {
            w.stands_still(&format!("Work {number}"), false).await;
        }
        assert_eq!(w.sweeps(20).await, MOST_AT_ONCE);
        assert_eq!(w.sweeps(20).await, 2);
    }
}
