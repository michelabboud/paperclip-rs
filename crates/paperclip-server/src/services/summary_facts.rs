//! What the two summaries of responsibilities are made of (W4-32; TS
//! `services/responsibility-summaries.ts`). A model is told these facts and
//! nothing else, and the text that is composed here has no others either. Plan:
//! `docs/plans/parity/w4-32-responsibility-summaries.md`.

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use serde_json::{Value, json};
use time::format_description::well_known::{Iso8601, Rfc3339};
use time::{Date, Duration, OffsetDateTime};

use super::responsibility_rollup::plural;
use crate::responsibility_bars::{self as bars, BarMetric};
use crate::routes_ai_connections::LOCAL_BOARD;

const MOST_NAME: usize = 120;
const MOST_BAR: usize = 300;
const MOST_NOTE: usize = 200;
const MOST_SIGNAL: usize = 160;
/// Of all facts, as JSON.
const MOST_BYTES: usize = 12_000;
/// What was done in this time is still named.
const RECENT: Duration = Duration::days(14);

/// Responsibilities of the operator of this machine have this owner.
const NOBODYS_ID: &str = "00000000-0000-0000-0000-000000000000";

const NOTE: &str = "The data records each item's status, dates and assignee. It does not record how much any item changes a metric.";

/// The reason when neither the work nor a reading explains the status.
pub(crate) const NO_WORK_REASON: &str = "nothing under it is late or blocked";

pub(crate) const BEHIND: &str = "behind";
pub(crate) const AT_RISK: &str = "at risk";
pub(crate) const ON_TRACK: &str = "on track";
pub(crate) const NOT_MEASURED: &str = "not measured";
pub(crate) const NOBODY: &str = "nobody";

/// One of the responsibilities of a person.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DutyFact {
    pub name: String,
    pub area: Option<String>,
    pub status: &'static str,
    #[serde(rename = "statusSetByYou", skip_serializing_if = "Option::is_none")]
    pub set_by_owner: Option<bool>,
    pub number: String,
    /// Where the reading stands, to be read after a colon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standing: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attainment: Option<f64>,
    /// The one thing that says most about why it is where it is.
    pub reason: String,
    pub reason_from_work: bool,
    pub reading_days_old: Option<i64>,
    pub reading_stale: bool,
    pub holding_back: Vec<String>,
    pub going_well: Vec<String>,
    pub open_tasks: i64,
    pub blocked_tasks: i64,
    pub late_projects: usize,
    pub nothing_filed: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ByStatus {
    pub behind: i64,
    pub at_risk: i64,
    pub on_track: i64,
    pub not_measured: i64,
}

/// What there is under any responsibility.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AllWork {
    pub open_tasks: i64,
    pub blocked_tasks: i64,
    pub unfinished_projects: i64,
    pub late_projects: i64,
}

/// All responsibilities of a person.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StandFacts {
    pub summary: &'static str,
    pub today: String,
    pub active_responsibilities: usize,
    pub by_status: ByStatus,
    /// The area of more than half of what is behind or at risk.
    pub most_trouble_under_area: Option<String>,
    pub on_track_names: Vec<String>,
    /// The worst first.
    pub responsibilities: Vec<DutyFact>,
    pub more_responsibilities: usize,
    pub proposed_for_you_to_confirm: Vec<String>,
    pub more_proposed: usize,
    pub totals: AllWork,
    pub work_under_no_responsibility: Value,
    pub note: &'static str,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectFact {
    pub name: String,
    pub status: String,
    pub target_date: Option<String>,
    #[serde(rename = "daysPastTarget", skip_serializing_if = "Option::is_none")]
    pub days_late: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_in_days: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskFact {
    pub name: String,
    pub identifier: Option<String>,
    pub status: String,
    /// "you", the name of an agent, "another person" or "nobody".
    pub assigned_to: String,
    pub filed_via: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RoutineFact {
    pub name: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run_failed: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MetricFact {
    pub kind: String,
    pub name: String,
    pub unit: Option<String>,
    pub bar: Option<String>,
    pub reading: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distance_outside: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standing: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_rule: Option<String>,
    pub last_reading_days_ago: Option<i64>,
    pub reading_stale: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkCounts {
    pub open_tasks: i64,
    pub blocked_tasks: i64,
    pub done_tasks: i64,
    pub completed_recently: i64,
    pub unassigned_open_tasks: i64,
    pub projects: i64,
    pub routines: i64,
}

/// One responsibility and the work under it.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NumberFacts {
    pub summary: &'static str,
    pub today: String,
    pub responsibility: String,
    pub lifecycle: String,
    pub bar: Option<String>,
    pub status: &'static str,
    /// When the owner set the status: what the number alone says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_from_number_alone: Option<&'static str>,
    #[serde(rename = "yourNoteOnStatus", skip_serializing_if = "Option::is_none")]
    pub note_on_status: Option<String>,
    pub number: String,
    pub metric: Option<MetricFact>,
    pub run_by: Option<String>,
    pub counts: WorkCounts,
    /// Late ones first, then unfinished ones.
    pub projects: Vec<ProjectFact>,
    /// Blocked ones first, then other open ones.
    pub tasks: Vec<TaskFact>,
    pub routines: Vec<RoutineFact>,
    pub signals: Vec<String>,
    pub nothing_filed: bool,
    pub note: &'static str,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum Facts {
    Stand(Box<StandFacts>),
    Number(Box<NumberFacts>),
}

/// Facts, with what decides whether an older text can still be shown.
#[derive(Debug, Clone)]
pub(crate) struct Built {
    pub facts: Facts,
    /// Everything that the facts can name.
    pub items: BTreeSet<String>,
    /// The statuses and numbers that a text says.
    pub headline: String,
    /// A model has nothing to add.
    pub is_trivial: bool,
}

/// On one line and not longer than this.
fn clip(text: &str, most: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= most {
        return text;
    }
    let cut: String = text.chars().take(most - 1).collect();
    format!("{}…", cut.trim_end())
}

fn name_of(row: &Value, key: &str) -> String {
    clip(row[key].as_str().unwrap_or_default(), MOST_NAME)
}

fn words(name: &str) -> String {
    name.replace('_', " ")
}

fn list<'a>(row: &'a Value, key: &str) -> &'a [Value] {
    row[key].as_array().map_or(&[], Vec::as_slice)
}

fn number(row: &Value, key: &str) -> i64 {
    row[key].as_i64().unwrap_or_default()
}

/// "1 day", "2 days".
pub(crate) fn count(count: i64, one: &str, many: &str) -> String {
    format!("{count} {}", plural(count, one, many))
}

pub(crate) fn quoted(title: &str) -> String {
    format!("“{title}”")
}

fn label(health: &Value) -> &'static str {
    match health.as_str() {
        Some("behind") => BEHIND,
        Some("at_risk") => AT_RISK,
        Some("on_track") => ON_TRACK,
        _ => NOT_MEASURED,
    }
}

/// The worst first.
fn rank(health: &Value) -> usize {
    let order = [BEHIND, AT_RISK, NOT_MEASURED, ON_TRACK];
    let label = label(health);
    order.iter().position(|one| *one == label).unwrap_or(0)
}

/// How many days ago the metric was read.
fn reading_age(row: &Value, now: OffsetDateTime) -> Option<i64> {
    let metric = &row["rollup"]["metric"];
    metric["current"].as_f64()?;
    let at = OffsetDateTime::parse(metric["updatedAt"].as_str()?, &Rfc3339).ok()?;
    Some((now - at).whole_days().max(0))
}

/// For a range, on which side of it a reading is, and how far away.
fn position(metric: &BarMetric, current: f64) -> Option<(&'static str, Option<String>)> {
    if metric.kind != "range" {
        return None;
    }
    let (low, high) = (metric.low?, metric.high?);
    let far = |by: f64| Some(bars::reading_text(metric, by));
    Some(if current < low {
        ("below", far(low - current))
    } else if current > high {
        ("above", far(current - high))
    } else {
        ("inside", None)
    })
}

/// Where a reading stands, as a clause.
fn standing(row: &Value) -> Option<String> {
    let metric = bars::bar_metric_from_row(row)?;
    let current = bars::row_number(row, "metricCurrent")?;
    let reading = bars::reading_text(&metric, current);
    let target = bars::target_text(&metric);
    Some(match metric.kind {
        "yes_no" if current == 1.0 => "the answer is yes".to_owned(),
        "yes_no" => "the answer is no".to_owned(),
        "range" => {
            let (side, far) = position(&metric, current)?;
            let range = target?
                .replacen("Between ", "", 1)
                .replacen(" and ", " to ", 1);
            match far {
                None => format!("it reads {reading}, inside the range of {range}"),
                Some(far) => format!("it reads {reading}, {far} {side} the range of {range}"),
            }
        }
        kind => {
            let goal = metric.target?;
            let is_most = metric.direction.as_deref() == Some("at_most");
            if is_most || kind == "percentage" || goal <= 0.0 {
                let target = target?.to_lowercase();
                return Some(format!("it reads {reading} against a target of {target}"));
            }
            let share = bars::attainment(&metric, Some(current))?;
            format!("it is at {:.0}% of target", (share * 100.0 + 0.5).floor())
        }
    })
}

fn nothing_filed(rollup: &Value) -> bool {
    let kinds = ["projects", "routines", "openTasks", "doneTasks"];
    kinds.iter().all(|kind| number(rollup, kind) == 0)
}

fn signals<'a>(rollup: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    let all = list(rollup, "workSummary").iter();
    all.filter(move |signal| signal["kind"] == kind)
}

fn unassigned(rollup: &Value) -> i64 {
    let signals = signals(rollup, "tasks_open_unassigned");
    signals.map(|signal| number(signal, "count")).sum()
}

/// The one thing that says most about why it is where it is, and whether
/// that is about the work.
fn main_reason(row: &Value, days_old: Option<i64>) -> (String, bool) {
    let rollup = &row["rollup"];
    if let Some(late) = list(rollup, "overdueProjects").first() {
        let days = count(number(late, "daysOverdue"), "day", "days");
        let name = quoted(&name_of(late, "name"));
        let text = format!("the project {name} is {days} past its target date");
        return (text, true);
    }
    // The first of a kind that is about one thing, and its name.
    let named = |kind, end: &str| {
        let first = signals(rollup, kind).find(|signal| !signal["refId"].is_null())?;
        let text = first["text"].as_str().unwrap_or_default();
        let title = text.rfind(end).map(|at| clip(&text[..at], MOST_NAME));
        Some(quoted(&title.unwrap_or_default()))
    };
    if let Some(task) = named("task_blocked", " is blocked") {
        return (format!("the task {task} is blocked"), true);
    }
    if let Some(routine) = named("routine_failed", " failed on its last run") {
        return (
            format!("the routine {routine} failed on its last run"),
            true,
        );
    }
    let nobodys = unassigned(rollup);
    if nobodys > 0 {
        let tasks = count(nobodys, "open task is", "open tasks are");
        return (format!("{tasks} not assigned to anyone"), true);
    }
    if nothing_filed(rollup) {
        return ("nothing is filed under it yet".to_owned(), true);
    }
    if let Some(days) = days_old.filter(|_| rollup["metric"]["stale"] == true) {
        let days = count(days, "day", "days");
        return (format!("its last reading is {days} old"), false);
    }
    let reason = standing(row).unwrap_or_else(|| NO_WORK_REASON.to_owned());
    (reason, false)
}

fn holds_back(signal: &Value) -> bool {
    let kind = &signal["kind"];
    (signal["tone"] == "attention" && kind != "metric_stale") || kind == "tasks_open_unassigned"
}

fn texts<'a>(signals: impl Iterator<Item = &'a Value>, most: usize) -> Vec<String> {
    let texts = signals.map(|signal| signal["text"].as_str().unwrap_or_default());
    texts
        .map(|text| clip(text, MOST_SIGNAL))
        .take(most)
        .collect()
}

fn duty_fact(row: &Value, area: Option<String>, now: OffsetDateTime) -> DutyFact {
    let rollup = &row["rollup"];
    let all = || list(rollup, "workSummary").iter();
    let days_old = reading_age(row, now);
    let (reason, reason_from_work) = main_reason(row, days_old);
    DutyFact {
        name: name_of(row, "title"),
        area,
        status: label(&rollup["health"]),
        set_by_owner: (rollup["healthOverridden"] == true).then_some(true),
        number: clip(
            rollup["statusSentence"].as_str().unwrap_or_default(),
            MOST_SIGNAL,
        ),
        standing: standing(row),
        attainment: rollup["metric"]["attainment"].as_f64(),
        reason,
        reason_from_work,
        reading_days_old: days_old,
        reading_stale: rollup["metric"]["stale"] == true,
        holding_back: texts(all().filter(|signal| holds_back(signal)), 3),
        going_well: texts(all().filter(|signal| signal["tone"] == "good"), 2),
        open_tasks: number(rollup, "openTasks"),
        blocked_tasks: number(rollup, "blockedTasks"),
        late_projects: list(rollup, "overdueProjects").len(),
        nothing_filed: nothing_filed(rollup),
    }
}

/// The area that more than half of these are filed under, and at least two.
fn most_troubled<'a>(troubled: &[&'a Value]) -> Option<&'a str> {
    let mut areas: Vec<(&str, usize)> = Vec::new();
    for area in troubled.iter().filter_map(|row| row["areaId"].as_str()) {
        match areas.iter_mut().find(|(id, _)| *id == area) {
            Some((_, count)) => *count += 1,
            None => areas.push((area, 1)),
        }
    }
    let most = areas
        .into_iter()
        .find(|(_, count)| *count * 2 > troubled.len());
    most.filter(|(_, count)| *count >= 2).map(|(area, _)| area)
}

/// The facts about all responsibilities in a dashboard as it is shown.
pub(crate) fn where_things_stand(overview: &Value, now: OffsetDateTime) -> Built {
    let active = list(overview, "responsibilities").iter();
    let active: Vec<&Value> = active.filter(|row| row["status"] == "active").collect();
    let share = |row: &Value| {
        let share = row["rollup"]["metric"]["attainment"].as_f64();
        share.unwrap_or(f64::INFINITY)
    };
    let health = |row: &Value| rank(&row["rollup"]["health"]);
    let mut sorted = active.clone();
    sorted.sort_by(|a, b| {
        let by_health = health(a).cmp(&health(b));
        by_health.then_with(|| share(a).total_cmp(&share(b)))
    });
    let areas: HashMap<&str, String> = list(overview, "areas")
        .iter()
        .filter_map(|area| Some((area["id"].as_str()?, name_of(area, "title"))))
        .collect();
    let area_of = |id: Option<&str>| areas.get(id?).filter(|title| !title.is_empty()).cloned();
    let is = |row: &&&Value, which: &[&str]| which.contains(&label(&row["rollup"]["health"]));
    let troubled = active.iter().filter(|row| is(row, &[BEHIND, AT_RISK]));
    let troubled: Vec<&Value> = troubled.copied().collect();

    let mut items = BTreeSet::new();
    for row in &sorted {
        items.extend(row["id"].as_str().map(str::to_owned));
        add_named(&mut items, &row["rollup"]);
    }
    let facts = sorted.iter().take(12);
    let facts = facts.map(|row| duty_fact(row, area_of(row["areaId"].as_str()), now));
    let on_track = active.iter().filter(|row| is(row, &[ON_TRACK]));
    let on_track = on_track.take(3).map(|row| name_of(row, "title"));
    let proposed = list(overview, "proposed");
    let (healths, totals) = (&overview["totals"]["byHealth"], &overview["totals"]);
    let loose = &overview["loose"];
    let headline = sorted.iter().map(|row| {
        let rollup = &row["rollup"];
        let is_stale = rollup["metric"]["stale"] == true;
        json!([
            row["id"],
            rollup["health"],
            rollup["statusSentence"],
            is_stale
        ])
    });
    let headline = Value::from_iter(headline).to_string();
    let facts = StandFacts {
        summary: "where_things_stand",
        today: now.date().to_string(),
        active_responsibilities: active.len(),
        by_status: ByStatus {
            behind: number(healths, "behind"),
            at_risk: number(healths, "at_risk"),
            on_track: number(healths, "on_track"),
            not_measured: number(healths, "not_measured"),
        },
        most_trouble_under_area: area_of(most_troubled(&troubled)),
        on_track_names: on_track.collect(),
        responsibilities: facts.collect(),
        more_responsibilities: active.len().saturating_sub(12),
        proposed_for_you_to_confirm: proposed
            .iter()
            .take(5)
            .map(|row| name_of(row, "title"))
            .collect(),
        more_proposed: proposed.len().saturating_sub(5),
        totals: AllWork {
            open_tasks: number(totals, "openTasks"),
            blocked_tasks: number(totals, "blockedTasks"),
            unfinished_projects: number(totals, "projects"),
            late_projects: number(totals, "lateProjects"),
        },
        work_under_no_responsibility: json!({
            "projects": loose["projectCount"],
            "openTasks": loose["openTaskCount"],
            "routines": loose["routineCount"],
        }),
        note: NOTE,
        truncated: false,
    };
    Built {
        facts: Facts::Stand(Box::new(facts)),
        items,
        headline,
        is_trivial: active.is_empty(),
    }
}

/// What a roll-up names.
fn add_named(items: &mut BTreeSet<String>, rollup: &Value) {
    let named = list(rollup, "workSummary").iter();
    let named = named.filter_map(|signal| signal["refId"].as_str());
    items.extend(named.map(str::to_owned));
}

fn metric_fact(detail: &Value, now: OffsetDateTime) -> Option<MetricFact> {
    let metric = bars::bar_metric_from_row(detail)?;
    let current = bars::row_number(detail, "metricCurrent");
    let place = current.and_then(|current| position(&metric, current));
    let (position, distance_outside) = place.unzip();
    let answer = current.filter(|_| metric.kind == "yes_no");
    Some(MetricFact {
        kind: words(metric.kind),
        name: clip(&metric.name, MOST_NAME),
        unit: metric.unit.clone(),
        bar: bars::target_text(&metric),
        reading: current.map(|current| bars::reading_text(&metric, current)),
        answer: answer.map(|answer| if answer == 1.0 { "yes" } else { "no" }),
        position,
        distance_outside: distance_outside.flatten(),
        standing: standing(detail),
        status_rule: bars::status_rule(&metric).map(|rule| clip(&rule, MOST_SIGNAL)),
        last_reading_days_ago: reading_age(detail, now),
        reading_stale: detail["rollup"]["metric"]["stale"] == true,
    })
}

/// The projects, late ones first, then unfinished ones.
fn project_facts(detail: &Value, today: Date) -> Vec<ProjectFact> {
    let late = list(&detail["rollup"], "overdueProjects").iter();
    let late: HashMap<&str, i64> = late
        .filter_map(|one| Some((one["id"].as_str()?, number(one, "daysOverdue"))))
        .collect();
    let is_unfinished = |one: &Value| {
        one["archivedAt"].is_null() && one["status"] != "completed" && one["status"] != "cancelled"
    };
    let days = |one: &Value| late.get(one["id"].as_str().unwrap_or_default()).copied();
    let mut all: Vec<&Value> = list(detail, "projects").iter().collect();
    all.sort_by_key(|one| match days(one) {
        Some(days) => (0, -days),
        None if is_unfinished(one) => (1, 0),
        None => (2, 0),
    });
    let fact = |one: &Value| {
        let target = one["targetDate"].as_str();
        let due = target.and_then(|day| Date::parse(day, &Iso8601::DATE).ok());
        let due = due.map(|day| (day - today).whole_days());
        let due = due.filter(|days| *days >= 0 && is_unfinished(one));
        let status = if one["archivedAt"].is_null() {
            words(one["status"].as_str().unwrap_or_default())
        } else {
            "archived".to_owned()
        };
        ProjectFact {
            name: name_of(one, "name"),
            status,
            target_date: target.map(str::to_owned),
            days_late: days(one),
            due_in_days: due,
        }
    };
    all.into_iter().map(fact).collect()
}

/// The operator of this machine has two names.
fn is_owner(person: &Value, owner: &Value) -> bool {
    let is_operator = owner.as_str() == Some(NOBODYS_ID) && person == LOCAL_BOARD;
    person == owner || is_operator
}

fn is_open(status: &Value) -> bool {
    status != "done" && status != "cancelled"
}

/// The tasks that are named: blocked ones first, then other open ones, then
/// those that were done lately.
fn named_tasks(detail: &Value, now: OffsetDateTime) -> Vec<&Value> {
    let is_recent = |task: &Value| {
        let at = task["updatedAt"].as_str().unwrap_or_default();
        OffsetDateTime::parse(at, &Rfc3339).is_ok_and(|at| now - at <= RECENT)
    };
    let tasks = list(detail, "tasks").iter();
    let mut tasks: Vec<_> = tasks
        .filter(|task| is_open(&task["status"]) || (task["status"] == "done" && is_recent(task)))
        .collect();
    tasks.sort_by_key(|task| match &task["status"] {
        status if status == "blocked" => 0,
        status if is_open(status) => 1,
        _ => 2,
    });
    tasks
}

/// The facts about one responsibility in its page as it is shown. `agents`
/// has the names of the agents.
pub(crate) fn affecting_the_number(
    detail: &Value,
    agents: &HashMap<String, String>,
    now: OffsetDateTime,
) -> Built {
    let rollup = &detail["rollup"];
    let agent = |id: &Value| {
        let name = agents.get(id.as_str()?).map(String::as_str);
        Some(clip(name.unwrap_or("an agent"), MOST_NAME))
    };
    let mut items = BTreeSet::new();
    add_named(&mut items, rollup);
    let mut add = |id: &Value| items.extend(id.as_str().map(str::to_owned));
    add(&detail["id"]);
    add(&detail["runByAgentId"]);

    let all_projects = list(detail, "projects");
    all_projects.iter().for_each(|project| add(&project["id"]));
    let projects = project_facts(detail, now.date());
    let via = |task: &Value| {
        let of = all_projects.iter();
        let mut of = of.filter(|project| project["id"] == task["projectId"]);
        let project = of.next().filter(|_| task["membership"] == "project")?;
        Some(format!("through project {}", name_of(project, "name")))
    };
    let shown = named_tasks(detail, now);
    for task in &shown {
        add(&task["id"]);
        add(&task["assigneeAgentId"]);
    }
    let tasks: Vec<_> = shown
        .iter()
        .map(|task| TaskFact {
            name: name_of(task, "title"),
            identifier: task["identifier"].as_str().map(str::to_owned),
            status: words(task["status"].as_str().unwrap_or_default()),
            assigned_to: agent(&task["assigneeAgentId"]).unwrap_or_else(|| {
                let person = &task["assigneeUserId"];
                let who = if person.is_null() {
                    NOBODY
                } else if is_owner(person, &detail["ownerUserId"]) {
                    "you"
                } else {
                    "another person"
                };
                who.to_owned()
            }),
            filed_via: via(task).unwrap_or_else(|| "filed directly".to_owned()),
        })
        .collect();
    let failed = |id: &Value| signals(rollup, "routine_failed").any(|one| one["refId"] == *id);
    let all_routines = list(detail, "routines").iter();
    let routines: Vec<_> = all_routines
        .filter(|routine| routine["status"] != "archived")
        .map(|routine| {
            add(&routine["id"]);
            RoutineFact {
                name: name_of(routine, "title"),
                status: words(routine["status"].as_str().unwrap_or_default()),
                last_run_failed: failed(&routine["id"]).then_some(true),
            }
        })
        .collect();
    let done = signals(rollup, "tasks_completed_recently").next();
    let is_set = rollup["healthOverridden"] == true;
    let note = detail["healthNote"].as_str().filter(|_| is_set);
    let note = note.map(|note| clip(note, MOST_NOTE));
    let bar = detail["standard"].as_str().map(|bar| clip(bar, MOST_BAR));
    let headline = json!([
        detail["status"],
        rollup["health"],
        rollup["computedHealth"],
        rollup["statusSentence"],
        rollup["metric"]["stale"] == true,
    ]);
    let truncated = projects.len() > 10
        || tasks.len() > 15
        || routines.len() > 8
        || detail["tasksTruncated"] == true;
    let facts = NumberFacts {
        summary: "what_is_affecting_the_number",
        today: now.date().to_string(),
        responsibility: name_of(detail, "title"),
        lifecycle: words(detail["status"].as_str().unwrap_or_default()),
        bar: bar.filter(|bar| !bar.is_empty()),
        status: label(&rollup["health"]),
        status_from_number_alone: is_set.then(|| label(&rollup["computedHealth"])),
        note_on_status: note.filter(|note| !note.is_empty()),
        number: clip(
            rollup["statusSentence"].as_str().unwrap_or_default(),
            MOST_SIGNAL,
        ),
        metric: metric_fact(detail, now),
        run_by: agent(&detail["runByAgentId"]),
        counts: WorkCounts {
            open_tasks: number(rollup, "openTasks"),
            blocked_tasks: number(rollup, "blockedTasks"),
            done_tasks: number(rollup, "doneTasks"),
            completed_recently: done.map_or(0, |done| number(done, "count")),
            unassigned_open_tasks: unassigned(rollup),
            projects: number(rollup, "projects"),
            routines: number(rollup, "routines"),
        },
        nothing_filed: all_projects.is_empty()
            && list(detail, "tasks").is_empty()
            && routines.is_empty(),
        projects: projects.into_iter().take(10).collect(),
        tasks: tasks.into_iter().take(15).collect(),
        routines: routines.into_iter().take(8).collect(),
        signals: texts(list(rollup, "workSummary").iter(), 12),
        note: NOTE,
        truncated,
    };
    Built {
        facts: Facts::Number(Box::new(facts)),
        items,
        headline: headline.to_string(),
        is_trivial: false,
    }
}

/// Take the last one away, if more than this many are there.
fn drop_from<T>(items: &mut Vec<T>, keep: usize) -> bool {
    let is_more = items.len() > keep;
    if is_more {
        items.pop();
    }
    is_more
}

impl StandFacts {
    /// Leave out what matters least. False when nothing is left to go.
    fn shrink(&mut self) -> bool {
        if drop_from(&mut self.proposed_for_you_to_confirm, 0) {
            self.more_proposed += 1;
            return true;
        }
        let all = &mut self.responsibilities;
        let went = all.iter_mut().filter_map(|one| one.going_well.pop());
        if went.count() > 0 {
            return true;
        }
        let long = all.iter_mut().filter(|one| one.holding_back.len() > 1);
        if long.filter_map(|one| one.holding_back.pop()).count() > 0 {
            return true;
        }
        let went = drop_from(all, 1);
        self.more_responsibilities += usize::from(went);
        went
    }
}

impl NumberFacts {
    fn shrink(&mut self) -> bool {
        [(4, 5, 3), (0, 0, 0)]
            .into_iter()
            .any(|(signals, tasks, others)| {
                drop_from(&mut self.signals, signals)
                    || drop_from(&mut self.tasks, tasks)
                    || drop_from(&mut self.projects, others)
                    || drop_from(&mut self.routines, others)
            })
    }
}

/// The facts as they are told a model, with the least important left out
/// when they are too long.
pub(crate) fn told(facts: &Facts) -> String {
    let mut facts = facts.clone();
    loop {
        let text = serde_json::to_string(&facts).unwrap_or_default();
        if text.len() <= MOST_BYTES {
            return text;
        }
        let went = match &mut facts {
            Facts::Stand(facts) => {
                facts.truncated = true;
                facts.shrink()
            }
            Facts::Number(facts) => {
                facts.truncated = true;
                facts.shrink()
            }
        };
        if !went {
            return text;
        }
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    const NOW: OffsetDateTime = datetime!(2026-12-25 10:00 UTC);

    /// How the work under a responsibility shows, and its row.
    fn duty(title: &str, health: &str, rollup: &Value) -> Value {
        let mut all = json!({
            "health": health, "computedHealth": health, "healthOverridden": false,
            "metric": null, "statusSentence": "Not measured: no metric is set",
            "workSummary": [], "projects": 1, "routines": 0, "openTasks": 0,
            "blockedTasks": 0, "doneTasks": 0, "overdueProjects": [],
        });
        for (name, value) in rollup.as_object().unwrap() {
            all[name] = value.clone();
        }
        json!({ "id": title, "title": title, "status": "active", "areaId": null, "rollup": all })
    }

    fn signal(kind: &str, tone: &str, text: &str) -> Value {
        json!({ "kind": kind, "tone": tone, "text": text, "refId": format!("of {text}"),
                "count": 1 })
    }

    #[test]
    fn a_reason_is_the_most_concrete_one() {
        let blocked = signal("task_blocked", "attention", "Ship is blocked is blocked");
        let failed = signal(
            "routine_failed",
            "attention",
            "Check failed on its last run (2026-12-24)",
        );
        let nobodys = json!({ "kind": "tasks_open_unassigned", "tone": "neutral",
            "text": "2 open tasks not assigned to anyone", "refId": null, "count": 2 });
        let late = json!([{ "id": "p", "name": "Rocket", "daysOverdue": 1 }]);
        for (rollup, reason, is_work) in [
            (
                json!({ "workSummary": [&failed, &blocked], "overdueProjects": late }),
                "the project “Rocket” is 1 day past its target date",
                true,
            ),
            (
                json!({ "workSummary": [&failed, &blocked, &nobodys] }),
                "the task “Ship is blocked” is blocked",
                true,
            ),
            (
                json!({ "workSummary": [&failed, &nobodys] }),
                "the routine “Check” failed on its last run",
                true,
            ),
            (
                json!({ "workSummary": [&nobodys] }),
                "2 open tasks are not assigned to anyone",
                true,
            ),
            (
                json!({ "projects": 0 }),
                "nothing is filed under it yet",
                true,
            ),
            (json!({}), NO_WORK_REASON, false),
        ] {
            let found = main_reason(&duty("One", "behind", &rollup), None);
            assert_eq!(found, (reason.to_owned(), is_work));
        }
    }

    #[test]
    fn a_reading_is_said_for_each_kind_of_bar() {
        for (row, said) in [
            (
                json!({ "metricKind": "yes_no", "metricCurrent": 0.0 }),
                "the answer is no",
            ),
            (
                json!({ "metricKind": "range", "metricUnit": "months", "metricLow": 12.0,
                        "metricHigh": 24.0, "metricCurrent": 30.0 }),
                "it reads 30 months, 6 months above the range of 12 to 24 months",
            ),
            (
                json!({ "metricKind": "volume", "metricTarget": 10.0, "metricCurrent": 4.0 }),
                "it is at 40% of target",
            ),
            (
                json!({ "metricKind": "percentage", "metricTarget": 90.0,
                        "metricCurrent": 60.0 }),
                "it reads 60% against a target of at least 90%",
            ),
        ] {
            let mut row = row;
            row["metricName"] = json!("Runway");
            assert_eq!(standing(&row).as_deref(), Some(said));
        }
    }

    #[test]
    fn the_worst_comes_first_and_an_area_is_named_when_most_is_there() {
        let mut rows = vec![
            duty("Fine", "on_track", &json!({})),
            duty(
                "Near",
                "at_risk",
                &json!({ "metric": { "attainment": 0.9 } }),
            ),
            duty("Bad", "behind", &json!({ "metric": { "attainment": 0.5 } })),
            duty(
                "Worst",
                "behind",
                &json!({ "metric": { "attainment": 0.1 } }),
            ),
            duty("New", "not_measured", &json!({})),
        ];
        rows[1]["areaId"] = json!("a");
        rows[2]["areaId"] = json!("a");
        let overview = json!({
            "areas": [{ "id": "a", "title": "Customers" }], "responsibilities": rows,
            "proposed": [], "totals": { "byHealth": { "behind": 2 } }, "loose": {},
        });
        let built = where_things_stand(&overview, NOW);
        let Facts::Stand(facts) = built.facts else {
            unreachable!("asked for the other");
        };
        let names = facts.responsibilities.iter().map(|one| one.name.as_str());
        let names: Vec<_> = names.collect();
        assert_eq!(names, ["Worst", "Bad", "Near", "New", "Fine"]);
        assert_eq!(facts.most_trouble_under_area.as_deref(), Some("Customers"));
        assert_eq!(facts.on_track_names, ["Fine"]);
        assert!(!built.is_trivial);
    }

    #[test]
    fn the_work_under_one_is_told_in_words() {
        let mut detail = duty(
            "Support",
            "behind",
            &json!({
                "blockedTasks": 1, "openTasks": 2, "healthOverridden": true,
                "computedHealth": "on_track",
                "overdueProjects": [{ "id": "late", "name": "Late", "daysOverdue": 4 }],
            }),
        );
        detail["ownerUserId"] = json!(NOBODYS_ID);
        detail["runByAgentId"] = json!("ada");
        detail["healthNote"] = json!(" By  hand ");
        detail["projects"] = json!([
            { "id": "done", "name": "Done", "status": "completed", "targetDate": "2026-12-30" },
            { "id": "soon", "name": "Soon", "status": "in_progress", "targetDate": "2026-12-27" },
            { "id": "late", "name": "Late", "status": "in_progress", "targetDate": "2026-12-21" },
        ]);
        let task = |id: &str, status: &str, at: &str| {
            json!({ "id": id, "title": id, "status": status, "updatedAt": at,
                    "membership": "direct" })
        };
        let mut open = task("open", "in_progress", "2026-12-24T09:00:00.000Z");
        open["assigneeUserId"] = json!(LOCAL_BOARD);
        open["membership"] = json!("project");
        open["projectId"] = json!("soon");
        let mut stuck = task("stuck", "blocked", "2026-12-01T09:00:00.000Z");
        stuck["assigneeAgentId"] = json!("bob");
        detail["tasks"] = json!([
            open,
            stuck,
            task("new", "done", "2026-12-24T09:00:00.000Z"),
            task("old", "done", "2026-11-24T09:00:00.000Z"),
        ]);
        let agents = HashMap::from([("ada".to_owned(), "Ada".to_owned())]);
        let built = affecting_the_number(&detail, &agents, NOW);
        let Facts::Number(facts) = built.facts else {
            unreachable!("asked for the other");
        };
        let tasks = facts.tasks.iter();
        let tasks: Vec<_> = tasks
            .map(|one| [one.name.as_str(), &one.assigned_to, &one.filed_via])
            .collect();
        assert_eq!(
            tasks,
            [
                ["stuck", "an agent", "filed directly"],
                ["open", "you", "through project Soon"],
                ["new", NOBODY, "filed directly"],
            ]
        );
        let projects = facts.projects.iter();
        let projects: Vec<_> = projects
            .map(|one| (one.name.as_str(), one.days_late, one.due_in_days))
            .collect();
        assert_eq!(
            projects,
            [
                ("Late", Some(4), None),
                ("Soon", None, Some(2)),
                ("Done", None, None)
            ]
        );
        assert_eq!(facts.run_by.as_deref(), Some("Ada"));
        assert_eq!(facts.status_from_number_alone, Some(ON_TRACK));
        assert_eq!(facts.note_on_status.as_deref(), Some("By hand"));
        assert!(!built.items.contains("old"));
        assert!(built.items.contains("new"));
    }

    #[test]
    fn long_facts_are_cut_and_say_so() {
        let long = "é".repeat(110);
        let signals: Vec<_> = (0..5)
            .map(|at| {
                signal(
                    "task_blocked",
                    "attention",
                    &format!("{long}{at} is blocked"),
                )
            })
            .collect();
        let rows: Vec<_> = (0..40)
            .map(|at| {
                duty(
                    &format!("{long}{at}"),
                    "behind",
                    &json!({ "workSummary": signals }),
                )
            })
            .collect();
        let overview = json!({ "areas": [], "responsibilities": rows, "proposed": rows,
                               "totals": {}, "loose": {} });
        let built = where_things_stand(&overview, NOW);
        let text = told(&built.facts);
        assert!(text.len() <= MOST_BYTES, "{}", text.len());
        let told: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(told["truncated"], true);
        let left = told["responsibilities"].as_array().unwrap().len();
        assert!(left > 0);
        assert_eq!(told["moreResponsibilities"], 40 - left);
        assert_eq!(told["moreProposed"], 40);
    }
}
