//! Holds back a run whose account is used up (P77; TS
//! `heartbeat/provider-limit-wait.ts`).

use paperclip_db::Store;
use paperclip_db::used_up::Limit;
use paperclip_domain::{Agent, HeartbeatRun, now};

use super::project_checkout::RunHost;
use super::run_accounts;
use crate::error::ApiError;

/// The run as it ended, when it has to wait. Without knowing better it goes on,
/// as the provider still says so itself.
pub(super) async fn hold(
    store: &Store,
    (agent, run): (&Agent, &HeartbeatRun),
    person: Option<&str>,
    host: Option<&RunHost>,
) -> Option<HeartbeatRun> {
    match held(store, agent, run, person, host).await {
        Ok(held) => held,
        Err(err) => {
            tracing::warn!(run_id = %run.id, %err, "it is not known whether an account is used up");
            None
        }
    }
}

async fn held(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    person: Option<&str>,
    host: Option<&RunHost>,
) -> Result<Option<HeartbeatRun>, ApiError> {
    let at = now();
    if !store.could_be_used_up(run.id, at).await? {
        return Ok(None);
    }
    // Without an account it ends for that, a few steps further on.
    let Ok(chosen) = run_accounts::chosen(store, agent, person, host).await else {
        return Ok(None);
    };
    let account = chosen.as_ref().map(|chosen| {
        let (connection, grant) = chosen.ids();
        (grant, connection)
    });
    let grant = account.map(|(grant, _)| grant);
    let Some(limit) = store.used_up_until(run, grant, at).await? else {
        return Ok(None);
    };
    let held = store.hold_run(run, &limit, account, &words(&limit)).await?;
    tracing::info!(run_id = %run.id, until = %limit.until, "a run waits for its account");
    Ok(Some(held))
}

fn words(limit: &Limit) -> String {
    let until = paperclip_db::fmt_time(limit.until);
    match limit.is_told {
        true => format!(
            "The AI account of this agent is used up until {until}, as its provider said. The \
             work waits until then."
        ),
        false => format!(
            "The AI account of this agent is used up, and its provider did not say until when. \
             The work waits, and tries again after {until}."
        ),
    }
}
