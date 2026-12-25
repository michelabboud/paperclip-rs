//! Reads what tasks of a package have besides their texts, and when those that
//! repeat are due (P82; TS `services/company-portability.ts`). A package is from
//! somebody else, so all of it is checked as if it were sent here.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Display;

use paperclip_db::routine_variables;
use paperclip_domain::new_id;
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::routes_mcp4::{LONGEST_DOCUMENT, normalize_key};
use crate::routes_routines::{
    CATCH_UP_POLICIES, CONCURRENCY_POLICIES, MAX_ROUTINE_TITLE, MAX_TRIGGER_LABEL,
};
use crate::routes_work_products::{
    HEALTH_STATUSES, PRODUCT_STATUSES, REVIEW_STATES, canonical_attachment_metadata, product_fields,
};
use crate::services::company_package::{
    clean_path, items, labels, monitor, routine, text, texts, whole, work_products,
};
use crate::services::file_types;
use crate::services::imported_files::{ImportedFiles, Use};
use crate::services::routines::{is_time_zone, local, next_fire_after, time_zone};
use crate::services::task_monitors::LONGEST_NOTES;

const LONGEST_LABEL: usize = 48;
const LONGEST_TITLE: usize = 200;
/// In one package. The next time of each is looked for.
pub(crate) const MOST_SCHEDULES: usize = 1000;
/// Of one routine. Each version of it holds all of them.
pub(crate) const MOST_OF_ONE: usize = 50;
/// After so many no more times are looked for.
const ENOUGH_ERRORS: usize = 20;
/// What only means something where a package was made.
const OF_ANOTHER_SERVER: [&str; 5] = [
    "attachmentId",
    "contentPath",
    "openPath",
    "downloadPath",
    "resourceRef",
];

fn is_color(color: &str) -> bool {
    let digits = color.strip_prefix('#').unwrap_or_default();
    digits.len() == 6 && digits.bytes().all(|sign| sign.is_ascii_hexdigit())
}

/// The colors that a package has for its labels.
pub(crate) fn colors(manifest: &Value) -> BTreeMap<String, String> {
    let all = labels(&manifest["labels"]).into_iter().filter_map(|one| {
        let color = text(&one["color"]).filter(|color| is_color(color))?;
        Some((text(&one["name"])?, color))
    });
    all.collect()
}

fn shortened(text: String, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => text[..end].to_owned(),
        None => text,
    }
}

/// Reads what goes with one task after another.
pub(crate) struct Reads<'a> {
    files: &'a Map<String, Value>,
    own: &'a mut ImportedFiles,
    /// Files that are documents already. If many could be made of a large one,
    /// a small package would become a lot.
    used: HashSet<String>,
}

impl<'a> Reads<'a> {
    pub(crate) fn from(files: &'a Map<String, Value>, own: &'a mut ImportedFiles) -> Self {
        let used = HashSet::new();
        Self { files, own, used }
    }

    fn document(&mut self, one: &Value) -> Result<Value, (String, String)> {
        let said = text(&one["key"]).unwrap_or_default();
        let fails = |why: &str| (said.clone(), why.to_owned());
        let key = normalize_key(&said).map_err(|_| fails("its key cannot be used here"))?;
        let path = clean_path(&text(&one["path"]).unwrap_or_default());
        let Some(body) = self.files.get(&path).and_then(Value::as_str) else {
            return Err(fails(&format!(
                "its file is missing from the package: {path}"
            )));
        };
        if body.len() > LONGEST_DOCUMENT && body.chars().count() > LONGEST_DOCUMENT {
            return Err(fails("it is too long"));
        }
        if !self.used.insert(path.clone()) {
            return Err(fails("its file is another document already"));
        }
        let title = text(&one["title"]).map(|title| shortened(title, LONGEST_TITLE));
        Ok(json!({ "key": key, "title": title, "path": path }))
    }

    /// The files that are attached to a task or to one of its comments, which
    /// have these ids.
    fn attachments(
        &mut self,
        (task, entry): (&str, &Value),
        comments: &[Option<Uuid>],
        warnings: &mut Vec<String>,
        of: &str,
    ) -> Vec<Value> {
        let mut all = Vec::new();
        for one in items(&entry["attachments"]) {
            let sha256 = text(&one["sha256"]).map(|sha256| sha256.to_lowercase());
            let name = text(&one["originalFilename"]);
            let label = name.as_ref().or(sha256.as_ref());
            let label = label.map_or("without a name", String::as_str);
            let Some(sha256) = &sha256 else {
                warnings.push(format!(
                    "{of} attachment {label} was skipped because the package does not say which file it is"
                ));
                continue;
            };
            let kind = file_types::essence(one["contentType"].as_str().unwrap_or_default());
            let kind = file_types::of_upload(&kind, name.as_deref());
            let what = Use {
                name: name.as_deref(),
                kind: kind.clone(),
                space: format!("issues/{task}"),
            };
            let (asset, size) = match self.own.attach(self.files, sha256, what) {
                Ok(taken) => taken,
                Err(Some(why)) => {
                    warnings.push(format!("{of} attachment {label} was skipped because {why}"));
                    continue;
                }
                Err(None) => continue,
            };
            let at = whole(&one["commentIndex"]);
            let comment = at.and_then(|at| *comments.get(usize::try_from(at).ok()?)?);
            if at.is_some() && comment.is_none() {
                warnings.push(format!(
                    "{of} attachment {label} was imported at task scope because its comment reference could not be resolved."
                ));
            }
            all.push(json!({
                "id": new_id(), "asset_id": asset, "comment_id": comment,
                "originalFilename": name, "contentType": kind, "byteSize": size,
            }));
        }
        all
    }

    /// Put what a task has into what is written of it. Its comments have these
    /// ids, in the order that they are in the package.
    pub(crate) fn put(
        &mut self,
        input: &mut Value,
        entry: &Value,
        comments: &[Option<Uuid>],
        warnings: &mut Vec<String>,
    ) {
        let of = format!("Task {}", input["slug"].as_str().unwrap_or_default());
        let (names, long): (Vec<_>, Vec<_>) = texts(&entry["labelNames"])
            .into_iter()
            .partition(|name| name.chars().count() <= LONGEST_LABEL);
        if !long.is_empty() {
            warnings.push(format!(
                "{of} lost {} of its labels, as their names are too long.",
                long.len()
            ));
        }
        input["label_names"] = json!(names);
        input["label_ids"] = json!(texts(&entry["labelIds"]));

        let (mut documents, mut keys) = (Vec::new(), HashSet::new());
        for one in items(&entry["documents"]) {
            match self.document(one) {
                Ok(document) if keys.insert(document["key"].clone()) => documents.push(document),
                Ok(document) => warnings.push(format!(
                    "{of} has more than one document {}. The first one was taken.",
                    document["key"]
                )),
                Err((key, why)) => {
                    warnings.push(format!("{of} document {key} was skipped because {why}"));
                }
            }
        }
        input["documents"] = json!(documents);

        let task = input["id"].as_str().unwrap_or_default().to_owned();
        let files = self.attachments((&task, entry), comments, warnings, &of);
        // What a result says of its file, as text.
        let named = |of: &Value| ["originalFilename", "byteSize"].map(|key| of[key].to_string());
        let mut free: HashMap<_, VecDeque<&Value>> = HashMap::new();
        for file in &files {
            free.entry(named(file)).or_default().push_back(file);
        }

        let (mut products, mut first) = (Vec::new(), HashSet::new());
        let (mut without_file, mut wrong) = (0, 0);
        for mut one in work_products(&entry["workProducts"]) {
            if one["type"] == "artifact" && one["provider"] == "paperclip" {
                // Its id is not in the package, but what file it is.
                let those = free.get_mut(&named(&one["metadata"]));
                let Some(file) = those.and_then(VecDeque::pop_front) else {
                    without_file += 1;
                    continue;
                };
                let id = file["id"].as_str().and_then(|id| Uuid::parse_str(id).ok());
                let id = id.unwrap_or_default();
                one["externalId"] = json!(id);
                one["metadata"] = canonical_attachment_metadata(file, id);
            } else if let Some(metadata) = one["metadata"].as_object_mut() {
                metadata.retain(|key, _| !OF_ANOTHER_SERVER.contains(&key.as_str()));
            }
            for (key, known, usual) in [
                ("status", PRODUCT_STATUSES, "active"),
                ("reviewState", REVIEW_STATES, "none"),
                ("healthStatus", HEALTH_STATUSES, "unknown"),
            ] {
                if !one[key].as_str().is_some_and(|said| known.contains(&said)) {
                    one[key] = json!(usual);
                }
            }
            let is_main = one["isPrimary"] == true && !first.contains(&one["type"]);
            one["isPrimary"] = json!(is_main);
            match product_fields(&one) {
                Some(fields) => {
                    if is_main {
                        first.insert(one["type"].clone());
                    }
                    products.push(fields);
                }
                None => wrong += 1,
            }
        }
        if without_file > 0 {
            warnings.push(format!(
                "{of} lost {without_file} of its results, as their files do not come along."
            ));
        }
        if wrong > 0 {
            warnings.push(format!(
                "{of} lost {wrong} of its results, as they are of a kind or have a link that cannot be used here."
            ));
        }
        input["work_products"] = json!(products);
        input["attachments"] = json!(files);

        let monitor = monitor(&entry["monitor"]);
        if monitor.is_object() {
            let by = monitor["scheduledBy"].as_str();
            let by = by.filter(|by| ["assignee", "board"].contains(by));
            let notes = text(&monitor["notes"]).map(|notes| shortened(notes, LONGEST_NOTES));
            input["monitor"] = json!({ "notes": notes, "scheduled_by": by.unwrap_or("board") });
        }
    }
}

/// Whether a task is done again and again, so that it becomes a routine.
pub(crate) fn repeats(entry: &Value) -> bool {
    entry["recurring"] == true
        || ["routine", "legacyRecurrence"]
            .iter()
            .any(|key| !entry[*key].is_null())
}

/// Reads the rules of one that repeats after another.
#[derive(Debug, Default)]
pub(crate) struct Rules {
    schedules: usize,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl Rules {
    /// The rules as they are written. What is wrong with them is in `errors`.
    pub(crate) fn read(&mut self, entry: &Value, slug: &str, title: &str) -> Value {
        let known = self.errors.len();
        let mut fails = |why: &str| self.errors.push(format!("Recurring task {slug} {why}"));
        let said = routine(&entry["routine"]);
        let mut policy = |key: &str, known: &[&'static str]| {
            let policy = said[key].as_str().unwrap_or(known[0]);
            let found = known.iter().find(|one| **one == policy);
            if found.is_none() {
                fails(&format!("uses unsupported routine {key} \"{policy}\"."));
            }
            found.copied()
        };
        let concurrency = policy("concurrencyPolicy", &CONCURRENCY_POLICIES);
        let catch_up = policy("catchUpPolicy", &CATCH_UP_POLICIES);
        if title.chars().count() > MAX_ROUTINE_TITLE {
            fails("has a title that is too long for a routine.");
        }
        let words = entry["description"].as_str().unwrap_or_default();
        if words.len() > LONGEST_DOCUMENT && words.chars().count() > LONGEST_DOCUMENT {
            fails("has a text that is too long for a routine.");
        }
        let defined: Vec<Value> = items(&said["variables"]).cloned().collect();
        let variables = routine_variables::parse_definitions(&defined).and_then(|defined| {
            let description = entry["description"].as_str();
            routine_variables::in_step(title, description, &defined)
        });
        let variables = variables.unwrap_or_else(|why| {
            fails(&format!("cannot become a routine: {why}."));
            Vec::new()
        });
        if entry["assigneeAgentSlug"].is_null() {
            self.warnings.push(format!(
                "Recurring task {slug} has no assignee; the routine will stay paused until one is set."
            ));
        }
        let mut triggers: Vec<Value> = items(&said["triggers"]).cloned().collect();
        if triggers.is_empty() && entry["legacyRecurrence"].is_object() {
            match of_recurrence(entry) {
                Ok((trigger, has_end)) => {
                    triggers.push(trigger);
                    if has_end {
                        self.warnings.push(format!(
                            "Recurring task {slug} uses legacy recurrence end bounds; Paperclip will import the routine trigger without those limits."
                        ));
                    }
                }
                Err(why) => self.errors.push(format!(
                    "Recurring task {slug} {why}; add .paperclip.yaml routines.{slug}.triggers."
                )),
            }
        }
        if triggers.len() > MOST_OF_ONE {
            self.errors.push(format!(
                "Recurring task {slug} has more than {MOST_OF_ONE} triggers."
            ));
            triggers.clear();
        }
        let mut schedules = Vec::new();
        for trigger in &triggers {
            let kind = trigger["kind"].as_str().unwrap_or_default();
            if kind != "schedule" {
                self.errors.push(format!(
                    "Safe import does not allow routine task {slug} {kind} triggers."
                ));
                continue;
            }
            // Looking for a time that never comes takes a while, so that one that
            // is wrong is enough.
            if self.errors.len() > known || self.errors.len() >= ENOUGH_ERRORS {
                break;
            }
            self.schedules += 1;
            if self.schedules > MOST_SCHEDULES {
                if self.schedules == MOST_SCHEDULES + 1 {
                    self.errors.push(format!(
                        "One import brings in at most {MOST_SCHEDULES} schedules"
                    ));
                }
                break;
            }
            match schedule(trigger) {
                Ok(schedule) => schedules.push(schedule),
                Err(why) => self.errors.push(format!("Recurring task {slug} {why}")),
            }
        }
        if schedules.iter().any(|schedule| schedule["enabled"] == true)
            && let Err(why) = routine_variables::check_schedulable(&variables)
        {
            self.errors.push(format!(
                "Recurring task {slug} cannot become a routine: {why}."
            ));
        }
        let status = entry["status"].as_str();
        let status = status.filter(|status| ["active", "paused", "archived"].contains(status));
        json!({
            "status": status.unwrap_or("active"),
            "concurrency_policy": concurrency,
            "catch_up_policy": catch_up,
            "variables": variables,
            "triggers": schedules,
        })
    }
}

pub(crate) fn schedule(trigger: &Value) -> Result<Value, String> {
    let (cron, zone) = (text(&trigger["cronExpression"]), text(&trigger["timezone"]));
    let Some((cron, zone)) = cron.zip(zone) else {
        return Err("has a schedule trigger missing cronExpression/timezone.".to_owned());
    };
    let invalid = |why: &str| format!("has an invalid schedule trigger: {why}");
    if !is_time_zone(&zone) {
        return Err(invalid(&format!("unknown time zone \"{zone}\"")));
    }
    let next = next_fire_after(&cron, &zone, OffsetDateTime::now_utc());
    let next = next.and_then(|next| next.format(&Rfc3339).ok());
    let Some(next) = next else {
        return Err(invalid(&format!("\"{cron}\" is never due")));
    };
    let label = text(&trigger["label"]).map(|label| shortened(label, MAX_TRIGGER_LABEL));
    Ok(json!({
        "label": label,
        "enabled": trigger["enabled"] != false,
        "cron_expression": cron,
        "timezone": zone,
        "next_run_at": next,
    }))
}

fn list<T: Display>(all: &BTreeSet<T>) -> String {
    let all: Vec<String> = all.iter().map(ToString::to_string).collect();
    all.join(",")
}

/// A time as people write it in the head of a task.
fn moment(raw: &str) -> Option<OffsetDateTime> {
    let day = || {
        let day = Date::parse(raw, format_description!("[year]-[month]-[day]")).ok()?;
        Some(day.midnight().assume_utc())
    };
    OffsetDateTime::parse(raw, &Rfc3339).ok().or_else(day)
}

/// The trigger that older packages meant, and whether it had an end.
fn of_recurrence(entry: &Value) -> Result<(Value, bool), String> {
    let (said, schedule) = (&entry["legacyRecurrence"], &entry["legacySchedule"]);
    let Some(frequency) = text(&said["frequency"]) else {
        return Err("uses legacy recurrence without frequency".to_owned());
    };
    let interval = whole(&said["interval"]).unwrap_or(1);
    if interval < 1 {
        return Err("uses legacy recurrence with an invalid interval".to_owned());
    }
    let zone = text(&schedule["timezone"]).unwrap_or_else(|| "UTC".to_owned());
    let start = match text(&schedule["startsAt"]) {
        None => None,
        Some(raw) => {
            let start = moment(&raw).zip(time_zone(&zone));
            let start = start.and_then(|(at, zone)| local(&zone, at));
            Some(start.ok_or("has an invalid legacy startsAt/timezone combination")?)
        }
    };
    let at = |key: &str, usual: Option<u8>| {
        let said = whole(&said["time"][key]);
        said.unwrap_or_else(|| usual.map_or(0, i64::from))
    };
    let hour = at("hour", start.map(OffsetDateTime::hour));
    let minute = at("minute", start.map(OffsetDateTime::minute));
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return Err("uses legacy recurrence with an invalid time".to_owned());
    }
    // Those that are said, else the one of the start.
    let numbers = |key: &str, most: i64, usual: Option<u8>| -> BTreeSet<i64> {
        let said = items(&said[key]).filter_map(whole);
        let said: BTreeSet<_> = said.filter(|one| (1..=most).contains(one)).collect();
        match said.is_empty() {
            true => usual.map(i64::from).into_iter().collect(),
            false => said,
        }
    };
    let day = start.map(OffsetDateTime::day);
    if interval != 1 && ["weekly", "monthly", "yearly"].contains(&frequency.as_str()) {
        return Err(format!(
            "uses legacy {frequency} recurrence with interval > 1"
        ));
    }
    let cron = match frequency.as_str() {
        "hourly" => {
            let hours = match start {
                _ if interval == 1 => "*".to_owned(),
                Some(start) => format!("{}-23/{interval}", start.hour()),
                None => format!("*/{interval}"),
            };
            format!("{minute} {hours} * * *")
        }
        "daily" => {
            let more = ["weekdays", "monthDays", "months"];
            if more.iter().any(|key| said[*key].is_array()) {
                return Err("uses unsupported legacy daily recurrence constraints".to_owned());
            }
            let days = match interval {
                1 => "*".to_owned(),
                _ => format!("*/{interval}"),
            };
            format!("{minute} {hour} {days} * *")
        }
        "weekly" => {
            const DAYS: [&str; 7] = [
                "sunday",
                "monday",
                "tuesday",
                "wednesday",
                "thursday",
                "friday",
                "saturday",
            ];
            let named = items(&said["weekdays"]).filter_map(text);
            let named = named.filter_map(|name| {
                let is_it = |day: &&str| day.eq_ignore_ascii_case(&name);
                DAYS.iter().position(is_it)
            });
            let mut days: BTreeSet<usize> = named.collect();
            if days.is_empty() {
                let first = start.map(|at| usize::from(at.weekday().number_days_from_sunday()));
                days.extend(first);
            }
            if days.is_empty() {
                return Err("uses legacy weekly recurrence without weekdays".to_owned());
            }
            format!("{minute} {hour} * * {}", list(&days))
        }
        "monthly" => {
            let named = &said["ordinalWeekdays"];
            if named.as_array().is_some_and(|days| !days.is_empty()) {
                return Err("uses legacy ordinal monthly recurrence".to_owned());
            }
            let days = numbers("monthDays", 31, day);
            if days.is_empty() {
                return Err("uses legacy monthly recurrence without monthDays".to_owned());
            }
            let months = numbers("months", 12, None);
            let months = match months.is_empty() {
                true => "*".to_owned(),
                false => list(&months),
            };
            format!("{minute} {hour} {} {months} *", list(&days))
        }
        "yearly" => {
            let months = numbers("months", 12, start.map(|at| u8::from(at.month())));
            let days = numbers("monthDays", 31, day);
            if months.is_empty() || days.is_empty() {
                return Err(
                    "uses legacy yearly recurrence without month/monthDay anchors".to_owned(),
                );
            }
            format!("{minute} {hour} {} {} *", list(&days), list(&months))
        }
        _ => {
            return Err(format!(
                "uses unsupported legacy recurrence frequency \"{frequency}\""
            ));
        }
    };
    let trigger = json!({
        "kind": "schedule",
        "label": "Migrated legacy recurrence",
        "enabled": true,
        "cronExpression": cron,
        "timezone": zone,
    });
    let has_end = ["until", "count"].iter().any(|key| !said[*key].is_null());
    Ok((trigger, has_end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn cron(recurrence: Value, schedule: Value) -> Result<String, String> {
        let entry = json!({ "legacyRecurrence": recurrence, "legacySchedule": schedule });
        let (trigger, _) = of_recurrence(&entry)?;
        Ok(trigger["cronExpression"].as_str().unwrap().to_owned())
    }

    #[test]
    fn older_packages_say_when_in_words() {
        // A Thursday, and in Berlin it is an hour later.
        let start = json!({ "timezone": "Europe/Berlin", "startsAt": "2026-01-01T08:30:00Z" });
        let none = Value::Null;
        for (recurrence, schedule, expected) in [
            (json!({ "frequency": "hourly" }), &none, "0 * * * *"),
            (
                json!({ "frequency": "hourly", "interval": 4 }),
                &start,
                "30 9-23/4 * * *",
            ),
            (
                json!({ "frequency": "daily", "interval": 2 }),
                &start,
                "30 9 */2 * *",
            ),
            (json!({ "frequency": "weekly" }), &start, "30 9 * * 4"),
            (
                json!({ "frequency": "weekly", "weekdays": ["Friday", "monday"], "time": { "hour": 7, "minute": 5 } }),
                &none,
                "5 7 * * 1,5",
            ),
            (
                json!({ "frequency": "monthly", "monthDays": [15, 1, 40], "months": [3] }),
                &none,
                "0 0 1,15 3 *",
            ),
            (json!({ "frequency": "yearly" }), &start, "30 9 1 1 *"),
        ] {
            assert_eq!(cron(recurrence, schedule.clone()).as_deref(), Ok(expected));
        }
        let day = json!({ "startsAt": "2026-03-02" });
        let monthly = json!({ "frequency": "monthly" });
        assert_eq!(cron(monthly.clone(), day).as_deref(), Ok("0 0 2 * *"));
        for (recurrence, schedule) in [
            (json!({}), none.clone()),
            (json!({ "frequency": "often" }), none.clone()),
            (json!({ "frequency": "weekly" }), none.clone()),
            (
                json!({ "frequency": "weekly", "interval": 2 }),
                start.clone(),
            ),
            (json!({ "frequency": "daily", "months": [1] }), none.clone()),
            (
                json!({ "frequency": "daily", "time": { "hour": 24 } }),
                none,
            ),
            (monthly, json!({ "startsAt": "soon" })),
        ] {
            assert!(cron(recurrence.clone(), schedule).is_err(), "{recurrence}");
        }
    }

    #[test]
    fn rules_that_cannot_be_kept_are_told() {
        let mut rules = Rules::default();
        let schedule = |cron: &str, zone: &str| json!({ "kind": "schedule", "cronExpression": cron, "timezone": zone });
        let good = json!({
            "assigneeAgentSlug": "ada", "description": "For {{who}}",
            "routine": {
                "triggers": [schedule("0 9 * * *", "UTC")],
                "variables": [{ "name": "who", "defaultValue": "us" }, { "name": "gone" }],
            },
        });
        let read = rules.read(&good, "daily", "Daily");
        assert_eq!((rules.errors.len(), rules.warnings.len()), (0, 0));
        assert_eq!(read["status"], "active");
        assert_eq!(read["catch_up_policy"], "skip_missed");
        assert_eq!(read["variables"].as_array().unwrap().len(), 1);
        assert!(read["triggers"][0]["next_run_at"].is_string());
        for (at, wrong) in [
            ("/routine/triggers/0/cronExpression", json!("0 0 31 2 *")),
            ("/routine/triggers/0/timezone", json!("Moon/Base")),
            ("/routine/triggers/0/timezone", Value::Null),
            ("/routine/triggers/0/kind", json!("webhook")),
            ("/routine/variables/0/defaultValue", Value::Null),
            ("/routine/variables/0/name", json!("who is it")),
        ] {
            let mut bad = good.clone();
            *bad.pointer_mut(at).unwrap() = wrong;
            let mut rules = Rules::default();
            rules.read(&bad, "daily", "Daily");
            assert_eq!(rules.errors.len(), 1, "{at}: {:?}", rules.errors);
        }
        let mut odd = good.clone();
        odd["routine"]["concurrencyPolicy"] = json!("all");
        let mut rules = Rules::default();
        rules.read(&odd, "daily", &"x".repeat(MAX_ROUTINE_TITLE + 1));
        assert_eq!(rules.errors.len(), 2, "{:?}", rules.errors);
        let mut long = good.clone();
        long["description"] = json!("x".repeat(LONGEST_DOCUMENT + 1));
        long["routine"]["triggers"] = json!(vec![schedule("0 9 * * *", "UTC"); MOST_OF_ONE + 1]);
        let mut rules = Rules::default();
        rules.read(&long, "daily", "Daily");
        assert_eq!(rules.errors.len(), 2, "{:?}", rules.errors);
        let mut rules = Rules::default();
        for _ in 0..=MOST_SCHEDULES {
            rules.read(&good, "daily", "Daily");
        }
        assert_eq!(rules.errors.len(), 1);
    }

    #[test]
    fn what_only_means_something_elsewhere_stays_there() {
        let files =
            json!({ "a.md": "A", "b.md": "B", "c.png": { "encoding": "base64", "data": "" } });
        let files = files.as_object().unwrap();
        let mut own = ImportedFiles::of(files, &Config::from_getter(|_| None).unwrap());
        let mut reads = Reads::from(files, &mut own);
        let product = |kind: &str, provider: &str, url: &str| {
            json!({
                "type": kind, "provider": provider, "title": "It", "url": url, "isPrimary": true,
                "status": "odd", "metadata": { "openPath": "javascript:x", "size": 1 },
            })
        };
        let entry = json!({
            "labelNames": ["bug", "x".repeat(LONGEST_LABEL + 1)],
            "documents": [
                { "key": "Plan", "path": "./a.md" },
                { "key": "again", "path": "a.md" },
                { "key": "plan", "path": "b.md" },
                { "key": "../x", "path": "b.md" },
                { "key": "picture", "path": "c.png" },
            ],
            "workProducts": [
                product("pull_request", "github", "ftp://example.com/0"),
                product("pull_request", "github", "https://example.com/1"),
                product("pull_request", "github", "https://example.com/2"),
                product("pull_request", "github", "javascript:alert(1)"),
                product("spaceship", "github", "https://example.com/3"),
                product("artifact", "paperclip", "https://example.com/4"),
            ],
            "monitor": { "notes": "Look", "scheduledBy": "nobody" },
        });
        let (mut input, mut warnings) = (json!({ "slug": "one" }), Vec::new());
        reads.put(&mut input, &entry, &[], &mut warnings);
        assert_eq!(input["label_names"], json!(["bug"]));
        assert_eq!(
            input["documents"],
            json!([{ "key": "plan", "title": null, "path": "a.md" }])
        );
        let products = input["work_products"].as_array().unwrap();
        assert_eq!(products.len(), 2);
        assert_eq!(products[0]["metadata"], json!({ "size": 1 }));
        assert_eq!(products[0]["status"], "active");
        assert_eq!(
            (&products[0]["isPrimary"], &products[1]["isPrimary"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(
            input["monitor"],
            json!({ "notes": "Look", "scheduled_by": "board" })
        );
        // A long label, four documents, a file, and what is wrong.
        assert_eq!(warnings.len(), 7, "{warnings:?}");
    }
}
