//! Whom a card of the attention feed is for, when it is old, and in which
//! order cards come (W4-17). No reading here. Mirrors the rules in TS
//! `services/attention.ts`.

use std::cmp::Ordering;

use paperclip_db::decision_queues::SourceKind;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Date, Duration, OffsetDateTime, Time};

/// A card on which nothing important happened for so long is old.
const OLD_AFTER: Duration = Duration::days(30);
/// One that is for nobody goes to the company after this time.
const LEFT_AFTER: Duration = Duration::days(7);
/// A decision is old when this many tenths of its time are over.
const TENTHS_BEFORE_END: i32 = 8;
const EXCERPT: usize = 160;

/// For whom a card is, which does not say who may answer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Audience {
    Person(String, &'static str),
    /// Anybody can take it.
    Nobody,
    /// It concerns running the company.
    Company,
}

impl Audience {
    pub fn is(&self, user: &str) -> bool {
        matches!(self, Self::Person(person, _) if person == user)
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Person(user, why) => json!({ "kind": "user", "userId": user, "reason": why }),
            Self::Nobody => json!({ "kind": "pool", "userId": null, "reason": "none" }),
            Self::Company => json!({ "kind": "company", "userId": null, "reason": "none" }),
        }
    }
}

/// What a card knows about whom it is for.
#[derive(Debug, Clone, Default)]
pub(crate) struct Route {
    pub company: bool,
    /// Who was asked by name.
    pub addressee: Option<String>,
    /// Who wants an approval.
    pub requester: Option<String>,
    /// Who was given a stopped task to mend.
    pub owner: Option<String>,
}

/// What its task knows about it.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskPeople {
    pub talks: Option<String>,
    pub assignee: Option<String>,
    /// Who began the work.
    pub beginner: Option<String>,
}

/// The first of these that is somebody.
pub(crate) fn audience_of(route: &Route, task: &TaskPeople) -> Audience {
    if route.company {
        return Audience::Company;
    }
    let found = [
        (&route.addressee, "addressee"),
        (&route.requester, "requester"),
        (&route.owner, "assignee"),
        (&task.talks, "conversation"),
        (&task.assignee, "assignee"),
        (&task.beginner, "instigator"),
    ];
    let person = found
        .into_iter()
        .find_map(|(person, why)| person.clone().map(|person| (person, why)));
    match person {
        Some((person, why)) => Audience::Person(person, why),
        None => Audience::Nobody,
    }
}

/// Where a card goes that waited too long, so that it does not get lost. It
/// stays open all the same.
pub(crate) fn audience_later(audience: Audience, age: Duration, is_required: bool) -> Audience {
    match audience {
        Audience::Nobody if age >= LEFT_AFTER => Audience::Company,
        Audience::Person(..) if is_required && age >= OLD_AFTER => Audience::Company,
        other => other,
    }
}

/// The times that make a card old.
pub(crate) struct Times<'a> {
    pub now: OffsetDateTime,
    pub since: &'a str,
    pub created: &'a str,
    /// Of a decision only.
    pub expires: Option<&'a str>,
}

impl Times<'_> {
    pub fn age(&self) -> Duration {
        at(self.since).map_or(Duration::ZERO, |since| self.now - since)
    }
}

/// Why a card is old, if it is.
pub(crate) fn old_because(
    times: &Times<'_>,
    task_status: Option<&str>,
    audience: &Audience,
) -> Option<&'static str> {
    if matches!(task_status, Some("done" | "cancelled")) {
        return Some("issue_closed");
    }
    if let (Some(end), Some(begin)) = (times.expires.and_then(at), at(times.created)) {
        let (whole, gone) = (end - begin, times.now - begin);
        if whole.is_positive() && gone * 10 >= whole * TENTHS_BEFORE_END {
            return Some("decision_expiring");
        }
    }
    let age = times.age();
    if age >= OLD_AFTER {
        return Some("aged");
    }
    (*audience == Audience::Nobody && age >= LEFT_AFTER).then_some("unowned")
}

/// A name for what a card asks, and whether it asks the one who looks. A card
/// that was hidden comes back when one of these changes.
pub(crate) fn fingerprint(kind: SourceKind, content: &Value, for_viewer: bool) -> String {
    let content = json!({ "v": 1, "sourceKind": kind.as_str(), "content": content });
    let hash = crate::auth::sha256_hex(&content.to_string());
    let whom = if for_viewer { "me" } else { "other" };
    format!("{}.{whom}", &hash[..32])
}

/// Whether a card is still the one that was hidden. None when it was hidden
/// without saying which one it was.
pub(crate) fn is_the_hidden_one(hidden: Option<&str>, current: &str) -> Option<bool> {
    let (old, old_whom) = hidden?.split_once('.').unwrap_or((hidden?, ""));
    let (new, whom) = current.split_once('.').unwrap_or((current, ""));
    Some(old == new && !(whom == "me" && old_whom != "me"))
}

pub(crate) fn at(stamp: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(stamp, &Rfc3339).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Severity {
    High,
    Medium,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
        }
    }
}

/// Which kind comes first when all else is the same.
pub(crate) fn rank_of(kind: SourceKind) -> u8 {
    match kind {
        SourceKind::FailedRun => 0,
        SourceKind::RecoveryAction => 1,
        SourceKind::BlockerAttention => 2,
        SourceKind::BudgetAlert => 3,
        SourceKind::AgentErrorAlert => 4,
        SourceKind::Approval => 5,
        SourceKind::Decision => 6,
        SourceKind::Interaction => 7,
        SourceKind::Review => 8,
        SourceKind::ProductivityReview => 9,
        SourceKind::JoinRequest => 10,
    }
}

/// By when somebody said to decide, for sorting: those with a day first, then
/// those that can wait, then the rest.
pub(crate) fn decide_order(said: Option<&str>, now: OffsetDateTime) -> (u8, OffsetDateTime) {
    let end_of = |day: Date| day.with_time(Time::MAX).assume_utc();
    let today = now.to_offset(time::UtcOffset::UTC).date();
    let never = end_of(Date::MAX);
    match said {
        Some("today") => (0, end_of(today)),
        // The week ends on Sunday.
        Some("this_week") => {
            let left = 7 - i64::from(today.weekday().number_from_monday());
            (0, end_of(today.saturating_add(Duration::days(left))))
        }
        Some("whenever") => (1, never),
        Some(day) => {
            let written = time::macros::format_description!("[year]-[month]-[day]");
            Date::parse(day, written).map_or((2, never), |day| (0, end_of(day)))
        }
        None => (2, never),
    }
}

/// The later one first, and one without a time last.
pub(crate) fn later_first(left: &str, right: &str) -> Ordering {
    right.cmp(left)
}

/// The beginning of a text without its markdown.
pub(crate) fn excerpt(text: &str) -> Option<String> {
    let plain = plain_text(text);
    if plain.is_empty() {
        return None;
    }
    if plain.chars().count() <= EXCERPT {
        return Some(plain);
    }
    let cut: String = plain.chars().take(EXCERPT - 1).collect();
    Some(format!("{}...", cut.trim_end()))
}

/// Leaves out what only marks a text up. What stands inside words stays.
pub(crate) fn plain_text(text: &str) -> String {
    let mut words = Vec::new();
    let mut in_code = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        let marks_only = line.len() >= 3 && line.chars().all(|c| "-*_ ".contains(c));
        if in_code || marks_only {
            continue;
        }
        let title = line.trim_start_matches('#');
        let line = if title.starts_with(' ') { title } else { line };
        let line = line.trim_start_matches([' ', '>']);
        let line = ["- ", "* ", "+ "]
            .iter()
            .find_map(|mark| line.strip_prefix(mark))
            .unwrap_or(line);
        let line = without_links(line)
            .replace("**", "")
            .replace("~~", "")
            .replace('`', "");
        words.extend(line.split_whitespace().map(str::to_owned));
    }
    words.join(" ")
}

/// `[text](address)` becomes its text, and a picture goes.
fn without_links(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let link = rest[open..].find("](").and_then(|middle| {
            let end = rest[open + middle..].find(')')?;
            Some((open + middle, open + middle + end))
        });
        let Some((middle, end)) = link else {
            break;
        };
        let before = &rest[..open];
        match before.strip_suffix('!') {
            Some(before) => out.push_str(before),
            None => {
                out.push_str(before);
                out.push_str(&rest[open + 1..middle]);
            }
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(who: &str) -> Option<String> {
        Some(who.to_owned())
    }

    #[test]
    fn a_card_is_for_the_first_who_is_known() {
        let mut route = Route::default();
        let mut task = TaskPeople::default();
        assert_eq!(audience_of(&route, &task), Audience::Nobody);
        task.beginner = some("beginner");
        assert!(audience_of(&route, &task).is("beginner"));
        task.assignee = some("assignee");
        assert!(audience_of(&route, &task).is("assignee"));
        task.talks = some("talks");
        assert!(audience_of(&route, &task).is("talks"));
        route.requester = some("requester");
        assert!(audience_of(&route, &task).is("requester"));
        route.addressee = some("addressee");
        assert!(audience_of(&route, &task).is("addressee"));
        route.company = true;
        assert_eq!(audience_of(&route, &task), Audience::Company);
    }

    #[test]
    fn what_waits_too_long_goes_to_the_company() {
        let ann = || Audience::Person("ann".to_owned(), "addressee");
        let days = Duration::days;
        for (audience, age, required, then) in [
            (Audience::Nobody, 6, false, Audience::Nobody),
            (Audience::Nobody, 7, false, Audience::Company),
            (ann(), 29, true, ann()),
            (ann(), 30, false, ann()),
            (ann(), 30, true, Audience::Company),
        ] {
            assert_eq!(audience_later(audience, days(age), required), then);
        }
    }

    #[test]
    fn a_card_is_old_for_a_reason() {
        let now = at("2026-12-25T00:00:00.000Z").unwrap();
        let old = |since: &str, expires: Option<&str>, status: Option<&str>, who: &Audience| {
            let times = Times {
                now,
                since,
                created: since,
                expires,
            };
            old_because(&times, status, who)
        };
        let ann = Audience::Person("ann".to_owned(), "addressee");
        let new = "2026-12-17T00:00:00.000Z";
        assert_eq!(old(new, None, Some("todo"), &ann), None);
        assert_eq!(old(new, None, Some("done"), &ann), Some("issue_closed"));
        assert_eq!(old(new, None, None, &Audience::Nobody), Some("unowned"));
        let month = "2026-11-25T00:00:00.000Z";
        assert_eq!(old(month, None, None, &ann), Some("aged"));
        // Eight days of ten are over, and then of eleven.
        let ends = Some("2026-12-27T00:00:00.000Z");
        assert_eq!(old(new, ends, None, &ann), Some("decision_expiring"));
        let ends = Some("2026-12-28T00:00:00.000Z");
        assert_eq!(old(new, ends, None, &ann), None);
    }

    #[test]
    fn a_hidden_card_comes_back_when_it_asks_something_else() {
        let mark = |content: &str, me| fingerprint(SourceKind::Review, &json!(content), me);
        let same = |hidden: String, now: String| is_the_hidden_one(Some(&hidden), &now).unwrap();
        assert!(same(mark("a", true), mark("a", true)));
        assert!(same(mark("a", true), mark("a", false)));
        assert!(!same(mark("a", false), mark("a", true)));
        assert!(!same(mark("a", true), mark("b", true)));
        assert_eq!(is_the_hidden_one(None, &mark("a", true)), None);
    }

    #[test]
    fn the_week_ends_on_sunday() {
        let day = |text: &str| at(text).unwrap();
        // A Friday, and a Sunday.
        for now in ["2026-12-25T10:00:00Z", "2026-12-27T10:00:00Z"] {
            let (first, end) = decide_order(Some("this_week"), day(now));
            assert_eq!((first, end.date()), (0, day("2026-12-27T00:00:00Z").date()));
        }
        let now = day("2026-12-25T10:00:00Z");
        let order = |said| decide_order(said, now);
        assert!(order(Some("today")) < order(Some("2026-12-26")));
        assert!(order(Some("2099-01-01")) < order(Some("whenever")));
        assert!(order(Some("whenever")) < order(None));
    }

    #[test]
    fn an_excerpt_is_plain() {
        let text = "# Plan (#2)\n\n- **First** the [guide](https://a.b/c) of `snake_case`\n\
                    ```\ncode\n```\n---\n> in-review ![shot](x.png) end [1";
        assert_eq!(
            excerpt(text).unwrap(),
            "Plan (#2) First the guide of snake_case in-review end [1"
        );
        assert_eq!(excerpt(" \n```\nonly\n```"), None);
        let long = excerpt(&"ä".repeat(400)).unwrap();
        assert_eq!(long.chars().count(), EXCERPT - 1 + 3);
    }
}
