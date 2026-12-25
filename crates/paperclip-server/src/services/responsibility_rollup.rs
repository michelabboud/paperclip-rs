//! How a responsibility stands, and what the work under it says (W4-32; TS
//! `buildResponsibilityRollup` and `buildWorkSummary` of
//! `services/responsibilities.ts`). Plan:
//! `docs/plans/parity/w4-32-responsibility-summaries.md`.

use paperclip_db::responsibility_rollup::{
    Assignee, ProjectUnder, RoutineUnder, TaskCounts, Under,
};
use serde_json::{Value, json};
use time::format_description::well_known::{Iso8601, Rfc3339};
use time::{Date, Duration, OffsetDateTime};

use crate::responsibility_bars as bars;

/// Older than this a reading says little.
const STALE_AFTER: Duration = Duration::days(14);
const DUE_SOON_DAYS: i64 = 7;
/// A task that was done in these days was done lately.
pub(crate) const LATELY_DAYS: i64 = 7;
/// Of the same kind so many are named, and the others are counted.
const MOST_OF_A_KIND: usize = 5;
pub(crate) const HEALTHS: [&str; 4] = ["behind", "at_risk", "on_track", "not_measured"];

/// "1 day", "2 days".
pub(crate) fn plural<'a>(count: i64, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

/// One thing that the work says.
struct Line {
    text: String,
    /// What it is about, by its kind and its id.
    about: Option<(&'static str, String)>,
    count: i64,
}

impl Line {
    fn new(text: String, about: (&'static str, &str)) -> Self {
        Self {
            text,
            about: Some((about.0, about.1.to_owned())),
            count: 1,
        }
    }
}

/// What the work says, in the order in which it is shown.
#[derive(Default)]
struct Signals(Vec<Value>);

impl Signals {
    fn add(&mut self, (kind, tone): (&str, &str), lines: impl IntoIterator<Item = Line>) {
        for line in lines {
            let (about, id) = line.about.unzip();
            self.0.push(json!({
                "kind": kind, "tone": tone, "text": line.text,
                "refType": about, "refId": id, "count": line.count,
            }));
        }
    }

    /// As [`Self::add`], but with the last ones as a number. `more` is what is
    /// said about one of them and about many.
    fn add_some(&mut self, kind: (&str, &str), mut lines: Vec<Line>, more: (&str, &str)) {
        if lines.len() > MOST_OF_A_KIND {
            let count = lines.drain(MOST_OF_A_KIND..).map(|line| line.count).sum();
            lines.push(Line {
                text: format!("{count} more {}", plural(count, more.0, more.1)),
                about: None,
                count,
            });
        }
        self.add(kind, lines);
    }
}

/// How many days a project still has, when it is not finished.
fn days_left(project: &ProjectUnder, today: Date) -> Option<i64> {
    if project.archived_at.is_some() || ["completed", "cancelled"].contains(&&*project.status) {
        return None;
    }
    let target = Date::parse(project.target.as_deref()?, &Iso8601::DATE).ok()?;
    Some((target - today).whole_days())
}

fn by_name(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// The day of a time as it is stored.
fn day(time: &str) -> &str {
    time.get(..10).unwrap_or(time)
}

/// How a run of a routine went, in words.
fn outcome(status: &str) -> &str {
    match status {
        "skipped" => "was skipped",
        "coalesced" => "merged into another run",
        "issue_created" => "created a task",
        "received" => "started",
        other => other,
    }
}

fn is_active(routine: &RoutineUnder) -> bool {
    !["archived", "paused"].contains(&&*routine.status)
}

fn failed(routine: &RoutineUnder) -> bool {
    is_active(routine) && matches!(&routine.last, Some((status, _)) if status == "failed")
}

fn routine_line(routine: &RoutineUnder) -> Line {
    let title = &routine.title;
    let text = match &routine.last {
        _ if routine.status == "paused" => format!("{title} is paused"),
        Some((_, at)) if failed(routine) => {
            format!("{title} failed on its last run ({})", day(at))
        }
        last => {
            let mut text = format!("{title} is active");
            if let Some((status, at)) = last {
                text += &format!(", last run {} on {}", outcome(status), day(at));
            }
            if let Some(next) = &routine.next_at {
                text += &format!(", next run {}", day(next));
            }
            text
        }
    };
    Line::new(text, ("routine", &routine.id))
}

/// The metric as it is shown, and for how many days it was not read when that
/// is too long. Null without one.
fn metric_json(row: &Value, now: OffsetDateTime) -> (Value, Option<i64>) {
    let Some(metric) = bars::bar_metric_from_row(row) else {
        return (Value::Null, None);
    };
    let current = bars::row_number(row, "metricCurrent");
    let read_at = row["metricUpdatedAt"].as_str();
    let age = read_at.and_then(|at| OffsetDateTime::parse(at, &Rfc3339).ok());
    let age = age.map(|at| now - at).filter(|_| current.is_some());
    let stale = age.filter(|age| *age > STALE_AFTER);
    let shown = json!({
        "kind": metric.kind,
        "name": metric.name,
        "unit": metric.unit,
        "direction": metric.direction,
        "target": metric.target,
        "low": metric.low,
        "high": metric.high,
        "current": current,
        "attainment": bars::attainment(&metric, current),
        "statusRule": bars::status_rule(&metric),
        "updatedAt": read_at,
        "stale": stale.is_some(),
    });
    (shown, stale.map(Duration::whole_days))
}

/// Projects by how late they are, the latest first, and those that are due
/// soon.
fn projects_due(under: &Under, today: Date) -> [Vec<(&ProjectUnder, i64)>; 2] {
    let dated = under.projects.iter();
    let mut dated: Vec<_> = dated
        .filter_map(|project| Some((project, days_left(project, today)?)))
        .collect();
    dated.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| by_name(&a.0.name, &b.0.name)));
    let (late, mut soon): (Vec<_>, Vec<_>) = dated.into_iter().partition(|(_, left)| *left < 0);
    soon.retain(|(_, left)| *left <= DUE_SOON_DAYS);
    [late, soon]
}

fn work_summary(row: &Value, stale: Option<i64>, under: &Under, today: Date) -> Vec<Value> {
    const BAD: &str = "attention";
    let mut all = Signals::default();
    let stale = stale.map(|days| {
        let name = row["metricName"].as_str().unwrap_or_default().trim();
        let days = format!("{days} {}", plural(days, "day", "days"));
        let id = row["id"].as_str().unwrap_or_default();
        Line::new(
            format!("{name} was last updated {days} ago"),
            ("responsibility", id),
        )
    });
    all.add(("metric_stale", BAD), stale);

    let [late, soon] = projects_due(under, today);
    let late = late.iter().map(|(project, left)| {
        let days = format!("{} {}", -left, plural(-left, "day", "days"));
        let text = format!("{} is {days} past its target date", project.name);
        Line::new(text, ("project", &project.id))
    });
    let more = (
        "project is past the target date",
        "projects are past the target date",
    );
    all.add_some(("project_late", BAD), late.collect(), more);

    let routines = |which: fn(&RoutineUnder) -> bool| -> Vec<Line> {
        let which = under.routines.iter().filter(|routine| which(routine));
        which.map(routine_line).collect()
    };
    let more = (
        "routine failed on the last run",
        "routines failed on the last run",
    );
    all.add_some(("routine_failed", BAD), routines(failed), more);

    let blocked = under.blocked.iter();
    let blocked =
        blocked.map(|task| Line::new(format!("{} is blocked", task.title), ("issue", &task.id)));
    let more = ("task is blocked", "tasks are blocked");
    all.add_some(("task_blocked", BAD), blocked.collect(), more);

    let soon = soon.iter().map(|(project, left)| {
        let when = match left {
            0 => "today".to_owned(),
            1 => "tomorrow".to_owned(),
            days => format!("in {days} days"),
        };
        let text = format!("{} is due {when}", project.name);
        Line::new(text, ("project", &project.id))
    });
    let more = ("project is due soon", "projects are due soon");
    all.add_some(("project_due_soon", "neutral"), soon.collect(), more);

    let more = ("routine is paused", "routines are paused");
    let paused = routines(|routine| routine.status == "paused");
    all.add_some(("routine_paused", "neutral"), paused, more);

    add_assignees(&mut all, under);

    let count = under.counts.done_lately;
    let done = (count > 0).then(|| Line {
        text: format!(
            "{count} {} completed in the last {LATELY_DAYS} days",
            plural(count, "task", "tasks")
        ),
        about: None,
        count,
    });
    all.add(("tasks_completed_recently", "good"), done);

    let active = routines(|routine| is_active(routine) && !failed(routine));
    let more = ("routine is active", "routines are active");
    all.add_some(("routine_active", "good"), active, more);
    all.0
}

/// Who has how many open tasks, the most first.
fn add_assignees(all: &mut Signals, under: &Under) {
    let mut assignees: Vec<_> = under.assignees.iter().collect();
    assignees.sort_by(|a, b| {
        let name = |one: &Assignee| one.name.clone().unwrap_or_default();
        let most = b.count.cmp(&a.count);
        most.then_with(|| by_name(&name(a), &name(b)))
    });
    let (mut agents, mut people, mut nobody) = (Vec::new(), Vec::new(), Vec::new());
    for one in assignees {
        let tasks = format!("{} open {}", one.count, plural(one.count, "task", "tasks"));
        let name = |unknown| one.name.as_deref().unwrap_or(unknown);
        let (list, text, about) = match (&one.agent, &one.person) {
            (Some(id), _) => {
                let text = format!("{tasks} with {}", name("an agent"));
                (&mut agents, text, Some(("agent", id.clone())))
            }
            (None, Some(id)) => {
                let text = format!("{tasks} with {}", name("a person"));
                (&mut people, text, Some(("user", id.clone())))
            }
            (None, None) => (&mut nobody, format!("{tasks} not assigned to anyone"), None),
        };
        list.push(Line {
            text,
            about,
            count: one.count,
        });
    }
    let more = (
        "open task with other agents",
        "open tasks with other agents",
    );
    all.add_some(("tasks_open_agent", "neutral"), agents, more);
    let more = (
        "open task with other people",
        "open tasks with other people",
    );
    all.add_some(("tasks_open_person", "neutral"), people, more);
    all.add(("tasks_open_unassigned", "neutral"), nobody);
}

/// How the responsibility in this row stands, with what is under it.
pub(crate) fn rollup_json(row: &Value, under: &Under, now: OffsetDateTime) -> Value {
    let (metric, stale) = metric_json(row, now);
    let computed = bars::health_from_attainment(metric["attainment"].as_f64());
    let set = row["healthOverride"].as_str();
    let set = set.filter(|set| ["behind", "at_risk", "on_track"].contains(set));
    let today = now.date();
    let [late, _] = projects_due(under, today);
    let late = late.iter().map(|(project, left)| {
        json!({ "id": project.id, "name": project.name, "targetDate": project.target,
                "daysOverdue": -left })
    });
    let ahead = under.projects.iter();
    let ahead = ahead.filter(|project| days_left(project, today).is_some());
    let next_due = ahead.filter_map(|project| project.target.as_deref()).min();
    let routines = under.routines.iter();
    let routines: Vec<_> = routines
        .filter(|routine| routine.status != "archived")
        .collect();
    let mut agents: Vec<&str> = Vec::new();
    for agent in routines
        .iter()
        .filter_map(|routine| routine.agent.as_deref())
    {
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    let measured = bars::bar_metric_from_row(row);
    let current = bars::row_number(row, "metricCurrent");
    let counts = &under.counts;
    json!({
        "health": set.unwrap_or(computed),
        "computedHealth": computed,
        "healthOverridden": set.is_some(),
        "statusSentence": bars::status_sentence(measured.as_ref(), current),
        "metric": metric,
        "workSummary": work_summary(row, stale, under, today),
        "projects": under.projects.len(),
        "routines": routines.len(),
        "routineAgentIds": agents,
        "openTasks": counts.open,
        "blockedTasks": counts.blocked,
        "agentTasks": counts.with_agents,
        "userTasks": counts.with_people,
        "doneTasks": counts.done,
        "nextDueAt": next_due,
        "overdueProjects": late.collect::<Vec<_>>(),
    })
}

/// The projects under a responsibility, with how far each is.
pub(crate) fn project_json(project: &ProjectUnder, progress: Option<&(i64, i64)>) -> Value {
    json!({
        "linkId": project.link,
        "id": project.id,
        "name": project.name,
        "status": project.status,
        "targetDate": project.target,
        "leadAgentId": project.lead,
        "archivedAt": project.archived_at,
        "progress": progress.map(|(done, total)| json!({ "done": done, "total": total })),
    })
}

pub(crate) fn routine_json(routine: &RoutineUnder) -> Value {
    let last = routine.last_that_ran.as_ref().map(|(status, at)| {
        let outcome = match status.as_str() {
            "completed" => "succeeded",
            "failed" => "failed",
            _ => "running",
        };
        json!({ "outcome": outcome, "at": at })
    });
    json!({
        "linkId": routine.link,
        "membership": if routine.link.is_some() { "direct" } else { "project" },
        "id": routine.id,
        "title": routine.title,
        "status": routine.status,
        "assigneeAgentId": routine.agent,
        "projectId": routine.project,
        "lastRun": last,
    })
}

/// The open tasks of all responsibilities together, as numbers.
pub(crate) fn task_totals(counts: &TaskCounts) -> [(&'static str, i64); 4] {
    [
        ("openTasks", counts.open),
        ("agentTasks", counts.with_agents),
        ("userTasks", counts.with_people),
        ("blockedTasks", counts.blocked),
    ]
}

#[cfg(test)]
mod tests {
    use paperclip_db::responsibility_rollup::BlockedTask;
    use time::macros::datetime;

    use super::*;

    const NOW: OffsetDateTime = datetime!(2026-12-25 10:00 UTC);

    fn project(name: &str, target: &str, status: &str) -> ProjectUnder {
        ProjectUnder {
            link: format!("l-{name}"),
            id: format!("p-{name}"),
            name: name.to_owned(),
            status: status.to_owned(),
            target: Some(target.to_owned()),
            lead: None,
            archived_at: None,
        }
    }

    fn routine(title: &str, status: &str, last: Option<(&str, &str)>) -> RoutineUnder {
        RoutineUnder {
            link: None,
            id: format!("r-{title}"),
            title: title.to_owned(),
            status: status.to_owned(),
            agent: Some("ada".to_owned()),
            project: None,
            last: last.map(|(status, at)| (status.to_owned(), at.to_owned())),
            last_that_ran: None,
            next_at: Some("2026-12-26T09:00:00.000Z".to_owned()),
        }
    }

    fn said(rollup: &Value) -> Vec<(&str, &str)> {
        let all = rollup["workSummary"].as_array().unwrap().iter();
        all.map(|one| (one["kind"].as_str().unwrap(), one["text"].as_str().unwrap()))
            .collect()
    }

    #[test]
    fn what_needs_a_look_comes_first() {
        let under = Under {
            counts: TaskCounts {
                open: 4,
                done_lately: 1,
                ..TaskCounts::default()
            },
            assignees: vec![
                Assignee {
                    agent: None,
                    person: None,
                    name: None,
                    count: 1,
                },
                Assignee {
                    agent: None,
                    person: Some("u".to_owned()),
                    name: None,
                    count: 1,
                },
                Assignee {
                    agent: Some("a".to_owned()),
                    person: None,
                    name: Some("Ada".to_owned()),
                    count: 2,
                },
            ],
            blocked: vec![BlockedTask {
                id: "t".to_owned(),
                title: "Ship".to_owned(),
            }],
            projects: vec![
                project("Soon", "2026-12-26", "in_progress"),
                project("Now", "2026-12-25", "in_progress"),
                project("Old", "2026-12-24", "in_progress"),
                project("Older", "2026-12-20", "in_progress"),
                project("Done", "2026-12-01", "completed"),
                project("Far", "2027-01-02", "in_progress"),
            ],
            routines: vec![
                routine(
                    "Bad",
                    "active",
                    Some(("failed", "2026-12-24T09:00:00.000Z")),
                ),
                routine("New", "active", None),
                routine("Off", "paused", None),
                routine("Old", "archived", None),
                routine(
                    "Well",
                    "active",
                    Some(("coalesced", "2026-12-24T09:00:00.000Z")),
                ),
            ],
        };
        let row = json!({ "id": "d", "metricName": "Tickets", "metricKind": "volume",
            "metricTarget": 10.0, "metricCurrent": 8.0,
            "metricUpdatedAt": "2026-12-10T09:00:00.000Z", "healthOverride": null });
        let rollup = rollup_json(&row, &under, NOW);
        assert_eq!(
            said(&rollup),
            [
                ("metric_stale", "Tickets was last updated 15 days ago"),
                ("project_late", "Older is 5 days past its target date"),
                ("project_late", "Old is 1 day past its target date"),
                ("routine_failed", "Bad failed on its last run (2026-12-24)"),
                ("task_blocked", "Ship is blocked"),
                ("project_due_soon", "Now is due today"),
                ("project_due_soon", "Soon is due tomorrow"),
                ("routine_paused", "Off is paused"),
                ("tasks_open_agent", "2 open tasks with Ada"),
                ("tasks_open_person", "1 open task with a person"),
                (
                    "tasks_open_unassigned",
                    "1 open task not assigned to anyone"
                ),
                (
                    "tasks_completed_recently",
                    "1 task completed in the last 7 days"
                ),
                ("routine_active", "New is active, next run 2026-12-26"),
                (
                    "routine_active",
                    "Well is active, last run merged into another run on 2026-12-24, \
                     next run 2026-12-26"
                ),
            ]
        );
        assert_eq!(rollup["health"], "at_risk");
        assert_eq!(rollup["metric"]["stale"], true);
        assert_eq!(rollup["nextDueAt"], "2026-12-20");
        assert_eq!(rollup["overdueProjects"][1]["daysOverdue"], 1);
        assert_eq!(rollup["projects"], 6);
        assert_eq!(rollup["routines"], 4);
        assert_eq!(rollup["routineAgentIds"], json!(["ada"]));
    }

    #[test]
    fn many_of_a_kind_are_counted() {
        let names = ["a", "b", "c", "d", "e", "f", "g"];
        let under = Under {
            assignees: names
                .map(|name| Assignee {
                    agent: Some(name.to_owned()),
                    person: None,
                    name: Some(name.to_owned()),
                    count: 2,
                })
                .to_vec(),
            blocked: names[..6]
                .iter()
                .map(|name| BlockedTask {
                    id: (*name).to_owned(),
                    title: (*name).to_owned(),
                })
                .collect(),
            ..Under::default()
        };
        let row = json!({ "id": "d", "healthOverride": "behind" });
        let rollup = rollup_json(&row, &under, NOW);
        let said = said(&rollup);
        assert_eq!(said.len(), 12);
        assert_eq!(said[5], ("task_blocked", "1 more task is blocked"));
        // Four tasks, with two agents.
        assert_eq!(said[11].1, "4 more open tasks with other agents");
        assert_eq!(rollup["workSummary"][11]["count"], 4);
        assert_eq!(rollup["workSummary"][11]["refType"], Value::Null);
        assert_eq!(rollup["health"], "behind");
        assert_eq!(rollup["computedHealth"], "not_measured");
        assert_eq!(rollup["healthOverridden"], true);
        assert_eq!(rollup["metric"], Value::Null);
    }
}
