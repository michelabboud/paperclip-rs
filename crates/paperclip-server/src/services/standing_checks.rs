//! What an agent that woke up by itself is told of its standing checks (W4-21;
//! TS `buildStandingCheckGuidance` of `services/routine-standing-checks.ts`).

use std::fmt::Write;

use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::standing_checks::StandingCheck;
use paperclip_db::{Store, StoreError};
use paperclip_domain::HeartbeatRun;
use serde_json::Value;

/// The checks of this agent, if it has any.
pub(crate) async fn for_run(
    store: &Store,
    run: &HeartbeatRun,
) -> Result<Option<String>, StoreError> {
    let settings = store.get_instance_settings().await?;
    if settings["experimental"]["enableResponsibilities"] != true {
        return Ok(None);
    }
    let checks = store.standing_checks(run.company_id, run.agent_id).await?;
    if checks.is_empty() {
        return Ok(None);
    }
    let ids: Vec<String> = checks.iter().map(|check| check.routine.clone()).collect();
    // Only the agent's own notes are told, no task.
    let last = store.last_checks(run.company_id, &ids, &ReadScope::System);
    let last = last.await?;
    let checks = checks
        .iter()
        .map(|check| (check, last.get(&check.routine)))
        .collect::<Vec<_>>();
    Ok(Some(told(&checks)))
}

fn told(checks: &[(&StandingCheck, Option<&Value>)]) -> String {
    let these = match checks.len() {
        1 => "this standing check".to_owned(),
        count => format!("these {count} standing checks"),
    };
    let mut told = format!(
        "Standing checks:\nYou carry out {these} each time your heartbeat wakes you. Do each one \
         now, before anything else this wake-up. A standing check never creates a task by itself: \
         create or update a task only when what you find needs work.\n"
    );
    for (index, (check, last)) in checks.iter().enumerate() {
        let (number, title, id) = (index + 1, &check.title, &check.routine);
        let _ = write!(told, "\n{number}. {title} (routine {id})\n");
        let instructions = check.instructions.as_deref().unwrap_or_default().trim();
        for line in instructions.lines() {
            let _ = writeln!(told, "   {line}");
        }
        if let Some(last) = last {
            let at = last["checkedAt"].as_str().unwrap_or_default();
            let _ = match last["outcome"] == "acted" {
                true => {
                    let note = last["note"].as_str().unwrap_or("no note");
                    writeln!(told, "   Last checked {at}: acted ({note}).")
                }
                false => writeln!(told, "   Last checked {at}: nothing needed."),
            };
        }
    }
    told.push_str(
        "\nAfter each check, report what you found: POST \
         /api/routines/{routineId}/standing-check-results with { outcome: \"nothing_needed\" | \
         \"acted\", note: one plain sentence (required when you acted), issueId: the task you \
         created or updated, if any }.\nReport once per check per wake-up, even when nothing was \
         needed. 409 means the check was paused or removed: skip it. 404 means the feature is \
         off: skip all of them. Say task, never issue, to people.",
    );
    told
}
