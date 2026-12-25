//! Wakes agents at the interval in their settings (W4-21).

use std::time::Duration;

use paperclip_db::{Store, StoreError};
use time::OffsetDateTime;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

const INTERVAL: Duration = Duration::from_secs(30);
const SHORTEST_INTERVAL: Duration = Duration::from_secs(10);

/// How often to look, from `HEARTBEAT_SCHEDULER_INTERVAL_MS`. `None` when
/// `HEARTBEAT_SCHEDULER_ENABLED` is `false`, or in a copy of an instance for
/// a worktree.
pub fn interval_from(get: impl Fn(&str) -> Option<String>) -> Option<Duration> {
    if get("HEARTBEAT_SCHEDULER_ENABLED").is_some_and(|value| value.trim() == "false") {
        return None;
    }
    // Its database is a copy, and the agents wake where that is from.
    let is_copy = get("PAPERCLIP_IN_WORKTREE");
    let is_copy = is_copy.map(|value| value.trim().to_lowercase());
    if is_copy.is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on")) {
        return None;
    }
    let asked = get("HEARTBEAT_SCHEDULER_INTERVAL_MS");
    let asked = asked.and_then(|value| value.trim().parse().ok());
    let asked = asked.filter(|ms| *ms > 0).map(Duration::from_millis);
    Some(asked.unwrap_or(INTERVAL).max(SHORTEST_INTERVAL))
}

/// Wake each agent whose time has come, and say how many.
pub(crate) async fn wake_due(store: &Store, at: OffsetDateTime) -> Result<usize, StoreError> {
    let mut woken = 0;
    let timers = store.agent_timers().await?;
    for timer in timers.iter().filter(|timer| timer.is_due(at)) {
        match store.wake_by_timer(timer, at).await {
            Ok(run) => woken += usize::from(run.is_some()),
            // The others are not to wait for this one.
            Err(err) => tracing::error!(agent = %timer.agent, %err, "could not wake by its timer"),
        }
    }
    Ok(woken)
}

pub async fn watch(store: Store, every: Duration, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        match wake_due(&store, paperclip_domain::now()).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "agents woken by their timers"),
            Err(err) => tracing::error!(%err, "could not look whose timer is due"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::World;
    use paperclip_domain::{HeartbeatRunStatus, now};

    impl World {
        /// Set the timer of the agent. It was made long ago.
        async fn set_timer(&self, settings: &str) {
            self.run(
                "UPDATE agents SET runtime_config = ?, last_heartbeat_at = NULL, \
                 created_at = '2020-01-01T00:00:00.000Z'",
                &[settings],
            )
            .await;
        }

        async fn woken(&self) -> usize {
            wake_due(&self.state.store, now()).await.unwrap()
        }
    }

    const TEN_MINUTES: &str = r#"{"heartbeat":{"enabled":true,"intervalSec":600}}"#;

    #[test]
    fn how_often_to_look() {
        let from = |enabled: Option<&str>, every: Option<&str>| {
            interval_from(|key| {
                let value = match key {
                    "HEARTBEAT_SCHEDULER_ENABLED" => enabled,
                    "HEARTBEAT_SCHEDULER_INTERVAL_MS" => every,
                    _ => None,
                };
                value.map(str::to_owned)
            })
        };
        assert_eq!(from(None, None), Some(INTERVAL));
        assert_eq!(from(Some("true"), Some("x")), Some(INTERVAL));
        assert_eq!(from(None, Some("60000")), Some(Duration::from_secs(60)));
        assert_eq!(from(None, Some("5")), Some(SHORTEST_INTERVAL));
        assert_eq!(from(Some("false"), Some("60000")), None);
        let copy = |key: &str| (key == "PAPERCLIP_IN_WORKTREE").then(|| "true".to_owned());
        assert_eq!(interval_from(copy), None);
    }

    #[tokio::test]
    async fn an_agent_wakes_at_its_interval() {
        let w = World::new().await;
        let store = &w.state.store;
        assert_eq!(w.woken().await, 0);
        w.set_timer(TEN_MINUTES).await;
        assert_eq!(w.woken().await, 1);
        assert_eq!(w.woken().await, 0);
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap();
        assert_eq!(
            (run.issue_id, run.invocation_source.as_str()),
            (None, "timer")
        );
        // Another does not come on top of one that is not over.
        w.set_timer(TEN_MINUTES).await;
        assert_eq!(w.woken().await, 0);
        w.set_timer(TEN_MINUTES).await;
        let done = HeartbeatRunStatus::Succeeded;
        let settled =
            store.settle_run(run.id, done, None, None, None, None, None, None, None, None);
        settled.await.unwrap();
        // The end of a run is a heartbeat too.
        assert_eq!(w.woken().await, 0);
        let later = now() + time::Duration::minutes(11);
        assert_eq!(wake_due(store, later).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_timer_keeps_to_its_limits() {
        let w = World::new().await;
        let store = &w.state.store;
        w.set_timer(TEN_MINUTES).await;
        for stop in [
            "UPDATE agents SET status = 'paused'",
            "UPDATE companies SET status = 'paused'",
        ] {
            w.run(stop, &[]).await;
            assert_eq!(w.woken().await, 0, "{stop}");
        }
        w.run("UPDATE agents SET status = 'idle'", &[]).await;
        assert_eq!(w.woken().await, 0);
        w.run("UPDATE companies SET status = 'active'", &[]).await;

        let with_work = r#"{"heartbeat":{"enabled":true,"intervalSec":600,"issueOnlyTimer":true}}"#;
        w.set_timer(with_work).await;
        assert_eq!(w.woken().await, 0);
        let task = w.task("Sort", "todo", &w.ann, false).await;
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &task.to_string()],
        )
        .await;
        assert_eq!(w.woken().await, 1);
        store.claim_next_run(w.writer).await.unwrap().unwrap();
        w.end_runs().await;

        let one_run = r#"{"heartbeat":{"enabled":true,"intervalSec":600,"maxDailyRuns":1}}"#;
        w.set_timer(one_run).await;
        assert_eq!(w.woken().await, 0);
        // It does not count as woken, so it is next day.
        let tomorrow = now() + time::Duration::DAY;
        assert_eq!(wake_due(store, tomorrow).await.unwrap(), 1);
        w.end_runs().await;

        // What the agent may spend in a month stops it, and so does what the
        // company may.
        let at = paperclip_db::fmt_time(now());
        w.run(
            "INSERT INTO cost_events (id, company_id, agent_id, provider, model, \
             amount_sub_cents, occurred_at, created_at) VALUES ('c', ?, ?, 'p', 'm', 10000000, ?, ?)",
            &[&w.company.to_string(), &w.writer.to_string(), &at, &at],
        )
        .await;
        for (limit, none) in [
            (
                "UPDATE agents SET budget_monthly_cents = 1",
                "UPDATE agents SET budget_monthly_cents = 0",
            ),
            (
                "UPDATE companies SET budget_monthly_cents = 1",
                "UPDATE companies SET budget_monthly_cents = 0",
            ),
        ] {
            w.run(limit, &[]).await;
            w.set_timer(TEN_MINUTES).await;
            assert_eq!(w.woken().await, 0, "{limit}");
            w.run(none, &[]).await;
        }
        let id = w.writer.to_string();
        let policy = store.upsert_budget_policy(w.company, "agent", &id, "month", 1, 80, true);
        policy.await.unwrap();
        assert_eq!(w.woken().await, 0);
        assert!(store.agent_is_spent(w.company, w.writer).await.unwrap());
        let policy = store.upsert_budget_policy(w.company, "agent", &id, "month", 1, 80, false);
        policy.await.unwrap();
        assert_eq!(w.woken().await, 1);
        w.end_runs().await;

        let cheap = r#"{"heartbeat":{"enabled":true,"intervalSec":600,"maxDailyCostCents":1}}"#;
        w.set_timer(cheap).await;
        assert_eq!(w.woken().await, 0);
        assert_eq!(wake_due(store, tomorrow).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_run_by_the_timer_comes_after_others_and_is_not_for_all() {
        use crate::services::authorization::require_read_scope;
        use std::collections::BTreeSet;

        let w = World::new().await;
        let store = &w.state.store;
        w.set_timer(TEN_MINUTES).await;
        assert_eq!(w.woken().await, 1);
        let waits = store.agents_with_queued_runs().await.unwrap();
        assert_eq!(waits, [(w.writer, true)]);
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap();
        let ann = crate::routes_issues::board_user_id(&w.ann);
        w.run("UPDATE heartbeat_runs SET responsible_user_id = ?", &[&ann])
            .await;
        let ids = BTreeSet::from([run.id]);
        let mut admin = w.ben.clone();
        if let crate::auth::Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        for (reader, may) in [(&w.ann, true), (&w.ben, false), (&admin, true)] {
            let scope = require_read_scope(reader).unwrap();
            let found = store.readable_run_ids(w.company, &scope, &ids).await;
            assert_eq!(found.unwrap().len(), usize::from(may));
        }
    }
}
