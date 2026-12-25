//! Which runs that failed the server has tried again by itself (P50), by what
//! Claude Code and Codex say when they give up (TS `parse.ts` of both).

use std::time::Duration;

use super::task_drain::TaskDrain;

use jiff::tz::TimeZone;
use paperclip_db::Store;
use paperclip_db::run_retries::Ended;
use paperclip_domain::now;
use time::OffsetDateTime;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use super::routines::time_zone;

/// How often it looks for runs whose time has come.
const EVERY: Duration = Duration::from_secs(5);

/// Written by the server itself about a run that it ended.
pub(crate) const SHUTDOWN: Ended = Ended::Restarted("server_shutdown_interrupted");

/// What is said of an account that is used up.
const USED_UP: [&str; 13] = [
    "session limit reached",
    "session limit exceeded",
    "out of extra usage",
    "extra usage",
    "5-hour limit reached",
    "5 hour limit reached",
    "5hour limit reached",
    "weekly limit reached",
    "usage limit reached",
    "usage cap reached",
    "servicequotaexceededexception",
    "you've hit your limit",
    "you've hit your usage limit",
];

/// What is said by somebody who has too much to do.
const BUSY: [&str; 19] = [
    "rate limit",
    "rate-limit",
    "rate_limit",
    "ratelimit",
    "too many requests",
    "overloaded",
    "service unavailable",
    "high demand",
    "try again later",
    "temporarily unavailable",
    "temporary errors",
    "throttled",
    "throttling",
    "api error: 429",
    "api error: 503",
    "api error: 529",
    "status 429",
    "status 503",
    "status 529",
];

/// These do not end by waiting, whatever else is said.
const NOT_BY_WAITING: [&str; 5] = [
    "please run /login",
    "not logged in",
    "invalid api key",
    "authentication_error",
    "oauth token",
];

/// Whether a run of this program that ended so can be tried again. `rest` is
/// what it wrote beside its answer.
pub(super) fn ended(adapter: &str, error: &str, rest: &str, at: OffsetDateTime) -> Option<Ended> {
    ended_here(adapter, error, rest, (at, zone_here))
}

/// The zone of this machine. None when it cannot be told, as a time that is
/// guessed can be hours wrong.
fn zone_here() -> Option<TimeZone> {
    TimeZone::try_system().ok()
}

/// When something is said, and by which zone if none is named.
type Said = (OffsetDateTime, fn() -> Option<TimeZone>);

fn ended_here(adapter: &str, error: &str, rest: &str, when: Said) -> Option<Ended> {
    let is_claude = adapter == "claude_local";
    if !is_claude && adapter != "codex_local" {
        return None;
    }
    // Some write it with the quotes of a printer.
    let said = format!("{error}\n{rest}")
        .replace('\u{2019}', "'")
        .to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| said.contains(word));
    if is_claude && said.contains("subtype=error_max_turns") {
        return Some(Ended::OutOfTurns);
    }
    if has(&NOT_BY_WAITING) {
        return None;
    }
    let is_used_up = has(&USED_UP)
        || (is_claude && has_own_limit(&said))
        || (!is_claude && has(&["usage limit", "at capacity", "capacity limit"]));
    if is_used_up {
        return Some(Ended::UsedUp(free_again(&said, when)));
    }
    let is_busy = match is_claude {
        true => has(&BUSY),
        // It tries most of that again by itself.
        false => has(&["high demand", "temporary errors"]),
    };
    is_busy.then_some(Ended::Busy(match is_claude {
        true => "claude_transient_upstream",
        false => "codex_transient_upstream",
    }))
}

/// "You've hit your Opus limit", with one word for which.
fn has_own_limit(said: &str) -> bool {
    said.match_indices("you've hit your ").any(|(at, start)| {
        let mut words = said[at + start.len()..].split_whitespace();
        words.nth(1).is_some_and(|word| word.starts_with("limit"))
    })
}

/// When an account can be used again, by "resets 3pm (Europe/Berlin)", "resets
/// Nov 12, 6pm (UTC)" or "try again at 4:30 PM". Without a zone it is the clock
/// of this machine, on which the program ran.
fn free_again(said: &str, when: Said) -> Option<OffsetDateTime> {
    let starts = [
        "resets at ",
        "resets on ",
        "resets ",
        "reset at ",
        "try again at ",
    ];
    starts.iter().find_map(|start| {
        let (_, rest) = said.split_once(start)?;
        moment(rest.lines().next()?, when)
    })
}

const JUST_NOW: time::Duration = time::Duration::minutes(5);

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

fn moment(said: &str, (at, zone_here): Said) -> Option<OffsetDateTime> {
    let zone = match said
        .split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'))
    {
        Some((name, _)) => named(name.trim())?,
        None => zone_here()?,
    };
    let now = jiff::Timestamp::from_second(at.unix_timestamp()).ok()?;
    let today = now.to_zoned_datetime(zone.clone());
    let clock = said.split('(').next().unwrap_or(said).replace(',', " ");
    let mut words = clock
        .split_whitespace()
        .filter(|word| *word != "at")
        .peekable();
    let month = words.peek().and_then(|word| {
        let month = MONTHS.iter().position(|month| word.starts_with(month))?;
        i8::try_from(month + 1).ok()
    });
    let day = match month {
        Some(_) => {
            words.next();
            let day = words.next()?.trim_end_matches(char::is_alphabetic);
            Some(day.parse::<i8>().ok()?)
        }
        None => None,
    };
    let mut word = words.next()?.to_owned();
    // A year, which has four digits and nothing else.
    if day.is_some() && word.len() == 4 && word.bytes().all(|b| b.is_ascii_digit()) {
        word = words.next()?.to_owned();
    }
    let (hour, minute) = clock_of(&word, words.next())?;
    let date = match (month, day) {
        (Some(month), Some(day)) => {
            // The one next to now, as at the end of a year.
            let years = [today.year() - 1, today.year(), today.year() + 1];
            let dates = years
                .iter()
                .filter_map(|year| jiff::civil::Date::new(*year, month, day).ok());
            dates.min_by_key(|date| (date.duration_since(today.date()).as_secs()).abs())?
        }
        _ => today.date(),
    };
    let on = |date: jiff::civil::Date| {
        let then = date.at(hour, minute, 0, 0);
        let then = then.to_zoned_datetime(zone.clone()).ok()?;
        OffsetDateTime::from_unix_timestamp(then.timestamp().as_second()).ok()
    };
    let then = on(date)?;
    // An hour that is over is the one of tomorrow, unless it only just came.
    match day {
        None if then + JUST_NOW <= at => on(date.tomorrow().ok()?),
        _ => Some(then),
    }
}

/// A zone by its name, which was written in small letters.
fn named(name: &str) -> Option<TimeZone> {
    match name {
        "utc" | "gmt" => Some(TimeZone::UTC),
        name => time_zone(name),
    }
}

/// "3pm", "3:30pm", "3:30 pm" or "15:30".
fn clock_of(word: &str, then: Option<&str>) -> Option<(i8, i8)> {
    let digits = word.trim_end_matches(|c: char| !c.is_ascii_digit());
    let mut half = &word[digits.len()..];
    if half.is_empty() {
        half = then.unwrap_or_default();
    }
    let (hour, minute) = match digits.split_once(':') {
        Some((hour, minute)) => (hour.parse::<i8>().ok()?, minute.parse::<i8>().ok()?),
        None => (digits.parse::<i8>().ok()?, 0),
    };
    let half = half.replace('.', "");
    let hour = match half.get(..2) {
        Some("am") if (1..=12).contains(&hour) => hour % 12,
        Some("pm") if (1..=12).contains(&hour) => hour % 12 + 12,
        // Else it could be a number of anything.
        _ if digits.contains(':') => hour,
        _ => return None,
    };
    ((0..24).contains(&hour) && (0..60).contains(&minute)).then_some((hour, minute))
}

pub async fn watch(store: Store, drain: TaskDrain, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(_under_way) = drain.wake() else {
            continue;
        };
        match store.begin_due_retries(now()).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "runs are tried again"),
            Err(err) => tracing::error!(%err, "could not look which runs to try again"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-12-25 12:00 UTC);

    fn claude(error: &str) -> Option<Ended> {
        ended("claude_local", error, "", NOW)
    }

    #[test]
    fn what_passes_is_told_from_what_does_not() {
        let busy = Some(Ended::Busy("claude_transient_upstream"));
        for said in [
            "Claude run failed: subtype=success: API Error: 529 Overloaded",
            "Claude run failed: Rate limited, try again later",
            "Service Unavailable",
        ] {
            assert_eq!(claude(said), busy, "{said}");
        }
        assert_eq!(
            claude("Claude run failed: subtype=error_max_turns: turn limit hit"),
            Some(Ended::OutOfTurns)
        );
        for said in [
            "Claude run failed: Unauthorized",
            "Not logged in · Please run /login (429)",
            "exit status 1",
            "",
        ] {
            assert_eq!(claude(said), None, "{said}");
        }
        assert_eq!(ended("process", "rate limit", "", NOW), None);
        let codex = |said: &str| ended("codex_local", said, "", NOW);
        let demand = "We\u{2019}re currently experiencing high demand";
        assert_eq!(codex(demand), Some(Ended::Busy("codex_transient_upstream")));
        assert_eq!(codex("429 too many requests"), None);
        assert_eq!(codex("Model is at capacity"), Some(Ended::UsedUp(None)));
    }

    #[test]
    fn an_account_says_when_it_is_free_again() {
        let free = |said: &str| match claude(said) {
            Some(Ended::UsedUp(free)) => free,
            other => panic!("{said}: {other:?}"),
        };
        for (said, at) in [
            (
                "You\u{2019}ve hit your limit \u{b7} resets 3pm (UTC)",
                datetime!(2026-12-25 15:00 UTC),
            ),
            (
                "You've hit your Opus limit. Resets 9:30am (America/New_York)",
                datetime!(2026-12-25 14:30 UTC),
            ),
            (
                "Claude usage limit reached, resets at 11 a.m. (UTC)",
                datetime!(2026-12-26 11:00 UTC),
            ),
            (
                "Weekly limit reached, resets Jan 2, 6pm (UTC)",
                datetime!(2027-01-02 18:00 UTC),
            ),
        ] {
            assert_eq!(free(said), Some(at), "{said}");
        }
        for said in [
            "Usage limit reached",
            "Usage limit reached, resets soon",
            "Usage limit reached, resets 3 (UTC)",
            "Usage limit reached, resets 3pm (Nowhere/City)",
        ] {
            assert_eq!(free(said), None, "{said}");
        }
        // It ended a few seconds after that.
        assert_eq!(
            free("Usage limit reached, resets 11:59am (UTC)"),
            Some(datetime!(2026-12-25 11:59 UTC))
        );
    }

    #[test]
    fn a_time_without_a_zone_is_by_the_clock_of_the_machine() {
        let said = "You've hit your usage limit. Try again at 4:30 PM.";
        let free = |zone| ended_here("codex_local", said, "", (NOW, zone));
        assert_eq!(
            free(|| named("america/new_york")),
            Some(Ended::UsedUp(Some(datetime!(2026-12-25 21:30 UTC))))
        );
        assert_eq!(free(|| None), Some(Ended::UsedUp(None)));
    }
}
