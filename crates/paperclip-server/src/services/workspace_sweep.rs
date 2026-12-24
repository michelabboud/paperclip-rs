//! Closing the worktrees of finished tasks by itself (W2-40 E6; TS
//! `sweepTerminalWorkspaces` in `services/execution-workspaces.ts`).

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;
use uuid::Uuid;

use crate::AppState;
use crate::routes_execution_workspace_close::{close_finished, finish_closing};

const INTERVAL: Duration = Duration::from_secs(5 * 60);
/// One whose work is not in the base is looked at again after this, then
/// after twice as long each time.
const KEPT: (Duration, Duration) = (
    Duration::from_secs(60 * 60),
    Duration::from_secs(24 * 60 * 60),
);
/// The same for one that could not be closed.
const FAILED: (Duration, Duration) = (INTERVAL, Duration::from_secs(24 * 60 * 60));

/// When to look at those again that stayed, and how often that was so.
#[derive(Debug, Default)]
pub struct Stayed(HashMap<Uuid, (Instant, u32)>);

impl Stayed {
    fn is_due(&self, id: Uuid) -> bool {
        self.0.get(&id).is_none_or(|(at, _)| *at <= Instant::now())
    }

    fn again(&mut self, id: Uuid, waits: (Duration, Duration)) {
        let times = self.0.get(&id).map_or(0, |(_, times)| *times);
        let at = Instant::now() + wait_after(times, waits);
        self.0.insert(id, (at, times.saturating_add(1)));
    }
}

/// How long to leave one alone that stayed so many times before.
fn wait_after(times: u32, (first, longest): (Duration, Duration)) -> Duration {
    first.saturating_mul(1 << times.min(16)).min(longest)
}

/// Look once at all that may go. How many went.
pub async fn sweep(state: &AppState, stayed: &mut Stayed) -> usize {
    let cooldown = state.config.workspace_reaper_cooldown;
    let found = match state
        .store
        .worktrees_of_finished_tasks(cooldown, None)
        .await
    {
        Ok(found) => found,
        Err(err) => {
            tracing::error!(?err, "could not look which worktrees may be closed");
            return 0;
        }
    };
    let unfinished = match state.store.unfinished_closings().await {
        Ok(unfinished) => unfinished,
        Err(err) => {
            tracing::error!(?err, "could not look which worktrees are half closed");
            Vec::new()
        }
    };
    // One whose task went on begins anew when that is over again.
    let known = |id: &Uuid| found.contains(id) || unfinished.contains(id);
    stayed.0.retain(|id, _| known(id));
    // The server stopped, or files could not be removed. Their tasks wait.
    for id in unfinished {
        if state.shutdown.is_cancelled() {
            break;
        }
        if !stayed.is_due(id) {
            continue;
        }
        let first = !stayed.0.contains_key(&id);
        if let Err(err) = finish_closing(state, id, first).await {
            tracing::warn!(%id, ?err, "a worktree is still half closed");
        }
        // Also when it is in use again, as the same can happen once more.
        stayed.again(id, FAILED);
    }
    let mut closed = 0;
    for id in found {
        if state.shutdown.is_cancelled() {
            break;
        }
        if !stayed.is_due(id) {
            continue;
        }
        match close_finished(state, id).await {
            Ok(true) => {
                tracing::info!(%id, "the worktree of a finished task is closed");
                stayed.0.remove(&id);
                closed += 1;
            }
            Ok(false) => stayed.again(id, KEPT),
            Err(err) => {
                tracing::warn!(%id, ?err, "the worktree of a finished task was not closed");
                stayed.again(id, FAILED);
            }
        }
    }
    closed
}

/// Until the server stops.
pub async fn run(state: AppState) {
    let mut stayed = Stayed::default();
    loop {
        sweep(&state, &mut stayed).await;
        tokio::select! {
            () = tokio::time::sleep(INTERVAL) => {}
            () = state.shutdown.cancelled() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_that_stays_is_looked_at_less_and_less_often() {
        let hours = |times| wait_after(times, KEPT).as_secs() / 3600;
        let all: Vec<u64> = (0..7).map(hours).collect();
        assert_eq!(all, [1, 2, 4, 8, 16, 24, 24]);
        assert_eq!(hours(u32::MAX), 24);
        let (mut stayed, id) = (Stayed::default(), Uuid::now_v7());
        assert!(stayed.is_due(id));
        stayed.again(id, FAILED);
        assert!(!stayed.is_due(id));
    }
}
