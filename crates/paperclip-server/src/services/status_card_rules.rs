//! When a status card is written again, and from what (W4-16, plan
//! `docs/plans/parity/w4-16-status-cards.md`). Mirrors TS
//! `services/status-card-update-engine.ts`. Nothing here reads the database.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime, Time};
use uuid::Uuid;

use super::routines::{local, time_zone};

/// The tasks named in a text that a card watches along with those it finds.
pub const MOST_MENTIONED: usize = 200;

const DAILY_TOKENS: i64 = 100_000;
const UPDATES_PER_HOUR: usize = 6;
const DEBOUNCE_SECONDS: i64 = 60;
const INTERVAL_MINUTES: i64 = 15;
/// With more than this, patching the last text is no use.
const MOST_PATCHED: usize = 10;
/// The texts that may be patched before one is written anew.
const MOST_PATCHES: usize = 9;
/// How far ahead the next opening of the active hours is looked for.
const LOOK_AHEAD_MINUTES: i64 = 48 * 60;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Manual,
    Interval,
    Reactive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Triggers {
    pub status_transitions: bool,
    pub membership_changes: bool,
    pub human_comments: bool,
    pub assignee_changes: bool,
    pub any_update: bool,
}

impl Default for Triggers {
    fn default() -> Self {
        Self {
            status_transitions: true,
            membership_changes: true,
            human_comments: true,
            assignee_changes: true,
            any_update: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveHours {
    /// Both as `HH:MM`, there.
    pub start: String,
    pub end: String,
    pub timezone: String,
}

/// When a card may be written again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Policy {
    pub mode: Mode,
    pub interval_minutes: Option<i64>,
    pub debounce_seconds: Option<i64>,
    pub max_updates_per_hour: Option<i64>,
    pub triggers: Triggers,
    pub active_hours: Option<ActiveHours>,
    pub daily_token_cap: Option<i64>,
}

fn minute_of_day(said: &str) -> Option<u16> {
    let (hour, minute) = said.split_once(':')?;
    let two = |part: &str| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_digit());
    if !two(hour) || !two(minute) {
        return None;
    }
    let time = Time::from_hms(hour.parse().ok()?, minute.parse().ok()?, 0).ok()?;
    Some(u16::from(time.hour()) * 60 + u16::from(time.minute()))
}

impl Policy {
    /// What is wrong with it.
    pub fn check(&self) -> Result<(), String> {
        // An hour count that fits no date is as good as none.
        let most = i64::from(i32::MAX);
        for (name, value) in [
            ("intervalMinutes", self.interval_minutes),
            ("debounceSeconds", self.debounce_seconds),
            ("maxUpdatesPerHour", self.max_updates_per_hour),
            ("dailyTokenCap", self.daily_token_cap),
        ] {
            if value.is_some_and(|value| value < 1 || value > most) {
                return Err(format!("{name} must be a positive number"));
            }
        }
        if self.mode == Mode::Interval && self.interval_minutes.is_none() {
            return Err("intervalMinutes is required for interval mode".to_owned());
        }
        if self.mode == Mode::Reactive && self.debounce_seconds.is_none() {
            return Err("debounceSeconds is required for reactive mode".to_owned());
        }
        let Some(hours) = &self.active_hours else {
            return Ok(());
        };
        if minute_of_day(&hours.start).is_none() || minute_of_day(&hours.end).is_none() {
            return Err("activeHours must have a start and an end as HH:MM".to_owned());
        }
        if time_zone(hours.timezone.trim()).is_none() {
            return Err("Invalid timezone identifier".to_owned());
        }
        Ok(())
    }

    fn is_open_at(&self, at: OffsetDateTime) -> bool {
        let Some(hours) = &self.active_hours else {
            return true;
        };
        let (Some(start), Some(end)) = (minute_of_day(&hours.start), minute_of_day(&hours.end))
        else {
            return false;
        };
        let there = time_zone(hours.timezone.trim()).and_then(|zone| local(&zone, at));
        let Some(there) = there else { return false };
        let minute = u16::from(there.hour()) * 60 + u16::from(there.minute());
        if start <= end {
            minute >= start && minute < end
        } else {
            minute >= start || minute < end
        }
    }

    /// When it is due by the clock alone.
    pub fn next_interval(&self, at: OffsetDateTime) -> Option<OffsetDateTime> {
        if self.mode != Mode::Interval {
            return None;
        }
        let minutes = self.interval_minutes.unwrap_or(INTERVAL_MINUTES);
        at.checked_add(Duration::minutes(minutes))
    }

    fn daily_tokens(&self) -> i64 {
        self.daily_token_cap.unwrap_or(DAILY_TOKENS)
    }

    fn per_hour(&self) -> usize {
        let most = self.max_updates_per_hour.map(usize::try_from);
        most.and_then(Result::ok).unwrap_or(UPDATES_PER_HOUR)
    }

    fn debounce(&self) -> Duration {
        Duration::seconds(self.debounce_seconds.unwrap_or(DEBOUNCE_SECONDS))
    }

    /// Whether a card with changes is written again now. Nobody asked for
    /// it.
    pub fn decide(&self, spent: &Spent, at: OffsetDateTime) -> Decision {
        if spent.tokens_today >= self.daily_tokens() {
            return Decision::PauseBudget;
        }
        if !self.is_open_at(at) {
            return Decision::PauseHours;
        }
        match self.mode {
            Mode::Manual => Decision::Wait,
            Mode::Interval => Decision::Run,
            Mode::Reactive => {
                let hour_ago = at - Duration::hours(1);
                let recent = spent.finished.iter().filter(|time| **time >= hour_ago);
                let settled = spent.changed_at.checked_add(self.debounce());
                if recent.count() >= self.per_hour() || settled.is_none_or(|due| due > at) {
                    Decision::Wait
                } else {
                    Decision::Run
                }
            }
        }
    }

    /// When a card that has to wait may be written. None when never, or not
    /// within two days.
    pub fn next_opening(&self, spent: &Spent, now: OffsetDateTime) -> Option<OffsetDateTime> {
        if self.mode == Mode::Manual {
            return None;
        }
        let mut at = now;
        if spent.tokens_today >= self.daily_tokens() {
            at = at.max(now.date().next_day()?.midnight().assume_utc());
        }
        if self.mode == Mode::Reactive {
            at = at.max(spent.changed_at.checked_add(self.debounce())?);
            let mut recent: Vec<_> = spent.finished.clone();
            recent.retain(|time| *time > at - Duration::hours(1));
            recent.sort_unstable();
            if let Some(first) = recent.len().checked_sub(self.per_hour()) {
                let gone = recent[first] + Duration::hours(1) + Duration::milliseconds(1);
                at = at.max(gone);
            }
        }
        if self.is_open_at(at) {
            return Some(at);
        }
        if let Some(hours) = &self.active_hours
            && hours.start == hours.end
        {
            return None;
        }
        // By the minute, as the clock of a place can jump.
        let minute = at.replace_second(0).ok()?.replace_nanosecond(0).ok()?;
        (1..=LOOK_AHEAD_MINUTES)
            .map(|ahead| minute + Duration::minutes(ahead))
            .find(|time| self.is_open_at(*time))
    }
}

/// What a card used up, and when its changes were first seen.
#[derive(Debug, Clone)]
pub struct Spent {
    pub tokens_today: i64,
    /// When the texts of the last hour were asked for that are written.
    pub finished: Vec<OffsetDateTime>,
    pub changed_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Run,
    Wait,
    PauseBudget,
    PauseHours,
}

/// A task as a card last saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Seen {
    pub status: String,
    pub updated_at: String,
    pub latest_human_comment_at: Option<String>,
    pub identifier: Option<String>,
    pub title: String,
    pub assignee_agent_id: Option<String>,
    pub assignee_user_id: Option<String>,
}

pub type Fingerprint = BTreeMap<Uuid, Seen>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    New,
    Removed,
    Status,
    Assignee,
    HumanComment,
    Updated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub issue_id: Uuid,
    pub identifier: String,
    /// Told to the writer, and not kept in the history.
    #[serde(default, skip_serializing)]
    pub title: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub change_kind: ChangeKind,
}

/// What is different between two looks at the same tasks.
pub fn changes(before: &Fingerprint, after: &Fingerprint) -> Vec<Change> {
    let mut all = Vec::new();
    let change =
        |id: &Uuid, seen: &Seen, kind, from: Option<&String>, to: Option<&String>| Change {
            issue_id: *id,
            identifier: seen.identifier.clone().unwrap_or_else(|| id.to_string()),
            title: seen.title.clone(),
            from: from.cloned(),
            to: to.cloned(),
            change_kind: kind,
        };
    for (id, next) in after {
        let Some(prior) = before.get(id) else {
            all.push(change(id, next, ChangeKind::New, None, Some(&next.status)));
            continue;
        };
        let known = all.len();
        let (from, to) = (Some(&prior.status), Some(&next.status));
        if from != to {
            all.push(change(id, next, ChangeKind::Status, from, to));
        }
        if (&prior.assignee_agent_id, &prior.assignee_user_id)
            != (&next.assignee_agent_id, &next.assignee_user_id)
        {
            all.push(change(id, next, ChangeKind::Assignee, None, None));
        }
        let said = next.latest_human_comment_at.as_ref();
        let earlier = prior.latest_human_comment_at.as_ref();
        if said.is_some() && said != earlier {
            all.push(change(id, next, ChangeKind::HumanComment, earlier, said));
        }
        if all.len() == known && prior.updated_at != next.updated_at {
            all.push(change(id, next, ChangeKind::Updated, from, to));
        }
    }
    for (id, prior) in before {
        if !after.contains_key(id) {
            let from = Some(&prior.status);
            all.push(change(id, prior, ChangeKind::Removed, from, None));
        }
    }
    all
}

impl Triggers {
    /// Whether a card is written again for this.
    pub fn count(&self, kind: ChangeKind) -> bool {
        self.any_update
            || match kind {
                ChangeKind::New | ChangeKind::Removed => self.membership_changes,
                ChangeKind::Assignee => self.assignee_changes,
                ChangeKind::HumanComment => self.human_comments,
                ChangeKind::Status => self.status_transitions,
                ChangeKind::Updated => false,
            }
    }
}

/// Tells one set of changes from another.
pub fn changes_hash(changes: &[Change]) -> String {
    let mut stable: Vec<String> = changes
        .iter()
        .map(|change| {
            let kind = json!(change.change_kind);
            json!([change.issue_id, kind, change.from, change.to]).to_string()
        })
        .collect();
    stable.sort_unstable();
    let mut hash = Sha256::new();
    for one in stable {
        hash.update(one);
        hash.update("\n");
    }
    format!("{:x}", hash.finalize())
}

/// What the next text of a card is decided by.
#[derive(Debug, Clone, Default)]
pub struct Before {
    pub asked_full: bool,
    pub has_text: bool,
    pub changes: usize,
    /// Written with the searches that the card has now.
    pub same_queries: bool,
    /// The texts patched since one was written anew.
    pub patches: usize,
    /// The prompt or the agent changed, or the card was archived.
    pub started_over: bool,
}

impl Before {
    /// Whether all of the text is written, and not only what changed in it.
    pub fn writes_full(&self) -> bool {
        self.asked_full
            || !self.has_text
            || self.changes > MOST_PATCHED
            || !self.same_queries
            || self.patches >= MOST_PATCHES
            || self.started_over
    }
}

/// The tasks that a text names, by identifier or by a link with an id. They
/// may not be there.
pub fn mentions(markdown: &str) -> (BTreeSet<String>, BTreeSet<Uuid>) {
    let mut names = BTreeSet::new();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    for (dash, _) in markdown.match_indices('-') {
        let (before, after) = (&markdown[..dash], &markdown[dash + 1..]);
        let from = before.rfind(|c| !word(c)).map_or(0, |at| {
            at + before[at..].chars().next().map_or(1, char::len_utf8)
        });
        let prefix = &before[from..];
        let digits: String = after.chars().take_while(|c| word(*c)).collect();
        let named = prefix.len() <= 10
            && prefix.starts_with(|c: char| c.is_ascii_uppercase())
            && prefix
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        let counted = (1..=7).contains(&digits.len()) && digits.bytes().all(|c| c.is_ascii_digit());
        if named && counted {
            names.insert(format!("{prefix}-{digits}"));
        }
    }
    let linked = markdown.match_indices("/issues/").filter_map(|(at, link)| {
        let rest = &markdown[at + link.len()..];
        let id = rest.get(..36)?;
        let ends = !rest[36..].starts_with(word);
        ends.then(|| Uuid::try_parse(id).ok()).flatten()
    });
    (names, linked.collect())
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    fn seen(status: &str, updated_at: &str) -> Seen {
        Seen {
            status: status.to_owned(),
            updated_at: updated_at.to_owned(),
            latest_human_comment_at: None,
            identifier: Some("PAP-1".to_owned()),
            title: "A task".to_owned(),
            assignee_agent_id: None,
            assignee_user_id: None,
        }
    }

    fn policy(value: serde_json::Value) -> Policy {
        serde_json::from_value(value).unwrap()
    }

    fn spent(changed_at: OffsetDateTime) -> Spent {
        Spent {
            tokens_today: 0,
            finished: Vec::new(),
            changed_at,
        }
    }

    #[test]
    fn a_policy_has_what_its_mode_needs() {
        assert_eq!(policy(json!({})), Policy::default());
        assert!(Policy::default().check().is_ok());
        for (bad, said) in [
            (json!({ "mode": "interval" }), "intervalMinutes"),
            (json!({ "mode": "reactive" }), "debounceSeconds"),
            (json!({ "dailyTokenCap": 0 }), "dailyTokenCap"),
            (
                json!({ "activeHours": { "start": "9:00", "end": "17:00", "timezone": "UTC" } }),
                "HH:MM",
            ),
            (
                json!({ "activeHours": { "start": "09:00", "end": "24:00", "timezone": "UTC" } }),
                "HH:MM",
            ),
            (
                json!({ "activeHours": { "start": "09:00", "end": "17:00", "timezone": "Moon" } }),
                "timezone",
            ),
        ] {
            let why = policy(bad).check().unwrap_err();
            assert!(why.contains(said), "{why}");
        }
        assert!(serde_json::from_value::<Policy>(json!({ "mode": "often" })).is_err());
    }

    #[test]
    fn each_kind_of_change_is_seen_once() {
        let ids: Vec<Uuid> = (1..=6).map(Uuid::from_u128).collect();
        let was = |status| seen(status, "2026-12-25T10:00:00.000Z");
        let mut before = Fingerprint::new();
        for id in &ids[..5] {
            before.insert(*id, was("todo"));
        }
        let mut after = before.clone();
        after.insert(ids[0], seen("done", "2026-12-25T11:00:00.000Z"));
        after.get_mut(&ids[1]).unwrap().assignee_user_id = Some("ann".to_owned());
        let said = Some("2026-12-25T11:00:00.000Z".to_owned());
        after.get_mut(&ids[2]).unwrap().latest_human_comment_at = said;
        after.insert(ids[3], seen("todo", "2026-12-25T11:00:00.000Z"));
        after.remove(&ids[4]);
        after.insert(ids[5], was("todo"));
        let found = changes(&before, &after);
        let kinds: Vec<_> = found.iter().map(|one| one.change_kind).collect();
        use ChangeKind::*;
        assert_eq!(
            kinds,
            [Status, Assignee, HumanComment, Updated, New, Removed]
        );
        let counted =
            |triggers: &Triggers| kinds.iter().filter(|kind| triggers.count(**kind)).count();
        assert_eq!(counted(&Triggers::default()), 5);
        let any = Triggers {
            any_update: true,
            ..Triggers::default()
        };
        assert_eq!(counted(&any), 6);
        assert!(changes(&after, &after).is_empty());

        let mut turned = found.clone();
        turned.reverse();
        assert_eq!(changes_hash(&found), changes_hash(&turned));
        assert_ne!(changes_hash(&found), changes_hash(&found[1..]));
    }

    #[test]
    fn a_card_waits_for_its_limits() {
        let at = datetime!(2026-12-25 12:00 UTC);
        let reactive = policy(json!({
            "mode": "reactive", "debounceSeconds": 60, "maxUpdatesPerHour": 2,
        }));
        let quiet = spent(at - Duration::seconds(60));
        assert_eq!(reactive.decide(&quiet, at), Decision::Run);
        let fresh = spent(at - Duration::seconds(59));
        assert_eq!(reactive.decide(&fresh, at), Decision::Wait);
        assert_eq!(
            reactive.next_opening(&fresh, at),
            Some(at + Duration::seconds(1))
        );
        let mut busy = quiet.clone();
        busy.finished = vec![at - Duration::minutes(50), at - Duration::minutes(10)];
        assert_eq!(reactive.decide(&busy, at), Decision::Wait);
        let free = at + Duration::minutes(10) + Duration::milliseconds(1);
        assert_eq!(reactive.next_opening(&busy, at), Some(free));
        assert_eq!(reactive.decide(&busy, free), Decision::Run);

        let mut dear = quiet;
        dear.tokens_today = DAILY_TOKENS;
        assert_eq!(reactive.decide(&dear, at), Decision::PauseBudget);
        assert_eq!(
            reactive.next_opening(&dear, at),
            Some(datetime!(2026-12-26 0:00 UTC))
        );
        assert_eq!(Policy::default().next_opening(&dear, at), None);
    }

    #[test]
    fn active_hours_are_those_of_the_place() {
        let hours = |start: &str, end: &str| {
            policy(json!({
                "mode": "interval", "intervalMinutes": 5,
                "activeHours": { "start": start, "end": end, "timezone": "Europe/Berlin" },
            }))
        };
        let day = hours("09:00", "17:00");
        let early = datetime!(2026-12-25 7:59:30 UTC);
        assert_eq!(day.decide(&spent(early), early), Decision::PauseHours);
        let opens = datetime!(2026-12-25 8:00 UTC);
        assert_eq!(day.next_opening(&spent(early), early), Some(opens));
        assert_eq!(day.decide(&spent(opens), opens), Decision::Run);
        let night = hours("22:00", "06:00");
        assert!(night.is_open_at(datetime!(2026-12-25 23:00 UTC)));
        assert!(!night.is_open_at(datetime!(2026-12-25 12:00 UTC)));
        let never = hours("09:00", "09:00");
        assert_eq!(never.next_opening(&spent(early), early), None);
        assert_eq!(day.next_interval(early), Some(early + Duration::minutes(5)));
    }

    #[test]
    fn a_text_is_patched_until_it_is_not_worth_it() {
        let ready = Before {
            has_text: true,
            changes: MOST_PATCHED,
            same_queries: true,
            patches: MOST_PATCHES - 1,
            ..Before::default()
        };
        assert!(!ready.writes_full());
        for change in [
            |card: &mut Before| card.asked_full = true,
            |card: &mut Before| card.has_text = false,
            |card: &mut Before| card.changes += 1,
            |card: &mut Before| card.same_queries = false,
            |card: &mut Before| card.patches += 1,
            |card: &mut Before| card.started_over = true,
        ] {
            let mut card = ready.clone();
            change(&mut card);
            assert!(card.writes_full(), "{card:?}");
        }
    }

    #[test]
    fn a_text_names_tasks() {
        let id = Uuid::from_u128(7);
        let text = format!(
            "[PAP-12](/PAP/issues/PAP-12), é PAP-3. pap-4 XPAP_X-5 A-12345678 B2-9x C-1é \
             TOOLONGNAME-1 /issues/{id}) /issues/{id}0 /issues/short"
        );
        let (names, ids) = mentions(&text);
        assert_eq!(
            names,
            BTreeSet::from(["C-1", "PAP-12", "PAP-3"].map(str::to_owned))
        );
        assert_eq!(ids, BTreeSet::from([id]));
    }
}
