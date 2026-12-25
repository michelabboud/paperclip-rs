//! What an agent is told in a conversation about automating a task (W4-21; TS
//! `services/automation-conversation-guidance.ts`).

use std::fmt::Write;

use paperclip_db::automation_talks::Talk;
use paperclip_db::routine_offers::Repeated;
use paperclip_db::{Store, StoreError};
use paperclip_domain::HeartbeatRun;
use serde_json::Value;
use time::Duration;
use uuid::Uuid;

use crate::automation_rules::hint;
use crate::services::dashboard_guidance::{person_name, told_answers};
use crate::services::trust_preset::agent_has_standard_trust;

/// So many earlier proposals are told of.
const PROPOSALS: i64 = 3;
/// So much of what the task says is told, in characters.
const MOST_DESCRIPTION: usize = 1500;

/// The guidance for a run on this task, when that is a conversation about
/// automating a task that its agent holds.
pub(crate) async fn for_run(
    store: &Store,
    run: &HeartbeatRun,
    issue: Uuid,
) -> Result<Option<String>, StoreError> {
    let talk = store.automation_talk(issue).await?;
    let Some(talk) = talk.filter(|talk| talk.agent == Some(run.agent_id)) else {
        return Ok(None);
    };
    let settings = store.get_instance_settings().await?;
    if settings["experimental"]["enableResponsibilities"] != true {
        return Ok(None);
    }
    // It could not propose either.
    let (company, agent) = (talk.company, run.agent_id);
    if !agent_has_standard_trust(store, company, agent, Some(run.id)).await? {
        return Ok(None);
    }
    // It was made private since, so it is not for this agent to read.
    let task = store.task_to_repeat(company, talk.task).await?;
    let Some(task) = task.filter(|task| !task.is_private) else {
        return Ok(None);
    };
    let Some(name) = store.agent_name(&agent.to_string()).await? else {
        return Ok(None);
    };
    let under = store
        .duties_with_task(company, &talk.person, talk.task)
        .await?;
    let cards = store.automation_proposals(&talk, PROPOSALS).await?;
    let about = About {
        task: &task,
        person: person_name(store, &talk.person).await?,
        agent: &name,
        wakes_each: store.wakes_each(company, agent).await?,
        under: under.into_iter().map(|one| one.title).collect(),
        proposals: cards.iter().map(told_of).collect(),
    };
    let mut text = about.guidance(&talk);
    text.push_str(&told_answers(store, talk.id).await?);
    Ok(Some(text))
}

/// An earlier proposal, in a line.
fn told_of((payload, status, result): &(Value, String, Value)) -> String {
    let said = |key: &str| payload[key].as_str().unwrap_or_default();
    let state = match (status.as_str(), result["outcome"].as_str()) {
        ("pending", _) => "waiting for the person",
        (_, Some("declined")) => "the person said it is not right",
        (_, Some("replaced")) => "replaced by a later proposal",
        (_, Some("accepted")) => "accepted and set up",
        _ => "closed",
    };
    format!("- \"{}\" ({}): {state}", said("title"), said("startLabel"))
}

/// "every 30 minutes", "every 2 hours", "every day".
fn each(interval: Duration) -> String {
    let rounded = |of: f64, size: f64| (of / size).round() as i64;
    let minutes = rounded(interval.as_seconds_f64(), 60.0);
    if minutes < 60 {
        return match minutes {
            ..=1 => "every minute".to_owned(),
            _ => format!("every {minutes} minutes"),
        };
    }
    let hours = rounded(minutes as f64, 60.0);
    if hours < 24 {
        return match hours {
            1 => "every hour".to_owned(),
            _ => format!("every {hours} hours"),
        };
    }
    match rounded(hours as f64, 24.0) {
        1 => "every day".to_owned(),
        days => format!("every {days} days"),
    }
}

struct About<'a> {
    task: &'a Repeated,
    person: Option<String>,
    agent: &'a str,
    /// How often the agent wakes up by itself, if it does.
    wakes_each: Option<Duration>,
    /// The responsibilities that the task is under.
    under: Vec<String>,
    /// The newest first, a line each.
    proposals: Vec<String>,
}

const HOW: &str = r#"
How to hold the conversation:
1. Open with one or two sentences saying what you understand the task to be and how it could run without them.
2. Ask at most two short questions, only what you cannot work out yourself, in one questions card (an ask_user_questions interaction) with continuationPolicy wake_assignee. Prefer choices the person can tap over free text. Skip the questions when you already know enough.
3. Propose one automation with the call below. Then post one short line saying the proposal is ready, and mark this task done. The card stays open for the person after the task is done.
4. If the person says the proposal is not right, or replies, you are woken here: ask what to change, or propose again. A new proposal replaces the waiting one, so there is only ever one.

How it can start (pick the one that fits the work):
- schedule: on a cadence, for work that comes round at known times (a weekly report, a monthly reconciliation). trigger { kind: "schedule", cadence: { frequency: daily | weekdays | weekly | monthly, dayOfWeek for weekly (monday..sunday), dayOfMonth for monthly (1-28), time "HH:MM" in the person's local time } }.
- webhook: when another system calls in, for work that reacts to something arriving (a new ticket, a form submitted, a pull request opened). trigger { kind: "webhook", caller: in words, what should call it and when }. After accepting, the person gets the address to call and the secret to give that system; each call starts one run."#;

const NO_CHECK: &str = "- standing_check is not available: you do not wake up on your own (no heartbeat), so a \
     standing check would never run. For watching work, propose a schedule that checks at \
     sensible times instead.";

const WHAT_IS_GOOD: &str = r#"
What makes a good automation:
- title says what is done each time, in a few words ("Triage new support tickets").
- instructions stand on their own: what each time should do and deliver, written out in full, with no {{placeholders}}. Each run starts fresh from them.
- It does the work the person did by hand, no more. If part of it needs their judgement, say in the instructions what you will hand back to them."#;

/// Examples of the call.
pub(crate) const ON_SCHEDULE: &str = r#"{"title":"Send the weekly investor update","instructions":"Collect this week's pipeline changes and send the update to the investor list.","trigger":{"kind":"schedule","cadence":{"frequency":"weekly","dayOfWeek":"friday","time":"16:00"}}}"#;
pub(crate) const BY_WEBHOOK: &str = r#"{"title":"Triage new support tickets","instructions":"Read the new ticket, label it by product area and urgency, and assign it.","trigger":{"kind":"webhook","caller":"The help desk, each time a ticket is opened"}}"#;
pub(crate) const AS_CHECK: &str = r#"{"title":"Chase candidates waiting on us","instructions":"Look through open hiring tasks for candidates who have waited more than two days for a reply.","trigger":{"kind":"standing_check","lookFor":"Candidates waiting more than two days for a reply","whenFound":"Draft the reply and create a task for the hiring manager to send it"}}"#;

const ANSWERS: &str = "201 shows the card in this conversation. 400 or 422 says what is wrong: fix it and send \
     again. 409 means this conversation was cancelled or the task was already automated, and 404 \
     that the feature is off: say so and stop. Use plain words with the person: task, automation, \
     schedule, webhook, standing check; never issue, interaction, cron, trigger or field names.";

impl About<'_> {
    fn guidance(&self, talk: &Talk) -> String {
        let person = self.person.as_deref().unwrap_or("the person");
        let task = self.task;
        let mut text = String::new();
        // Writing to a string does not fail.
        let mut line = |line: &str| {
            let _ = writeln!(text, "{line}");
        };
        line(&format!(
            "This task is a conversation with {person} about turning one of their manual tasks \
             into an automation that runs without them. End it with ONE proposed automation they \
             can accept with one tap. You never set it up yourself: only the person can, by \
             accepting your proposal.\n\nThe task to automate:"
        ));
        let name = task.identifier.as_ref().map(|name| format!(" ({name})"));
        line(&format!(
            "- Title: {}{}",
            task.title,
            name.unwrap_or_default()
        ));
        let by = match task.agent {
            Some(_) => "with an agent",
            None => "done by hand",
        };
        line(&format!("- Status: {}, {by}", task.status));
        let said = task.description.as_deref().map(str::trim);
        if let Some(said) = said.filter(|said| !said.is_empty()) {
            let end = said.char_indices().nth(MOST_DESCRIPTION);
            let told = end.map_or(said.to_owned(), |(end, _)| format!("{}…", &said[..end]));
            line(&format!("- What it says: {told}"));
        }
        if !self.under.is_empty() {
            let under = self.under.join(", ");
            line(&format!("- Filed under the responsibilities: {under}"));
        }
        line(&match hint(&task.title) {
            Some(hint) => format!(
                "- The quick suggestion the person saw (a guess from the title; confirm or \
                 change it): {}",
                hint.why
            ),
            None => "- The person saw no quick suggestion: the title did not say how it could \
                     start."
                .to_owned(),
        });
        if !self.proposals.is_empty() {
            line("\nYour proposals in this conversation, newest first:");
            for proposal in &self.proposals {
                line(proposal);
            }
        }
        line(HOW);
        match self.wakes_each {
            Some(interval) => line(&format!(
                "- standing_check: you carry it out each time your heartbeat wakes you ({}), for \
                 work that watches for a condition (something overdue, waiting too long, stale). \
                 No task is created unless you find something. trigger {{ kind: \
                 \"standing_check\", lookFor: what you look for, whenFound: what you do when you \
                 find it }}.",
                each(interval)
            )),
            None => line(NO_CHECK),
        }
        line(WHAT_IS_GOOD);
        line(&format!(
            "- You ({}) run it; it is filed under the same responsibilities as the task.\n\nThe \
             call:\nPOST /api/issues/{}/automation-proposals with {{ title, instructions, \
             trigger, message (optional, one plain sentence to the person) }}. Examples:",
            self.agent, talk.id
        ));
        line(&format!("- {ON_SCHEDULE}\n- {BY_WEBHOOK}"));
        if self.wakes_each.is_some() {
            line(&format!("- {AS_CHECK}"));
        }
        line(ANSWERS);
        text.truncate(text.trim_end().len());
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn how_often_is_said_in_words() {
        for (seconds, words) in [
            (20, "every minute"),
            (1800, "every 30 minutes"),
            (3600, "every hour"),
            (7200, "every 2 hours"),
            (86_400, "every day"),
            (259_200, "every 3 days"),
        ] {
            assert_eq!(each(Duration::seconds(seconds)), words);
        }
    }
}
