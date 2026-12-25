//! How automated a responsibility is, which of its tasks to automate first,
//! and how (W4-21; TS `responsibility-automation.ts` of the shared package).
//! Rules only: nothing is read here.

use paperclip_db::automation::WorkTask;
use serde_json::{Value, json};

use crate::routes_routine_offers::{Cadence, Frequency, Weekday};

/// A task that is done counts as work by hand for so many days.
pub(crate) const RECENT_DAYS: i64 = 30;
/// So many tasks and routines are listed for each responsibility.
pub(crate) const MOST_LISTED: usize = 6;

/// From the least to the most automated.
pub(crate) const LEVELS: [&str; 4] = ["manual", "some_automated", "mostly_automated", "automated"];
/// From this share on it is mostly automated.
const MOSTLY: f64 = 0.5;

const WHEN: &str = "09:00";

/// What of the work runs by itself, from 0 to 1. `None` without any work.
pub(crate) fn share(automations: usize, manual: usize) -> Option<f64> {
    let all = automations + manual;
    (all > 0).then(|| automations as f64 / all as f64)
}

pub(crate) fn level(automations: usize, manual: usize) -> &'static str {
    match share(automations, manual) {
        _ if automations == 0 => LEVELS[0],
        _ if manual == 0 => LEVELS[3],
        Some(share) if share >= MOSTLY => LEVELS[2],
        _ => LEVELS[1],
    }
}

/// A word without its ending, so that "reviews" is found as "review".
fn stem(word: &str) -> String {
    let word = word.to_ascii_lowercase();
    let ends = ["ing", "ed", "es", "s"].iter();
    let cut = ends
        .filter_map(|end| word.strip_suffix(*end))
        .find(|cut| cut.len() >= 3)
        .unwrap_or(&word);
    let short = cut.strip_suffix('e').filter(|_| cut.len() > 3);
    short.unwrap_or(cut).to_owned()
}

/// A word of a title, as written and as it is compared.
struct Token<'a> {
    raw: &'a str,
    stem: String,
}

fn tokens(title: &str) -> Vec<Token<'_>> {
    let words = title.split(|one: char| !one.is_ascii_alphanumeric());
    let words = words.filter(|word| !word.is_empty());
    let token = |raw| Token {
        raw,
        stem: stem(raw),
    };
    words.map(token).collect()
}

const WEEKDAYS: [(&str, Weekday); 7] = [
    ("sunday", Weekday::Sunday),
    ("monday", Weekday::Monday),
    ("tuesday", Weekday::Tuesday),
    ("wednesday", Weekday::Wednesday),
    ("thursday", Weekday::Thursday),
    ("friday", Weekday::Friday),
    ("saturday", Weekday::Saturday),
];
/// These say when the work is done.
const TIMES: [&str; 13] = [
    "daily",
    "nightly",
    "hourly",
    "weekly",
    "biweekly",
    "fortnightly",
    "monthly",
    "quarterly",
    "yearly",
    "annual",
    "annually",
    "weekday",
    "weekdays",
];
/// "every" and "each" say when, if one of these or a day comes next.
const UNITS: [&str; 10] = [
    "day", "morning", "evening", "night", "week", "weekday", "month", "quarter", "year", "hour",
];
/// What usually comes round again, without saying when.
const PRODUCTS: [&str; 10] = [
    "report",
    "review",
    "audit",
    "reconcile",
    "reconciliation",
    "digest",
    "recap",
    "roundup",
    "newsletter",
    "standup",
];
/// Work that begins when something comes in.
const ARRIVALS: [&str; 13] = [
    "when",
    "new",
    "incoming",
    "inbound",
    "reply",
    "replies",
    "request",
    "ticket",
    "alert",
    "submitted",
    "submission",
    "signup",
    "triage",
];
const ARRIVAL_PHRASES: [&[&str]; 2] = [&["pull", "request"], &["sign", "up"]];
/// Watching for something.
const WATCHES: [&str; 8] = [
    "monitor", "ensure", "chase", "waiting", "waited", "overdue", "stale", "followup",
];
const WATCH_PHRASES: [&[&str]; 7] = [
    &["keep", "an", "eye"],
    &["make", "sure"],
    &["check", "whether"],
    &["check", "that"],
    &["check", "if"],
    &["follow", "up"],
    &["watch", "for"],
];
/// What is sent regularly: "send the board update".
const SENT: [&str; 7] = [
    "update",
    "digest",
    "recap",
    "report",
    "newsletter",
    "summary",
    "roundup",
];
/// So many words may be between "send" and what is sent.
const SEND_REACH: usize = 3;

fn is_one_of(stemmed: &str, words: &[&str]) -> bool {
    words.iter().any(|word| stem(word) == stemmed)
}

fn is_weekday(stemmed: &str) -> bool {
    WEEKDAYS.iter().any(|(name, _)| stem(name) == stemmed)
}

fn joined(tokens: &[Token<'_>]) -> String {
    let words: Vec<&str> = tokens.iter().map(|token| token.raw).collect();
    words.join(" ")
}

fn word(tokens: &[Token<'_>], words: &[&str]) -> Option<String> {
    let found = tokens.iter().find(|token| is_one_of(&token.stem, words));
    found.map(|token| token.raw.to_owned())
}

/// The words of the first of these phrases that is there.
fn phrase(tokens: &[Token<'_>], phrases: &[&[&str]]) -> Option<String> {
    phrases.iter().find_map(|phrase| {
        let is_it = |part: &&[Token<'_>]| {
            let mut both = part.iter().zip(phrase.iter());
            both.all(|(token, word)| token.stem == stem(word))
        };
        tokens.windows(phrase.len()).find(is_it).map(joined)
    })
}

fn is_every(token: &Token<'_>) -> bool {
    token.stem == "every" || token.stem == "each"
}

fn time(tokens: &[Token<'_>]) -> Option<String> {
    let every = tokens.windows(2).find(|pair| {
        let unit = &pair[1].stem;
        is_every(&pair[0]) && (is_one_of(unit, &UNITS) || is_weekday(unit))
    });
    let named = || {
        let is_time =
            |token: &&Token<'_>| is_one_of(&token.stem, &TIMES) || is_weekday(&token.stem);
        tokens
            .iter()
            .find(is_time)
            .map(|token| token.raw.to_owned())
    };
    every.map(joined).or_else(named)
}

fn sends(tokens: &[Token<'_>]) -> Option<String> {
    let send = stem("send");
    (0..tokens.len())
        .filter(|at| tokens[*at].stem == send)
        .find_map(|at| {
            let after = tokens[at + 1..].iter().take(SEND_REACH + 1);
            let mut after = after.map(|token| is_one_of(&token.stem, &SENT));
            let end = after.position(|is_sent| is_sent)?;
            Some(joined(&tokens[at..=at + 1 + end]))
        })
}

fn cadence(frequency: Frequency) -> Cadence {
    Cadence {
        frequency,
        day_of_week: (frequency == Frequency::Weekly).then_some(Weekday::Monday),
        day_of_month: (frequency == Frequency::Monthly).then_some(1),
        time: WHEN.to_owned(),
    }
}

/// How often a new automation runs when nothing says it.
pub(crate) fn usual_cadence() -> Cadence {
    cadence(Frequency::Weekly)
}

/// How often a title says, always at nine in the morning. Quarterly, hourly
/// and the like cannot be said, so that is left open.
fn cadence_of(tokens: &[Token<'_>]) -> Option<Cadence> {
    let has = |words: &[&str]| tokens.iter().any(|token| is_one_of(&token.stem, words));
    let day = tokens.iter().find_map(|token| {
        let day = WEEKDAYS.iter().find(|(name, _)| stem(name) == token.stem);
        day.map(|(_, day)| *day)
    });
    if day.is_some() {
        let mut weekly = cadence(Frequency::Weekly);
        weekly.day_of_week = day;
        return Some(weekly);
    }
    let every_day = tokens
        .windows(2)
        .any(|pair| is_every(&pair[0]) && is_one_of(&pair[1].stem, &["day", "morning"]));
    if has(&["weekday"]) {
        Some(cadence(Frequency::Weekdays))
    } else if has(&["daily", "nightly"]) || every_day {
        Some(cadence(Frequency::Daily))
    } else if has(&["weekly", "week"]) {
        Some(cadence(Frequency::Weekly))
    } else if has(&["monthly", "month"]) {
        Some(cadence(Frequency::Monthly))
    } else {
        None
    }
}

/// A guess at how a task could be automated, from its title alone. The agent
/// works it out in the conversation.
#[derive(Clone)]
pub(crate) struct Hint {
    trigger: &'static str,
    signal: &'static str,
    /// The words of the title that say so.
    words: String,
    pub(crate) cadence: Option<Cadence>,
    label: Option<String>,
    pub(crate) why: String,
}

impl Hint {
    pub(crate) fn shown(&self) -> Value {
        json!({
            "trigger": self.trigger,
            "signal": self.signal,
            "words": self.words,
            "cadence": self.cadence,
            "cadenceLabel": self.label,
            "why": self.why,
        })
    }
}

/// The strongest sign counts: a time, then watching for something, then
/// something that comes in, then what is made regularly.
pub(crate) fn hint(title: &str) -> Option<Hint> {
    let tokens = tokens(title);
    let guess = |trigger, signal, words: String, why: String| Hint {
        trigger,
        signal,
        words,
        cadence: None,
        label: None,
        why,
    };
    if let Some(words) = time(&tokens) {
        let cadence = cadence_of(&tokens);
        let rhythm = cadence.clone().and_then(|cadence| cadence.checked().ok());
        let label = rhythm.map(|rhythm| rhythm.label);
        let why = match &label {
            Some(label) => format!(
                "The title says “{words}”, so a schedule could fit: {}{}.",
                label[..1].to_ascii_lowercase(),
                &label[1..]
            ),
            None => format!(
                "The title says “{words}”, so a schedule could fit; how often is still to settle."
            ),
        };
        return Some(Hint {
            cadence,
            label,
            ..guess("schedule", "time", words, why)
        });
    }
    if let Some(words) = phrase(&tokens, &WATCH_PHRASES).or_else(|| word(&tokens, &WATCHES)) {
        let why = format!(
            "It sounds like watching for something (“{words}”), so a standing check on each \
             wake-up could fit."
        );
        return Some(guess("standing_check", "watch", words, why));
    }
    if let Some(words) = phrase(&tokens, &ARRIVAL_PHRASES).or_else(|| word(&tokens, &ARRIVALS)) {
        let why = format!(
            "It sounds like reacting to something coming in (“{words}”), so a webhook could \
             start it."
        );
        return Some(guess("webhook", "arrival", words, why));
    }
    let words = sends(&tokens).or_else(|| word(&tokens, &PRODUCTS))?;
    let why = format!(
        "“{words}” usually comes round regularly, so a schedule could fit; how often is still to \
         settle."
    );
    Some(guess("schedule", "production", words, why))
}

/// Why a task is listed.
pub(crate) fn reason(task: &WorkTask, is_offered: bool, is_hinted: bool) -> &'static str {
    match (task.status == "done", task.agent.is_some()) {
        _ if is_offered => "pending_offer",
        _ if is_hinted => "hint",
        (true, true) => "done_by_agent",
        (true, false) => "done",
        (false, true) => "with_agent",
        (false, false) => "open",
    }
}

/// A task by hand, with what is known of automating it.
pub(crate) struct Candidate<'a> {
    pub(crate) task: &'a WorkTask,
    pub(crate) hint: Option<Hint>,
    pub(crate) is_offered: bool,
}

/// Those most worth automating first: what an agent offered to repeat, then
/// what has a hint, then what is done, then what an agent has. The newest come
/// first among those that are alike.
pub(crate) fn rank(candidates: &mut [Candidate<'_>]) {
    let keys = |one: &Candidate<'_>| {
        [
            one.is_offered,
            one.hint.is_some(),
            one.task.status == "done",
            one.task.agent.is_some(),
        ]
    };
    let recent = |one: &Candidate<'_>| {
        let at = one.task.completed_at.as_ref();
        at.unwrap_or(&one.task.updated_at).clone()
    };
    candidates.sort_by(|one, other| {
        let by = |one: &Candidate<'_>| (keys(one), recent(one));
        let order = by(other).cmp(&by(one));
        order.then_with(|| one.task.id.cmp(&other.task.id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_has_its_level() {
        for (automations, manual, expected) in [
            (0, 0, "manual"),
            (0, 3, "manual"),
            (1, 2, "some_automated"),
            (1, 1, "mostly_automated"),
            (2, 0, "automated"),
        ] {
            assert_eq!(level(automations, manual), expected);
        }
        assert_eq!(share(0, 0), None);
        assert_eq!(share(1, 3), Some(0.25));
    }

    #[test]
    fn a_title_gives_a_hint() {
        let told = |title: &str| {
            let hint = hint(title)?.shown();
            let text = |key: &str| hint[key].as_str().unwrap_or("-").to_owned();
            Some([text("trigger"), text("words"), text("cadenceLabel")].join("|"))
        };
        for (title, expected) in [
            (
                "Weekly pricing review",
                "schedule|Weekly|Every Monday at 9 AM",
            ),
            ("Monday metrics", "schedule|Monday|Every Monday at 9 AM"),
            ("Fridays: invoices", "schedule|Fridays|Every Friday at 9 AM"),
            (
                "Look each morning",
                "schedule|each morning|Every day at 9 AM",
            ),
            ("Quarterly numbers", "schedule|Quarterly|-"),
            (
                "Weekdays standup",
                "schedule|Weekdays|Every weekday at 9 AM",
            ),
            (
                "Monthly close",
                "schedule|Monthly|On the 1st of every month at 9 AM",
            ),
            ("Follow up on new leads", "standing_check|Follow up|-"),
            ("Chasing payments", "standing_check|Chasing|-"),
            ("Sort incoming mail", "webhook|incoming|-"),
            ("Look at pull requests", "webhook|pull requests|-"),
            ("Send the board update", "schedule|Send the board update|-"),
            ("Reviews of vendors", "schedule|Reviews|-"),
        ] {
            assert_eq!(told(title).as_deref(), Some(expected), "{title}");
        }
        for none in [
            "Fix the checkout button",
            "Every thing",
            "",
            "Send it at last to the update",
        ] {
            assert_eq!(told(none), None, "{none}");
        }
        assert_eq!(
            hint("Weekly mail").unwrap().why,
            "The title says “Weekly”, so a schedule could fit: every Monday at 9 AM."
        );
    }

    #[test]
    fn the_best_come_first() {
        let task = |id: &str, title: &str, status: &str, agent: bool, at: &str| WorkTask {
            duty: "duty".to_owned(),
            id: id.to_owned(),
            identifier: None,
            title: title.to_owned(),
            status: status.to_owned(),
            agent: agent.then(|| "agent".to_owned()),
            user: None,
            completed_at: None,
            updated_at: at.to_owned(),
            is_manual: true,
        };
        let tasks = [
            task("a", "Fix it", "todo", false, "2026-01-03"),
            task("b", "Fix it", "todo", true, "2026-01-01"),
            task("c", "Fix it", "done", false, "2026-01-01"),
            task("d", "Fix it", "done", false, "2026-01-02"),
            task("e", "Weekly fix", "todo", false, "2026-01-01"),
            task("f", "Fix it", "done", true, "2026-01-01"),
            task("g", "Fix it", "todo", false, "2026-01-03"),
        ];
        let candidate = |task: &'_ WorkTask| (task.id == "f", hint(&task.title));
        let mut ranked: Vec<Candidate<'_>> = tasks
            .iter()
            .map(|task| {
                let (is_offered, hint) = candidate(task);
                Candidate {
                    task,
                    hint,
                    is_offered,
                }
            })
            .collect();
        rank(&mut ranked);
        let ids: Vec<&str> = ranked.iter().map(|one| one.task.id.as_str()).collect();
        assert_eq!(ids, ["f", "e", "d", "c", "b", "a", "g"]);
        let reasons: Vec<&str> = ranked
            .iter()
            .map(|one| reason(one.task, one.is_offered, one.hint.is_some()))
            .collect();
        let expected = [
            "pending_offer",
            "hint",
            "done",
            "done",
            "with_agent",
            "open",
            "open",
        ];
        assert_eq!(reasons, expected);
    }
}
