//! What an agent is told about writing how a responsibility stands (W4-27; TS
//! `services/responsibility-status-guidance.ts`): all of it on the task that
//! asks for it, and a reminder on other work under the responsibility.

use std::fmt::Write;

use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::status_reports::{Facts, ProjectFact, Purpose, TaskFact};
use paperclip_db::workspace_repositories::LOCAL_BOARD;
use paperclip_db::{Store, StoreError, fmt_time};
use paperclip_domain::{HeartbeatRun, Issue};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::responsibility_bars as bars;
use crate::routes_status_reports::{FRESH, MOST_DETAIL, MOST_MESSAGE};
use crate::services::authorization::agent_person;
use crate::services::trust_preset::agent_has_standard_trust;

const ORIGIN: &str = "responsibility_status_update";
const RECENTLY: Duration = Duration::days(14);
/// So many earlier reports are told of.
const REPORTS: i64 = 3;

/// The guidance for a run on this task, if there is any. Only on a local
/// server is there an operator without an account.
pub(crate) async fn for_run(
    store: &Store,
    run: &HeartbeatRun,
    issue: &Issue,
    is_local: bool,
) -> Result<Option<String>, StoreError> {
    if issue.assignee_agent_id != Some(run.agent_id) {
        return Ok(None);
    }
    let Some(purpose) = store.task_purpose(issue.id).await? else {
        return Ok(None);
    };
    let settings = store.get_instance_settings().await?;
    if settings["experimental"]["enableResponsibilities"] != true {
        return Ok(None);
    }
    // It could not write a status, so it is told nothing of the work.
    if !agent_has_standard_trust(store, run.company_id, run.agent_id, Some(run.id)).await? {
        return Ok(None);
    }
    match purpose.origin.as_str() {
        ORIGIN => asked(store, run.agent_id, &purpose).await,
        "onboarding_first_task" => Ok(None),
        _ if purpose.personal_to.is_some() || !purpose.is_standard => Ok(None),
        _ => reminder(store, run, issue, is_local).await,
    }
}

/// Everything, on the task that asks for it.
async fn asked(
    store: &Store,
    agent: Uuid,
    purpose: &Purpose,
) -> Result<Option<String>, StoreError> {
    let duty = purpose.origin_id.as_deref().map(Uuid::parse_str);
    let (Some(Ok(duty)), Some(reader)) = (duty, purpose.personal_to.as_deref()) else {
        return Ok(None);
    };
    let row = match store.get_responsibility(duty).await {
        Ok(row) => row,
        Err(StoreError::NotFound(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let person = Uuid::parse_str(reader).ok();
    // What it is told of is what it may read then, for this person.
    let scope = ReadScope::Agent {
        agent_id: agent,
        on_behalf_of: person.map(|id| id.to_string()),
    };
    let name = match person {
        None => None,
        Some(person) => match store.get_user(person).await {
            Ok(user) => Some(user.name.trim().to_owned()).filter(|name| !name.is_empty()),
            Err(StoreError::NotFound(_)) => None,
            Err(err) => return Err(err),
        },
    };
    let company = row["companyId"].as_str().and_then(|id| id.parse().ok());
    let company =
        company.ok_or_else(|| StoreError::InvalidData("company_id".to_owned(), String::new()))?;
    let area = match row["areaId"].as_str().and_then(|id| id.parse().ok()) {
        Some(area) => {
            let owner = row["ownerUserId"].as_str().unwrap_or_default();
            let area = store.get_responsibility_area_in_company(company, owner, area);
            area.await?
                .and_then(|area| Some(area["title"].as_str()?.to_owned()))
        }
        None => None,
    };
    let now = paperclip_domain::now();
    let since = fmt_time(now - RECENTLY);
    let facts = store.status_facts(company, duty, &scope, &since).await?;
    let mut reports = Vec::new();
    for report in store.status_reports(duty, REPORTS).await? {
        let by = match (&report.agent, &report.user) {
            (Some(agent), _) => store.agent_name(agent).await?,
            (None, Some(_)) => Some("a person".to_owned()),
            _ => None,
        };
        let by = by.unwrap_or_else(|| "an agent no longer here".to_owned());
        reports.push(format!(
            "- {}: \"{}\" ({by}, {})",
            label(&report.status),
            report.message,
            age(&report.at, now)
        ));
    }
    let about = About {
        row: &row,
        area: area.as_deref(),
        person: name.as_deref(),
        facts: &facts,
        reports: &reports,
    };
    Ok(Some(about.guidance(now)))
}

fn label(status: &str) -> &'static str {
    match status {
        "behind" => "Behind",
        "at_risk" => "At risk",
        "on_track" => "On track",
        _ => "Can't tell yet",
    }
}

fn age(at: &str, now: OffsetDateTime) -> String {
    let Ok(at) = OffsetDateTime::parse(at, &Rfc3339) else {
        return at.to_owned();
    };
    match (now - at).whole_days() {
        ..=0 => "today".to_owned(),
        1 => "yesterday".to_owned(),
        days => format!("{days} days ago"),
    }
}

struct About<'a> {
    row: &'a Value,
    area: Option<&'a str>,
    person: Option<&'a str>,
    facts: &'a Facts,
    /// The newest first, a line each.
    reports: &'a [String],
}

impl About<'_> {
    fn guidance(&self, now: OffsetDateTime) -> String {
        let (row, facts) = (self.row, self.facts);
        let mut text = String::new();
        let mut line = |line: &str| {
            // Writing to a string does not fail.
            let _ = writeln!(text, "{line}");
        };
        line(&format!(
            "{} asked you for an update on one of their responsibilities. You were asked because \
             you have the best view of the work under it. Write its status with the call below, \
             then mark this task done. Do not start other work here.\n\nThe responsibility:\n\
             - Title: {}",
            self.person.unwrap_or("The person who owns it"),
            row["title"].as_str().unwrap_or_default()
        ));
        if let Some(area) = self.area {
            line(&format!("- Area: {area}"));
        }
        let standard = row["standard"].as_str().map(str::trim);
        let standard = standard.filter(|text| !text.is_empty());
        line(&format!(
            "- What must be true: {}",
            standard.unwrap_or("no bar sentence yet")
        ));
        let metric = bars::bar_metric_from_row(row);
        let current = bars::row_number(row, "metricCurrent");
        line(&format!("- The number: {}", number(row, now)));
        line(&format!(
            "- What the number alone says: {}",
            bars::status_sentence(metric.as_ref(), current)
        ));
        let mut part = |title: &str, lines: Vec<String>| {
            if !lines.is_empty() {
                line(&format!("\n{title}:"));
            }
            for one in lines {
                line(&format!("- {one}"));
            }
        };
        let today = fmt_time(now);
        let is_late = |project: &&ProjectFact| {
            let target = project.target.as_deref();
            target.is_some_and(|target| day(target) < day(&today))
        };
        let (late, others): (Vec<_>, Vec<_>) = facts.projects.iter().partition(is_late);
        let late = late.iter().map(|one| {
            let due = day(one.target.as_deref().unwrap_or_default());
            format!("{} (due {due}, {})", one.name, words(&one.status))
        });
        part("Late projects", late.collect());
        let (blocked, moving): (Vec<_>, Vec<_>) =
            facts.open.iter().partition(|task| task.status == "blocked");
        let blocked = blocked.iter().map(|task| {
            let by = task.assignee.as_ref().map(|by| format!(" ({by})"));
            format!("{}{}", named(task), by.unwrap_or_default())
        });
        part("Blocked", blocked.collect());
        let mut running: Vec<String> = Vec::new();
        for one in others {
            let due = one.target.as_deref().map(|at| format!(", due {}", day(at)));
            let due = due.unwrap_or_default();
            let status = words(&one.status);
            running.push(format!("Project {} ({status}{due})", one.name));
        }
        for task in moving {
            let by = task.assignee.as_deref().unwrap_or("nobody assigned");
            running.push(format!("{} ({}, {by})", named(task), words(&task.status)));
        }
        let told = i64::try_from(facts.open.len()).unwrap_or(i64::MAX);
        if facts.open_in_all > told && !running.is_empty() {
            running.push(format!("and {} more open tasks", facts.open_in_all - told));
        }
        part("Running", running);
        let routines = facts.routines.iter().map(|one| {
            let by = one.assignee.as_ref().map(|by| format!(", {by}"));
            format!("{} ({}{})", one.title, one.status, by.unwrap_or_default())
        });
        part("Routines", routines.collect());
        let done = facts.done.iter();
        let done = done.map(|task| format!("{} ({})", named(task), age(&task.at, now)));
        part("Finished in the last 14 days", done.collect());
        if !self.reports.is_empty() {
            line("\nEarlier status reports, newest first:");
        }
        for report in self.reports {
            line(report);
        }
        let id = row["id"].as_str().unwrap_or_default();
        line(&format!(
            "\nWhat a good status is:\n\
             - status: behind, at_risk or on_track, judged against what must be true, not against \
             how busy everyone is. Use unknown only when you truly cannot tell yet, and say what \
             would tell you.\n\
             - message: one plain line, at most {MOST_MESSAGE} characters, saying why, with the \
             number when there is one. Good: \"Drifted from 2.1 s to 2.4 s as the catalogue \
             grew.\" \"Twelve straight weeks of improvement.\" \"Holding at 1.3 MB with the font \
             cleanup still to land.\" Not: \"On track.\" or \"Work is progressing.\"\n\
             - detail (optional): up to {MOST_DETAIL} characters, a couple of sentences on what \
             it depends on or what happens next. No markdown, no task ids the person would have \
             to look up.\n\
             - If the number disagrees with what you see in the work, say which you trust and \
             why. Check the work before you write; do not guess.\n\n\
             The call:\n\
             POST /api/responsibilities/{id}/status-report with {{ \"status\": \"at_risk\", \
             \"message\": \"...\", \"detail\": \"...\" }}.\n\
             201 records it as yours. 422 says what is wrong with the message: fix it and send \
             again. 403 means you no longer report on it, 409 that it is no longer active, 404 \
             that the feature is off: say so in one line and mark this task done. Use plain \
             words: responsibility, task, status; never issue or field names."
        ));
        text.trim_end().to_owned()
    }
}

/// The bar, its target and its reading.
fn number(row: &Value, now: OffsetDateTime) -> String {
    let Some(metric) = bars::bar_metric_from_row(row) else {
        return "no metric yet".to_owned();
    };
    let kind = bars::template_for(metric.kind).map_or(metric.kind, |kind| kind.label);
    let target = bars::target_text(&metric);
    let target = target.map(|text| format!(" ({})", text.to_lowercase()));
    let target = target.unwrap_or_default();
    let Some(current) = bars::row_number(row, "metricCurrent") else {
        return format!("{kind}: {}{target}; no reading yet", metric.name);
    };
    let reading = bars::reading_text(&metric, current);
    let at = row["metricUpdatedAt"].as_str();
    let at = at.map(|at| format!(" (updated {})", age(at, now)));
    let at = at.unwrap_or_default();
    format!("{kind}: {}{target}; reading {reading}{at}", metric.name)
}

/// The day of a time.
fn day(at: &str) -> &str {
    at.get(..10).unwrap_or(at)
}

fn words(status: &str) -> String {
    status.replace('_', " ")
}

fn named(task: &TaskFact) -> String {
    match &task.identifier {
        Some(identifier) => format!("{identifier} {}", task.title),
        None => task.title.clone(),
    }
}

/// On other work of the agent that reports on what it is under. A dashboard is
/// its person's, so only in runs that this person directed. One that only
/// works for them, as nobody else is named, does not count.
async fn reminder(
    store: &Store,
    run: &HeartbeatRun,
    issue: &Issue,
    is_local: bool,
) -> Result<Option<String>, StoreError> {
    let company = run.company_id;
    let works_for = store.run_works_for(run.id).await?;
    let (person, owner) = match works_for.as_deref().and_then(agent_person) {
        Some(person) => (person.clone(), person),
        None if is_local => (LOCAL_BOARD.to_owned(), Uuid::nil().to_string()),
        None => return Ok(None),
    };
    let directs = store.run_directed_by(company, run.agent_id, run.id, &person);
    if !directs.await? {
        return Ok(None);
    }
    let duties = store.duties_over(company, issue.id, &owner).await?;
    let mut mine = Vec::new();
    for (id, title) in &duties {
        let reports = reports_on(store, company, &owner, id, run.agent_id);
        if reports.await? {
            mine.push(format!("\"{title}\" (id {id})"));
        }
    }
    if mine.is_empty() {
        return Ok(None);
    }
    let which = match mine.len() {
        1 => "the responsibility",
        _ => "the responsibilities",
    };
    Ok(Some(format!(
        "You write the status of {which} this task is under: {}. When you finish, if this work \
         changed the picture, refresh it with POST /api/responsibilities/{{id}}/status-report and \
         {{ status: behind | at_risk | on_track | unknown, message: one plain line saying why, \
         optional detail }}. Skip it when nothing changed; a status counts as current for {} days.",
        mine.join(", "),
        FRESH.whole_days()
    )))
}

async fn reports_on(
    store: &Store,
    company: Uuid,
    owner: &str,
    duty: &str,
    agent: Uuid,
) -> Result<bool, StoreError> {
    use paperclip_db::status_reports::Which;
    let Ok(duty) = Uuid::parse_str(duty) else {
        return Ok(false);
    };
    let standings = store.standings(company, owner, Which::One(duty)).await?;
    let reporter = standings.first().and_then(|one| one.reporter.as_ref());
    Ok(reporter.is_some_and(|(id, _)| *id == agent.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::status_reports::RoutineFact;
    use serde_json::json;
    use time::macros::datetime;

    #[test]
    fn it_tells_how_the_work_stands() {
        let row = json!({
            "id": "d1", "title": "Mail", "standard": "Every hour", "metricKind": "volume",
            "metricName": "Hours to answer", "metricUnit": "hours",
            "metricDirection": "at_most", "metricTarget": 4.0, "metricCurrent": 6.0,
            "metricUpdatedAt": "2026-01-07T10:00:00.000Z",
        });
        let task = |title: &str, status: &str, assignee: Option<&str>| TaskFact {
            identifier: Some("A-1".to_owned()),
            title: title.to_owned(),
            status: status.to_owned(),
            assignee: assignee.map(str::to_owned),
            at: "2026-01-09T11:00:00.000Z".to_owned(),
        };
        let project = |name: &str, target: Option<&str>| ProjectFact {
            name: name.to_owned(),
            status: "in_progress".to_owned(),
            target: target.map(str::to_owned),
        };
        let facts = Facts {
            open: vec![
                task("Wait", "blocked", None),
                task("Sort", "in_progress", Some("Writer")),
            ],
            open_in_all: 5,
            done: vec![task("Read", "done", None)],
            projects: vec![
                project("Old", Some("2026-01-01")),
                project("New", Some("2026-01-10")),
            ],
            routines: vec![RoutineFact {
                title: "Look".to_owned(),
                status: "active".to_owned(),
                assignee: None,
            }],
        };
        let about = About {
            row: &row,
            area: Some("Office"),
            person: Some("Ann"),
            facts: &facts,
            reports: &["- Behind: \"Slow\" (Writer, yesterday)".to_owned()],
        };
        let text = about.guidance(datetime!(2026-01-10 12:00 UTC));
        for part in [
            "Ann asked you",
            "- Title: Mail\n- Area: Office\n- What must be true: Every hour\n- The number: ",
            ": Hours to answer (at most 4); reading 6 (updated 3 days ago)\n",
            "alone says: Hours to answer: 6 against a target of at most 4\n",
            "\nLate projects:\n- Old (due 2026-01-01, in progress)\n\nBlocked:\n- A-1 Wait\n\n\
             Running:\n- Project New (in progress, due 2026-01-10)\n- A-1 Sort (in progress, \
             Writer)\n- and 3 more open tasks\n\nRoutines:\n- Look (active)\n\nFinished in the \
             last 14 days:\n- A-1 Read (yesterday)\n\nEarlier status reports, newest first:\n\
             - Behind: \"Slow\" (Writer, yesterday)\n\nWhat a good status is:",
            "POST /api/responsibilities/d1/status-report with { \"status\"",
        ] {
            assert!(text.contains(part), "{part}\n---\n{text}");
        }
    }
}
