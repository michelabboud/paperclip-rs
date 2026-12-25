//! Routines service: fire a routine into an issue + wakeup, advance due
//! schedule triggers, and compute next-fire times.
//!
//! Phase 1 scope, deliberately:
//! - A schedule is read on the clock of its trigger's `timezone`.
//! - The public webhook fire endpoint lives in `routes_routines`
//!   (Phase 8 contract section 9: timestamped HMAC + replay window);
//!   firing itself is `Store::dispatch_routine`.

use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::Duration;

use super::task_drain::TaskDrain;

use jiff::tz::TimeZoneDatabase;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::routine_dispatch::{
    DispatchError, DispatchedRoutine, NO_ACTIVITY, RoutineDispatch, RoutineSource,
};
use paperclip_db::{IssueCreator, Store, StoreError};
use paperclip_domain::now;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

/// Most missed times one tick makes up for, as in TS.
const MAX_CATCH_UP_RUNS: usize = 25;
/// The zone of a trigger saved without one.
const DEFAULT_ZONE: &str = "UTC";

/// A change can be saved a little after the time it carries.
const SETTLE_OVERLAP: time::Duration = time::Duration::minutes(1);

/// Errors returned by the routines service.
#[derive(Debug, thiserror::Error)]
pub enum RoutineError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("invalid routine: {0}")]
    InvalidRoutine(String),
}

/// Idempotency delivery context for webhook fires (Phase 10
/// S8.1): `key` is the derived delivery key stored on the run;
/// `reject_replay` marks timestamped-HMAC deliveries, whose
/// duplicates are rejected instead of joined.
#[derive(Debug, Clone)]
pub struct WebhookDelivery {
    pub idempotency_key: String,
    pub reject_replay: bool,
}

/// Deterministic scoped run id (Phase 10 S8.1): ports upstream
/// `routineScopedRunId` (`routines.ts:546`) shape with a
/// SHA-256-truncated digest pinned (sha1 absent from the tree;
/// zero deps). Ids are opaque internal PKs.
pub fn routine_scoped_run_id(routine_id: Uuid, source: &str, idempotency_key: &str) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(routine_id.simple().to_string().as_bytes());
    let canonical = serde_json::json!(["paperclip.routine-run.v1", source, idempotency_key]);
    hasher.update(canonical.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Canonical UTC text form shared with `paperclip-db` (`fmt_time`):
/// fixed millisecond width, trailing `Z`, so lexical order equals
/// chronological order for the due-trigger scan.
fn fmt_utc(value: OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

// ---------------------------------------------------------------------
// Next-fire computation (dependency-free 5-field cron matcher)
// ---------------------------------------------------------------------

struct ParsedCron {
    minute: BTreeSet<u32>,
    hour: BTreeSet<u32>,
    dom: BTreeSet<u32>,
    month: BTreeSet<u32>,
    dow: BTreeSet<u32>,
}

/// Map a raw day-of-week value to upstream numbering (Sun=0); the
/// accepted alias 7 folds onto 0.
fn normalize_dow(value: u32) -> u32 {
    if value == 7 { 0 } else { value }
}

/// Parse one upstream field (`*`, `N`, `N-M`, `N/S`, `*/S`, `N-M/S`,
/// comma lists of those). Returns `None` on any malformed element,
/// out-of-range value, zero step, or reversed range.
///
/// `max` is the inclusive validation bound; for day-of-week that is 7
/// (Sunday alias), while step expansion caps at 6 so `1/2` stays
/// Mon/Wed/Fri instead of gaining Sunday via 7.
fn parse_field(text: &str, min: u32, max: u32, is_dow: bool) -> Option<BTreeSet<u32>> {
    if text.is_empty() {
        return None;
    }
    let expand_max = if is_dow { 6 } else { max };
    let mut values = BTreeSet::new();
    for element in text.split(',') {
        if element.is_empty()
            || element
                .chars()
                .any(|ch| ch.is_alphabetic() || ch == '?' || ch == '#')
        {
            return None;
        }
        let (base, step) = match element.split_once('/') {
            Some((base, step_text)) => {
                if step_text.contains('/') {
                    return None;
                }
                let step: u32 = step_text.parse().ok()?;
                if step == 0 {
                    return None;
                }
                (base, step)
            }
            None => (element, 1),
        };
        if base.is_empty() {
            return None;
        }
        let (lo, hi) = if base == "*" {
            (min, expand_max)
        } else if let Some((start, end)) = base.split_once('-') {
            if end.contains('-') {
                return None;
            }
            let lo: u32 = start.parse().ok()?;
            let hi: u32 = end.parse().ok()?;
            if lo < min || hi > max || lo > hi {
                return None;
            }
            (lo, hi)
        } else if base.contains('*') {
            return None;
        } else {
            let value: u32 = base.parse().ok()?;
            if value < min || value > max {
                return None;
            }
            // `N/S` steps from N to the field maximum; bare `N` is exact.
            let hi = if element.contains('/') {
                expand_max
            } else {
                value
            };
            (value, hi)
        };
        let mut current = lo;
        while current <= hi {
            values.insert(if is_dow {
                normalize_dow(current)
            } else {
                current
            });
            current = current.checked_add(step)?;
        }
    }
    Some(values)
}

/// Far above any real expression; each one is read on every tick.
const MAX_CRON_LENGTH: usize = 200;

fn parse_cron(expression: &str) -> Option<ParsedCron> {
    if expression.len() > MAX_CRON_LENGTH {
        return None;
    }
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    Some(ParsedCron {
        minute: parse_field(fields[0], 0, 59, false)?,
        hour: parse_field(fields[1], 0, 23, false)?,
        dom: parse_field(fields[2], 1, 31, false)?,
        month: parse_field(fields[3], 1, 12, false)?,
        dow: parse_field(fields[4], 0, 7, true)?,
    })
}

/// Both the day of the month and that of the week have to match, as in TS. Other
/// programs take a day when one of them does.
fn day_matches(cron: &ParsedCron, candidate: OffsetDateTime) -> bool {
    // `time` numbers Sunday as 1; upstream cron numbers it 0.
    let weekday = u32::from(candidate.weekday().number_from_sunday() - 1);
    cron.dom.contains(&u32::from(candidate.day())) && cron.dow.contains(&weekday)
}

/// The data of an IANA time zone: the system's own, else the copy built in.
pub(crate) fn time_zone(name: &str) -> Option<jiff::tz::TimeZone> {
    static BUILT_IN: LazyLock<TimeZoneDatabase> = LazyLock::new(TimeZoneDatabase::bundled);
    // Placeholders for a clock that was never set, not places.
    if ["Etc/Unknown", "Factory"]
        .iter()
        .any(|none| name.eq_ignore_ascii_case(none))
    {
        return None;
    }
    // Some systems leave out older names that browsers still send, such as
    // `Asia/Calcutta`.
    let found = jiff::tz::TimeZone::get(name).or_else(|_| BUILT_IN.get(name));
    found.ok()
}

pub fn is_time_zone(name: &str) -> bool {
    time_zone(name).is_some()
}

/// The clock on the wall in this zone at this moment.
pub(crate) fn local(zone: &jiff::tz::TimeZone, at: OffsetDateTime) -> Option<OffsetDateTime> {
    let moment = jiff::Timestamp::from_second(at.unix_timestamp()).ok()?;
    let offset = zone.to_offset(moment).seconds();
    Some(at.to_offset(time::UtcOffset::from_whole_seconds(offset).ok()?))
}

/// First fire time strictly after `after` for a 5-field upstream cron
/// expression (`minute hour dom month dow`, Sun=0, 7 also Sunday), read on
/// the clock of `timezone`. As in TS, a time that a clock change skips does
/// not fire that day, and one that it repeats fires twice. Returns `None`
/// for an unknown zone, malformed expressions, out-of-range values, and
/// expressions with no fire time inside a four-year horizon (long enough
/// to always cover a Feb 29).
pub fn next_fire_after(
    cron5: &str,
    timezone: &str,
    after: OffsetDateTime,
) -> Option<OffsetDateTime> {
    /// Clocks change by whole quarters, and by less than this at once.
    const QUARTER: i64 = 15;
    const LONGEST_CHANGE: i64 = 180;
    let cron = parse_cron(cron5)?;
    let zone = time_zone(timezone)?;
    let start = after.to_offset(time::UtcOffset::UTC);
    // Strictly after `after`, on a minute boundary (seconds = 0).
    let mut candidate =
        start.replace_second(0).ok()?.replace_nanosecond(0).ok()? + time::Duration::minutes(1);
    let limit = start + time::Duration::days(366 * 4 + 1);
    while candidate <= limit {
        let wall = local(&zone, candidate)?;
        let (hour, minute) = (i64::from(wall.hour()), i64::from(wall.minute()));
        let quarter = QUARTER - minute % QUARTER;
        let step =
            if !cron.month.contains(&(wall.month() as u8 as u32)) || !day_matches(&cron, wall) {
                let left = 24 * 60 - hour * 60 - minute;
                if left > LONGEST_CHANGE {
                    left - LONGEST_CHANGE
                } else {
                    quarter
                }
            } else if !cron.hour.contains(&u32::from(wall.hour())) {
                quarter
            } else if !cron.minute.contains(&u32::from(wall.minute())) {
                1
            } else {
                return Some(candidate);
            };
        candidate += time::Duration::minutes(step);
    }
    None
}

/// How often a due schedule fires, and when it is next due (TS
/// `tickScheduledTriggers`). Missed times are only made up when the routine
/// asks for it, up to a cap, and not for one that fires more than hourly.
fn due_times(
    cron: &str,
    timezone: &str,
    due: OffsetDateTime,
    now: OffsetDateTime,
    catch_up: bool,
) -> Option<(usize, OffsetDateTime)> {
    let next = next_fire_after(cron, timezone, now)?;
    if !catch_up || more_than_hourly(cron, timezone, now) {
        return Some((1, next));
    }
    let (mut times, mut at) = (0, due);
    while at <= now && times < MAX_CATCH_UP_RUNS {
        times += 1;
        at = next_fire_after(cron, timezone, at)?;
    }
    Some((times, at))
}

/// More than 24 times in the day after its next one.
fn more_than_hourly(cron: &str, timezone: &str, after: OffsetDateTime) -> bool {
    let Some(first) = next_fire_after(cron, timezone, after) else {
        return false;
    };
    let mut at = first;
    for _ in 0..24 {
        match next_fire_after(cron, timezone, at) {
            Some(next) if next < first + time::Duration::days(1) => at = next,
            _ => return false,
        }
    }
    true
}

/// Validate a 5-field cron expression for trigger creation: it must
/// translate via [`crate::services::cron::translate`] and have a
/// next fire time inside the [`next_fire_after`] horizon.
pub fn validate_cron(expr: &str) -> Result<(), RoutineError> {
    crate::services::cron::translate(expr).map_err(|e| {
        RoutineError::InvalidRoutine(format!("invalid cron expression {expr:?}: {e}"))
    })?;
    if next_fire_after(expr, DEFAULT_ZONE, now()).is_none() {
        return Err(RoutineError::InvalidRoutine(format!(
            "cron expression {expr:?} has no fire time within the search horizon"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Firing
// ---------------------------------------------------------------------

fn routine_uuid(routine: &Value, field: &str) -> Result<Uuid, RoutineError> {
    routine
        .get(field)
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| RoutineError::InvalidRoutine(format!("missing or invalid {field}")))
}

fn by_itself(
    (company_id, routine_id, trigger_id): (Uuid, Uuid, Uuid),
    source: RoutineSource,
    by: &IssueCreator,
) -> RoutineDispatch<'_> {
    RoutineDispatch {
        company_id,
        routine_id,
        trigger_id: Some(trigger_id),
        source,
        payload: None,
        variables: None,
        assignee_agent_id: None,
        project_id: None,
        scope: &ReadScope::System,
        idempotency_key: None,
        reject_replay: false,
        by,
        from_run: None,
        note: None,
    }
}

/// Skip a schedule that waits for something to happen, when nothing has.
async fn skipped_as_quiet(
    store: &Store,
    which: (Uuid, Uuid, Uuid),
    until: OffsetDateTime,
) -> Result<bool, DispatchError> {
    let (company_id, routine_id, trigger_id) = which;
    let quiet = store.routine_quiet_since(company_id, routine_id, until);
    let Some(since) = quiet.await? else {
        return Ok(false);
    };
    let source = RoutineSource::Schedule;
    let gate = json!({ "verdict": "quiet", "windowStart": since, "matchedActivityId": null });
    let known = json!({ "activityGate": gate });
    let by = IssueCreator::default();
    let request = RoutineDispatch {
        payload: Some(&known),
        ..by_itself(which, source, &by)
    };
    let run = store.skip_routine(&request, NO_ACTIVITY).await?;
    let details = json!({
        "routineId": routine_id,
        "triggerId": trigger_id,
        "source": source.as_str(),
        "status": "skipped",
        "reason": NO_ACTIVITY,
        "activityGate": gate,
    });
    file_run(
        store,
        company_id,
        source,
        "routine.run_skipped",
        run,
        &details,
    )
    .await;
    Ok(true)
}

/// Fire a routine nobody started by hand, and file that it fired.
pub async fn fire_by_itself(
    store: &Store,
    (company_id, routine_id, trigger_id): (Uuid, Uuid, Uuid),
    source: RoutineSource,
    payload: Option<&Value>,
    delivery: Option<&WebhookDelivery>,
    note: Option<&str>,
) -> Result<DispatchedRoutine, DispatchError> {
    let by = IssueCreator::default();
    let fired = store
        .dispatch_routine(&RoutineDispatch {
            payload,
            idempotency_key: delivery.map(|delivery| delivery.idempotency_key.as_str()),
            reject_replay: delivery.is_some_and(|delivery| delivery.reject_replay),
            note,
            ..by_itself((company_id, routine_id, trigger_id), source, &by)
        })
        .await?;
    if fired.repeated {
        return Ok(fired);
    }
    let details = json!({
        "routineId": routine_id,
        "triggerId": trigger_id,
        "source": source.as_str(),
        "status": fired.status,
    });
    let action = "routine.run_triggered";
    file_run(store, company_id, source, action, fired.run_id, &details).await;
    Ok(fired)
}

/// It has happened: a feed that cannot be written changes nothing.
async fn file_run(
    store: &Store,
    company_id: Uuid,
    source: RoutineSource,
    action: &str,
    run_id: Uuid,
    details: &Value,
) {
    let actor = match source {
        RoutineSource::Webhook => "routine-webhook",
        _ => "routine-scheduler",
    };
    let run = run_id.to_string();
    let filed = store.log_activity(
        company_id,
        "system",
        actor,
        action,
        "routine_run",
        &run,
        None,
        None,
        details,
    );
    if let Err(err) = filed.await {
        tracing::warn!(%run, error = %err, "routine run could not be filed");
    }
}

/// Advance every due schedule trigger once and fire its routine.
/// Returns how many routines fired successfully.
///
/// Delivery is **at-most-once**: the trigger is advanced first via a
/// compare-and-swap on its current `next_run_at` (result `firing`,
/// or a terminal `skipped_inactive` / `invalid_cron_disabled`), and
/// only the tick that wins the CAS fires the routine. A crash or
/// fire error after the CAS loses that one fire rather than risking
/// a duplicate; a fire error overwrites the result with
/// `error: ...` but keeps the advanced next time, so one bad routine
/// cannot wedge the schedule.
///
/// - Non-`active` routines are not fired; their trigger still
///   advances, recorded as `skipped_inactive`.
/// - A cron expression with no next fire time disables its trigger
///   and is recorded as `invalid_cron_disabled` with no next time,
///   so a trigger is never left with a NULL `next_run_at` and an
///   `ok` result.
/// - If the CAS loses (another tick advanced the trigger first),
///   this tick does not fire.
pub async fn tick_once(store: &Store) -> Result<usize, RoutineError> {
    let current = now();
    let due = store.due_schedule_triggers(&fmt_utc(current)).await?;
    let mut fired = 0_usize;
    for trigger in &due {
        let (Some(trigger_id), Some(routine_id)) = (
            trigger
                .get("id")
                .and_then(Value::as_str)
                .and_then(|t| Uuid::parse_str(t).ok()),
            trigger
                .get("routineId")
                .and_then(Value::as_str)
                .and_then(|t| Uuid::parse_str(t).ok()),
        ) else {
            tracing::error!(
                trigger = %trigger,
                "routine trigger with unparseable ids skipped"
            );
            continue;
        };
        let Some(expected_next_run_at) = trigger
            .get("nextRunAt")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            tracing::error!(
                trigger_id = %trigger_id,
                routine_id = %routine_id,
                "due trigger without nextRunAt skipped"
            );
            continue;
        };
        let cron_expression = trigger
            .get("cronExpression")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let timezone = trigger["timezone"].as_str().unwrap_or(DEFAULT_ZONE);
        let (routine, load_error) = match store.get_routine(routine_id).await {
            Ok(routine) => (Some(routine), None),
            Err(e) => {
                tracing::error!(
                    routine_id = %routine_id,
                    trigger_id = %trigger_id,
                    error = %e,
                    "routine load failed"
                );
                (
                    None,
                    Some("error: the routine could not be read".to_owned()),
                )
            }
        };
        let is_active = routine
            .as_ref()
            .is_some_and(|routine| routine.get("status").and_then(Value::as_str) == Some("active"));
        let inactive = routine.is_some() && !is_active;
        let catch_up = is_active
            && routine
                .as_ref()
                .is_some_and(|routine| routine["catchUpPolicy"] == "enqueue_missed_with_cap");
        let due_at = OffsetDateTime::parse(
            &expected_next_run_at,
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap_or(current);
        let plan = cron_expression
            .as_deref()
            .and_then(|expr| due_times(expr, timezone, due_at, current, catch_up));
        let next = plan.map(|(_, next)| next);
        // Also while the routine is paused: without a next time it would
        // never come due again, and still say it is on.
        let invalid_cron = next.is_none() && routine.is_some();
        let initial_result = if invalid_cron {
            "invalid_cron_disabled"
        } else if inactive {
            "skipped_inactive"
        } else {
            "firing"
        };

        // Advance-first CAS: only the winning tick may fire.
        let advanced = match store
            .mark_trigger_fired_cas(trigger_id, &expected_next_run_at, next, initial_result)
            .await
        {
            Ok(true) => true,
            Ok(false) => {
                tracing::warn!(
                    trigger_id = %trigger_id,
                    routine_id = %routine_id,
                    "trigger advanced concurrently, skipping fire"
                );
                false
            }
            Err(e) => {
                tracing::error!(
                    trigger_id = %trigger_id,
                    routine_id = %routine_id,
                    error = %e,
                    "failed to advance routine trigger"
                );
                false
            }
        };
        if !advanced {
            continue;
        }

        if invalid_cron {
            tracing::error!(
                trigger_id = %trigger_id,
                routine_id = %routine_id,
                cron_expression = ?cron_expression,
                "invalid cron expression; disabling trigger"
            );
            if let Err(e) = store
                .turn_off_routine_trigger(trigger_id, &paperclip_db::IssueCreator::default())
                .await
            {
                tracing::error!(
                    trigger_id = %trigger_id,
                    error = %e,
                    "failed to disable trigger with invalid cron"
                );
            }
            continue;
        }

        if inactive {
            continue;
        }

        if let Some(result) = load_error {
            if let Err(e) = store.set_trigger_result(trigger_id, &result).await {
                tracing::error!(
                    trigger_id = %trigger_id,
                    error = %e,
                    "failed to record routine trigger load error"
                );
            }
            continue;
        }

        let Some(routine) = routine else {
            continue;
        };
        let company_id = match routine_uuid(&routine, "companyId") {
            Ok(company_id) => company_id,
            Err(e) => {
                tracing::error!(routine_id = %routine_id, error = %e, "routine skipped");
                continue;
            }
        };
        let which = (company_id, routine_id, trigger_id);
        if routine["activityGatePolicy"] == "require_external_activity" {
            match skipped_as_quiet(store, which, current).await {
                Ok(false) => {}
                Ok(true) => continue,
                Err(e) => {
                    tracing::error!(%routine_id, %trigger_id, error = %e, "routine gate failed");
                    let result = format!("error: {}", e.told());
                    if let Err(e) = store.set_trigger_result(trigger_id, &result).await {
                        tracing::error!(%trigger_id, error = %e, "trigger error not recorded");
                    }
                    continue;
                }
            }
        }
        for _ in 0..plan.map_or(0, |(times, _)| times) {
            let Err(e) =
                fire_by_itself(store, which, RoutineSource::Schedule, None, None, None).await
            else {
                fired += 1;
                continue;
            };
            tracing::error!(
                routine_id = %routine_id,
                trigger_id = %trigger_id,
                error = %e,
                "routine fire failed"
            );
            let result = format!("error: {}", e.told());
            if let Err(e) = store.set_trigger_result(trigger_id, &result).await {
                tracing::error!(
                    trigger_id = %trigger_id,
                    error = %e,
                    "failed to record routine trigger error"
                );
            }
            // The next one would fail alike.
            break;
        }
    }
    Ok(fired)
}

/// Spawn the schedule ticker: `tick_once` every `interval` (minimum
/// 1ms), logging failures instead of stopping.
pub fn spawn_ticker(
    store: Store,
    drain: TaskDrain,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    let interval = interval.max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        let (mut settled, mut settled_all) = (None, None);
        loop {
            ticker.tick().await;
            // All of them at first and once an hour, else what changed.
            let started = now();
            let all = settled_all.is_none_or(|at| started - at >= time::Duration::hours(1));
            let since = settled.filter(|_| !all).map(|at| at - SETTLE_OVERLAP);
            match store.settle_routine_runs(since).await {
                Ok(_) => {
                    settled = Some(started);
                    if all {
                        settled_all = Some(started);
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "routine runs could not be brought in line");
                }
            }
            let Some(_under_way) = drain.planned() else {
                continue;
            };
            if let Err(e) = tick_once(&store).await {
                tracing::error!(error = %e, "routine ticker pass failed");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use time::format_description::well_known::Rfc3339;

    fn dt(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &Rfc3339).expect("test timestamp")
    }

    fn next(cron: &str, after: &str) -> Option<OffsetDateTime> {
        next_fire_after(cron, "UTC", dt(after))
    }

    #[test]
    fn scoped_run_id_is_deterministic_and_version_pinned() {
        let routine = Uuid::parse_str("11111111-2222-4333-8444-555555555555").expect("uuid");
        let first = routine_scoped_run_id(routine, "webhook", "key-1");
        assert_eq!(first, routine_scoped_run_id(routine, "webhook", "key-1"));
        assert_ne!(first, routine_scoped_run_id(routine, "webhook", "key-2"));
        assert_ne!(first, routine_scoped_run_id(routine, "schedule", "key-1"));
        // Version-5 / variant nibbles pinned (upstream shape).
        let text = first.to_string();
        assert_eq!(&text[14..15], "5", "{text}");
        assert!(matches!(&text[19..20], "8" | "9" | "a" | "b"), "{text}");
    }

    #[test]
    fn daily_at_nine() {
        assert_eq!(
            next("0 9 * * *", "2026-01-15T08:30:00Z"),
            Some(dt("2026-01-15T09:00:00Z"))
        );
        // Strictly after: an exact hit rolls to the next day.
        assert_eq!(
            next("0 9 * * *", "2026-01-15T09:00:00Z"),
            Some(dt("2026-01-16T09:00:00Z"))
        );
        // Sub-minute `after` truncates up to the next boundary.
        assert_eq!(
            next("0 9 * * *", "2026-01-15T08:59:45Z"),
            Some(dt("2026-01-15T09:00:00Z"))
        );
    }

    #[test]
    fn weekday_mon_fri_skips_weekend() {
        // 2026-01-16 is a Friday; its 09:00 slot has passed by 10:00.
        assert_eq!(
            next("0 9 * * 1-5", "2026-01-16T10:00:00Z"),
            Some(dt("2026-01-19T09:00:00Z"))
        );
        assert_eq!(
            next("0 9 * * 1-5", "2026-01-14T08:00:00Z"),
            Some(dt("2026-01-14T09:00:00Z"))
        );
    }

    #[test]
    fn day_of_month_and_of_week_both_have_to_match() {
        // The 15th is a Monday in June and in February.
        for (after, expected) in [
            ("2026-01-10T10:00:00Z", "2026-06-15T09:00:00Z"),
            ("2026-06-15T09:00:00Z", "2027-02-15T09:00:00Z"),
        ] {
            assert_eq!(next("0 9 15 * 1", after), Some(dt(expected)));
        }
    }

    #[test]
    fn steps_of_days_are_kept() {
        for (cron, after, expected) in [
            // Odd days: the 1st, the 3rd and so on.
            (
                "0 9 */2 * *",
                "2026-01-01T09:00:00Z",
                "2026-01-03T09:00:00Z",
            ),
            (
                "0 9 */2 * *",
                "2026-01-31T09:00:00Z",
                "2026-02-01T09:00:00Z",
            ),
            // Sunday, Tuesday, Thursday and Saturday; the 1st is a Thursday.
            (
                "0 9 * * */2",
                "2026-01-01T09:00:00Z",
                "2026-01-03T09:00:00Z",
            ),
            // Mondays on odd days: not the 12th, but the 19th.
            (
                "0 9 */2 * 1",
                "2026-01-05T09:00:00Z",
                "2026-01-19T09:00:00Z",
            ),
        ] {
            assert_eq!(next(cron, after), Some(dt(expected)), "{cron}");
        }
    }

    #[test]
    fn dom_only_restricted_ignores_dow_wildcard() {
        assert_eq!(
            next("0 9 15 * *", "2026-01-15T09:00:00Z"),
            Some(dt("2026-02-15T09:00:00Z"))
        );
    }

    #[test]
    fn leap_day_fires_in_leap_year() {
        assert_eq!(
            next("0 0 29 2 *", "2023-06-01T00:00:00Z"),
            Some(dt("2024-02-29T00:00:00Z"))
        );
    }

    #[test]
    fn steps_and_sunday_aliases() {
        assert_eq!(
            next("*/15 * * * *", "2026-01-15T10:07:00Z"),
            Some(dt("2026-01-15T10:15:00Z"))
        );
        // 2026-01-10 is a Saturday; 0 and 7 both mean Sunday Jan 11.
        for dow in ["0", "7"] {
            assert_eq!(
                next(&format!("0 12 * * {dow}"), "2026-01-10T10:00:00Z"),
                Some(dt("2026-01-11T12:00:00Z")),
                "dow {dow}"
            );
        }
    }

    #[test]
    fn malformed_and_impossible_expressions_return_none() {
        for expr in [
            "61 * * * *",
            "* * * *",
            "0 9 * JAN *",
            "*/0 * * * *",
            "0 9 * * 8",
            "0 9 31 2 *",
        ] {
            assert_eq!(
                next(expr, "2026-01-15T08:00:00Z"),
                None,
                "{expr:?} must have no next fire"
            );
        }
    }

    async fn seeded() -> (Store, Uuid, Uuid) {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("Acme", "ACM").await.unwrap();
        let agent = store
            .create_agent(
                company.id,
                "Echo",
                AgentRole::Engineer,
                &AdapterType::new("process").unwrap(),
                &json!({}),
                None,
                false,
            )
            .await
            .unwrap();
        (store, company.id, agent.id)
    }

    fn routine_id(routine: &Value) -> Uuid {
        Uuid::parse_str(routine["id"].as_str().unwrap()).unwrap()
    }

    async fn fire(
        store: &Store,
        company_id: Uuid,
        routine: &Value,
        source: RoutineSource,
        trigger_id: Option<Uuid>,
    ) -> Result<DispatchedRoutine, DispatchError> {
        store
            .dispatch_routine(&RoutineDispatch {
                company_id,
                routine_id: routine_id(routine),
                trigger_id,
                source,
                payload: None,
                variables: None,
                assignee_agent_id: None,
                project_id: None,
                scope: &ReadScope::System,
                idempotency_key: None,
                reject_replay: false,
                by: &IssueCreator::default(),
                from_run: None,
                note: None,
            })
            .await
    }

    #[tokio::test]
    async fn tick_fires_due_trigger_and_advances_it() {
        let (store, company_id, agent_id) = seeded().await;
        let routine = store
            .create_routine(
                company_id,
                "Daily standup notes",
                None,
                None,
                Some(agent_id),
                IssuePriority::Medium,
            )
            .await
            .unwrap();
        let past = now() - time::Duration::hours(1);
        let trigger_id = store
            .create_routine_trigger(
                company_id,
                routine_id(&routine),
                "schedule",
                Some("0 9 * * *"),
                None,
                Some(past),
                None,
            )
            .await
            .unwrap();

        assert_eq!(tick_once(&store).await.unwrap(), 1);

        let runs = store.list_routine_runs(routine_id(&routine)).await.unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0]["status"], "issue_created");
        assert_eq!(runs[0]["source"], "schedule");
        let issue_id = Uuid::parse_str(runs[0]["linkedIssueId"].as_str().unwrap()).unwrap();
        let issue = store.get_issue(issue_id).await.unwrap();
        assert_eq!(issue.title, "Daily standup notes");
        assert_eq!(issue.status, paperclip_domain::IssueStatus::Todo);
        assert_eq!(issue.assignee_agent_id, Some(agent_id));

        // Trigger advanced past now: nothing due any more, and exactly
        // one new due scan at a far-future time finds its next slot.
        assert!(
            store
                .due_schedule_triggers(&fmt_utc(now()))
                .await
                .unwrap()
                .is_empty()
        );
        let _ = trigger_id;
    }

    #[tokio::test]
    async fn fire_without_assignee_records_failed_run() {
        let (store, company_id, _) = seeded().await;
        let routine = store
            .create_routine(
                company_id,
                "Unassigned",
                None,
                None,
                None,
                IssuePriority::Low,
            )
            .await
            .unwrap();

        let err = fire(&store, company_id, &routine, RoutineSource::Manual, None).await;
        assert!(matches!(err, Err(DispatchError::NoAssignee)), "{err:?}");

        let runs = store.list_routine_runs(routine_id(&routine)).await.unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0]["status"], "failed");
        assert!(runs[0]["linkedIssueId"].is_null());
    }

    #[test]
    fn validate_cron_accepts_and_rejects() {
        assert!(validate_cron("0 9 * * *").is_ok());
        assert!(validate_cron("*/15 * * * 1-5").is_ok());
        for expr in ["61 * * * *", "0 9 * *", "0 9 * JAN *", "0 9 31 2 *"] {
            assert!(
                matches!(validate_cron(expr), Err(RoutineError::InvalidRoutine(_))),
                "{expr:?} must be rejected"
            );
        }
    }

    async fn due_trigger(
        store: &Store,
        company_id: Uuid,
        routine: &Value,
        cron: Option<&str>,
        public_id: Option<&str>,
    ) -> Uuid {
        let past = now() - time::Duration::hours(1);
        store
            .create_routine_trigger(
                company_id,
                routine_id(routine),
                "schedule",
                cron,
                None,
                Some(past),
                public_id,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn tick_skips_inactive_routine_and_advances_trigger() {
        let (store, company_id, agent_id) = seeded().await;
        let routine = store
            .create_routine(
                company_id,
                "Paused routine",
                None,
                None,
                Some(agent_id),
                IssuePriority::Medium,
            )
            .await
            .unwrap();
        let _ = due_trigger(&store, company_id, &routine, Some("0 9 * * *"), None).await;
        store
            .update_routine(
                routine_id(&routine),
                &paperclip_db::routine_changes::RoutineChange {
                    status: Some("paused".to_owned()),
                    ..Default::default()
                },
                next_fire_after,
                &paperclip_db::resource_visibility::ReadScope::System,
                &paperclip_db::IssueCreator::default(),
            )
            .await
            .unwrap();

        assert_eq!(tick_once(&store).await.unwrap(), 0);
        assert!(
            store
                .list_routine_runs(routine_id(&routine))
                .await
                .unwrap()
                .is_empty(),
            "inactive routine must not fire"
        );
        assert!(
            store
                .due_schedule_triggers(&fmt_utc(now()))
                .await
                .unwrap()
                .is_empty(),
            "trigger must still advance past now"
        );
    }

    #[tokio::test]
    async fn tick_disables_trigger_with_invalid_cron() {
        let (store, company_id, agent_id) = seeded().await;
        let routine = store
            .create_routine(
                company_id,
                "Broken cron",
                None,
                None,
                Some(agent_id),
                IssuePriority::Medium,
            )
            .await
            .unwrap();
        let _ = due_trigger(
            &store,
            company_id,
            &routine,
            Some("61 * * * *"),
            Some("invalid-cron-trigger"),
        )
        .await;

        assert_eq!(tick_once(&store).await.unwrap(), 0);
        assert!(
            store
                .list_routine_runs(routine_id(&routine))
                .await
                .unwrap()
                .is_empty()
        );
        let trigger = store
            .trigger_by_public_id("invalid-cron-trigger")
            .await
            .unwrap();
        assert_eq!(trigger["enabled"], false, "{trigger:?}");
        let history = store
            .list_routine_revisions(company_id, routine_id(&routine))
            .await
            .unwrap();
        // Made, given its schedule, and that turned off.
        assert_eq!(history.len(), 3);
        assert_eq!(history[0]["snapshot"]["triggers"][0]["enabled"], false);
        assert!(
            store
                .due_schedule_triggers(&fmt_utc(now()))
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Saved before zones were looked at. Also while the routine is paused.
    #[tokio::test]
    async fn a_schedule_in_an_unknown_zone_is_turned_off() {
        let (store, company, agent) = seeded().await;
        for status in ["active", "paused"] {
            let words = ("Look", "always_enqueue", json!([]));
            let routine = agent_routine(&store, company, agent, words).await;
            let id = routine_id(&routine);
            let trigger = due_trigger(&store, company, &routine, Some("0 9 * * *"), None).await;
            for (sql, value, row) in [
                (
                    "UPDATE routine_triggers SET timezone = ? WHERE id = ?",
                    "Mars/Olympus",
                    trigger,
                ),
                ("UPDATE routines SET status = ? WHERE id = ?", status, id),
            ] {
                sqlx::query(sql)
                    .bind(value)
                    .bind(row.to_string())
                    .execute(store.pool())
                    .await
                    .unwrap();
            }
            assert_eq!(tick_once(&store).await.unwrap(), 0, "{status}");
            let on: i64 = sqlx::query_scalar("SELECT enabled FROM routine_triggers WHERE id = ?")
                .bind(trigger.to_string())
                .fetch_one(store.pool())
                .await
                .unwrap();
            assert_eq!(on, 0, "{status}");
            let history = store.list_routine_revisions(company, id).await.unwrap();
            assert_eq!(history[0]["snapshot"]["triggers"][0]["enabled"], false);
            assert!(store.list_routine_runs(id).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn tick_fire_error_still_advances_trigger_once() {
        let (store, company_id, _) = seeded().await;
        let routine = store
            .create_routine(
                company_id,
                "Unassigned due",
                None,
                None,
                None,
                IssuePriority::Low,
            )
            .await
            .unwrap();
        let _ = due_trigger(&store, company_id, &routine, Some("0 9 * * *"), None).await;

        // No assignee: the fire fails, the trigger still advances.
        assert_eq!(tick_once(&store).await.unwrap(), 0);
        let runs = store.list_routine_runs(routine_id(&routine)).await.unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0]["status"], "failed");
        assert!(
            store
                .due_schedule_triggers(&fmt_utc(now()))
                .await
                .unwrap()
                .is_empty(),
            "a failed fire must not be retried on the next tick"
        );
        assert_eq!(tick_once(&store).await.unwrap(), 0);
        assert_eq!(
            store
                .list_routine_runs(routine_id(&routine))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    async fn agent_routine(
        store: &Store,
        company_id: Uuid,
        agent_id: Uuid,
        (title, policy, variables): (&str, &str, Value),
    ) -> Value {
        let new = paperclip_db::routine_changes::NewRoutine {
            company_id,
            title,
            description: None,
            project_id: None,
            goal_id: None,
            parent_issue_id: None,
            assignee_agent_id: Some(agent_id),
            priority: IssuePriority::Medium,
            status: "active",
            folder_id: None,
            concurrency_policy: policy,
            catch_up_policy: "skip_missed",
            activity_gate_policy: "always",
            activity_gate_scope: "company",
            variables: variables.as_array().expect("variables"),
            env: None,
        };
        store
            .add_routine(&new, &ReadScope::System, &IssueCreator::default())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_firing_joins_skips_or_adds_while_the_last_is_open() {
        let (store, company, agent) = seeded().await;
        for (policy, second, tasks) in [
            ("coalesce_if_active", "coalesced", 1),
            ("skip_if_active", "skipped", 1),
            ("always_enqueue", "issue_created", 2),
        ] {
            let routine = agent_routine(&store, company, agent, ("Look", policy, json!([]))).await;
            let id = routine_id(&routine);
            let manual = RoutineSource::Manual;
            let first = fire(&store, company, &routine, manual, None).await.unwrap();
            let again = fire(&store, company, &routine, manual, None).await.unwrap();
            assert_eq!(first.status, "issue_created");
            assert_eq!(again.status, second, "{policy}");
            assert_ne!(first.run_id, again.run_id);
            assert_eq!(first.issue_id == again.issue_id, tasks == 1, "{policy}");
            let made: i64 = sqlx::query_scalar(
                "SELECT COUNT(DISTINCT origin_fingerprint) FROM issues \
                 WHERE origin_kind = 'routine_execution' AND origin_id = ?",
            )
            .bind(id.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap();
            assert_eq!(made, tasks, "{policy}");
            if tasks == 1 {
                let runs = store.list_routine_runs(id).await.unwrap();
                let joined = runs.iter().find(|run| run["status"] == second).unwrap();
                assert_eq!(joined["coalescedIntoRunId"], json!(first.run_id));
                assert!(joined["completedAt"].is_string());
            }
            // Its task is done: the next firing is new work.
            sqlx::query("UPDATE issues SET status = 'done' WHERE origin_id = ?")
                .bind(id.to_string())
                .execute(store.pool())
                .await
                .unwrap();
            let next = fire(&store, company, &routine, manual, None).await.unwrap();
            assert_eq!(next.status, "issue_created", "{policy}");
        }
    }

    #[tokio::test]
    async fn a_run_follows_its_task() {
        let (store, company, agent) = seeded().await;
        let words = ("Look", "coalesce_if_active", json!([]));
        let routine = agent_routine(&store, company, agent, words).await;
        let fired = fire(&store, company, &routine, RoutineSource::Manual, None)
            .await
            .unwrap();
        for (task, run, reason, settled) in [
            ("in_progress", "issue_created", None, 0),
            (
                "blocked",
                "failed",
                Some("Execution issue moved to blocked"),
                1,
            ),
            (
                "blocked",
                "failed",
                Some("Execution issue moved to blocked"),
                0,
            ),
            (
                "cancelled",
                "failed",
                Some("Execution issue moved to cancelled"),
                1,
            ),
            ("todo", "issue_created", None, 1),
            ("done", "completed", None, 1),
            ("done", "completed", None, 0),
            (
                "cancelled",
                "failed",
                Some("Execution issue moved to cancelled"),
                1,
            ),
        ] {
            sqlx::query("UPDATE issues SET status = ? WHERE id = ?")
                .bind(task)
                .bind(fired.issue_id.to_string())
                .execute(store.pool())
                .await
                .unwrap();
            assert_eq!(
                store.settle_routine_runs(None).await.unwrap(),
                settled,
                "{task}"
            );
            let runs = store.list_routine_runs(routine_id(&routine)).await.unwrap();
            assert_eq!(runs[0]["status"], run, "{task}");
            assert_eq!(runs[0]["failureReason"], json!(reason), "{task}");
            assert_eq!(runs[0]["completedAt"].is_null(), run == "issue_created");
        }
    }

    #[tokio::test]
    async fn a_firing_is_saved_whole_or_as_failed() {
        let (store, company, agent) = seeded().await;
        let words = ("Look", "coalesce_if_active", json!([]));
        let routine = agent_routine(&store, company, agent, words).await;
        let id = routine_id(&routine);
        let trigger = due_trigger(&store, company, &routine, Some("0 9 * * *"), None).await;
        let count = async |sql: &'static str| -> i64 {
            sqlx::query_scalar(sql)
                .fetch_one(store.pool())
                .await
                .unwrap()
        };

        // The wake-up cannot be saved: neither is the task.
        for sql in [
            "ALTER TABLE agent_wakeup_requests RENAME TO wakeups_away",
            "ALTER TABLE wakeups_away RENAME TO agent_wakeup_requests",
        ] {
            sqlx::query(sql).execute(store.pool()).await.unwrap();
            if sql.ends_with("away") {
                let fired = fire(&store, company, &routine, RoutineSource::Manual, None).await;
                assert!(matches!(fired, Err(DispatchError::Store(_))), "{fired:?}");
            }
        }
        assert_eq!(count("SELECT COUNT(*) FROM issues").await, 0);
        let runs = store.list_routine_runs(id).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["status"], "failed");
        assert_eq!(runs[0]["failureReason"], "The run could not be saved");

        // Turned off after it was decided on: nothing is saved.
        for (off, on) in [
            (
                "UPDATE routine_triggers SET enabled = 0",
                "UPDATE routine_triggers SET enabled = 1",
            ),
            (
                "UPDATE routines SET status = 'paused'",
                "UPDATE routines SET status = 'active'",
            ),
        ] {
            sqlx::query(off).execute(store.pool()).await.unwrap();
            for source in [RoutineSource::Schedule, RoutineSource::Webhook] {
                let fired = fire(&store, company, &routine, source, Some(trigger)).await;
                assert!(
                    matches!(fired, Err(DispatchError::NotActive(_))),
                    "{fired:?}"
                );
            }
            sqlx::query(on).execute(store.pool()).await.unwrap();
        }
        // Nor without a trigger, or with one of another routine.
        let fired = fire(&store, company, &routine, RoutineSource::Schedule, None).await;
        assert!(
            matches!(fired, Err(DispatchError::NotActive(_))),
            "{fired:?}"
        );
        let words = ("Other", "coalesce_if_active", json!([]));
        let other = agent_routine(&store, company, agent, words).await;
        let fired = fire(
            &store,
            company,
            &other,
            RoutineSource::Manual,
            Some(trigger),
        )
        .await;
        assert!(
            matches!(fired, Err(DispatchError::Store(StoreError::NotFound(_)))),
            "{fired:?}"
        );
        assert_eq!(count("SELECT COUNT(*) FROM routine_runs").await, 1);

        // On again, the schedule fires, and says so.
        assert_eq!(tick_once(&store).await.unwrap(), 1);
        assert_eq!(count("SELECT COUNT(*) FROM issues").await, 1);
        let result: String = sqlx::query_scalar("SELECT last_result FROM routine_triggers")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(result, "Created execution issue");
        let filed: (String, String) = sqlx::query_as(
            "SELECT actor_type, actor_id FROM activity_log WHERE action = 'routine.run_triggered'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(filed, ("system".to_owned(), "routine-scheduler".to_owned()));
    }

    #[tokio::test]
    async fn nothing_is_made_for_an_agent_that_has_gone() {
        let (store, company, agent) = seeded().await;
        let words = ("Look", "always_enqueue", json!([]));
        let routine = agent_routine(&store, company, agent, words).await;
        let _ = due_trigger(&store, company, &routine, Some("0 9 * * *"), None).await;
        sqlx::query("UPDATE agents SET status = 'terminated'")
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(tick_once(&store).await.unwrap(), 0);
        for table in [
            "SELECT COUNT(*) FROM issues",
            "SELECT COUNT(*) FROM routine_runs",
        ] {
            let made: i64 = sqlx::query_scalar(table)
                .fetch_one(store.pool())
                .await
                .unwrap();
            assert_eq!(made, 0, "{table}");
        }
        let result: String = sqlx::query_scalar("SELECT last_result FROM routine_triggers")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert!(result.contains("terminated agents"), "{result}");
    }

    #[tokio::test]
    async fn an_older_task_can_be_worked_on_beside_the_new_one() {
        let (store, company, agent) = seeded().await;
        let words = ("Look", "coalesce_if_active", json!([]));
        let routine = agent_routine(&store, company, agent, words).await;
        let mut made = Vec::new();
        for _ in 0..2 {
            let fired = fire(&store, company, &routine, RoutineSource::Manual, None)
                .await
                .unwrap();
            assert_eq!(fired.status, "issue_created");
            let run: String =
                sqlx::query_scalar("SELECT id FROM heartbeat_runs WHERE issue_id = ?")
                    .bind(fired.issue_id.to_string())
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
            let run = Uuid::parse_str(&run).unwrap();
            // Monday's run ends with its task blocked; Tuesday's is working.
            if made.is_empty() {
                sqlx::query("UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?")
                    .bind(run.to_string())
                    .execute(store.pool())
                    .await
                    .unwrap();
                sqlx::query("UPDATE issues SET status = 'blocked' WHERE id = ?")
                    .bind(fired.issue_id.to_string())
                    .execute(store.pool())
                    .await
                    .unwrap();
            } else {
                store
                    .checkout_issue(fired.issue_id, agent, run)
                    .await
                    .unwrap();
            }
            made.push(fired.issue_id);
        }
        // Somebody answers on Monday's.
        let answer = store
            .enqueue_wakeup(
                company,
                agent,
                Some(made[0]),
                "test",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        store
            .checkout_issue(made[0], agent, answer.id)
            .await
            .unwrap();
    }

    #[test]
    fn a_schedule_is_read_on_the_clock_of_its_zone() {
        for (cron, zone, after, at) in [
            // Winter and summer in Berlin.
            (
                "0 9 * * *",
                "Europe/Berlin",
                "2026-01-15T00:00:00Z",
                Some("2026-01-15T08:00:00Z"),
            ),
            (
                "0 9 * * *",
                "Europe/Berlin",
                "2026-07-15T00:00:00Z",
                Some("2026-07-15T07:00:00Z"),
            ),
            // Still Sunday there.
            (
                "0 21 * * 0",
                "America/New_York",
                "2026-01-19T00:00:00Z",
                Some("2026-01-19T02:00:00Z"),
            ),
            // Skipped on the day the clock goes on.
            (
                "30 2 * * *",
                "America/New_York",
                "2026-03-07T08:00:00Z",
                Some("2026-03-09T06:30:00Z"),
            ),
            // Twice on the day it goes back.
            (
                "30 1 * * *",
                "America/New_York",
                "2026-11-01T00:00:00Z",
                Some("2026-11-01T05:30:00Z"),
            ),
            (
                "30 1 * * *",
                "America/New_York",
                "2026-11-01T05:30:00Z",
                Some("2026-11-01T06:30:00Z"),
            ),
            (
                "30 1 * * *",
                "America/New_York",
                "2026-11-01T06:30:00Z",
                Some("2026-11-02T06:30:00Z"),
            ),
            // Zones off by part of an hour, and one that changes by half.
            (
                "0 0 1 * *",
                "Asia/Kathmandu",
                "2026-02-10T00:00:00Z",
                Some("2026-02-28T18:15:00Z"),
            ),
            (
                "15 2 * * *",
                "Australia/Lord_Howe",
                "2026-10-03T12:00:00Z",
                Some("2026-10-04T15:15:00Z"),
            ),
            ("0 9 * * *", "Mars/Olympus", "2026-01-15T00:00:00Z", None),
            // Older names, as browsers send them.
            (
                "0 9 * * *",
                "Asia/Calcutta",
                "2026-01-15T00:00:00Z",
                Some("2026-01-15T03:30:00Z"),
            ),
            (
                "0 9 * * *",
                "Europe/Kiev",
                "2026-01-15T00:00:00Z",
                Some("2026-01-15T07:00:00Z"),
            ),
            ("0 9 * * *", "Etc/Unknown", "2026-01-15T00:00:00Z", None),
            ("0 9 * * *", "factory", "2026-01-15T00:00:00Z", None),
            (
                "0 9 * * *",
                "../../etc/passwd",
                "2026-01-15T00:00:00Z",
                None,
            ),
            ("0 9 * * *", "", "2026-01-15T00:00:00Z", None),
        ] {
            assert_eq!(
                next_fire_after(cron, zone, dt(after)),
                at.map(dt),
                "{cron} {zone} {after}"
            );
        }
    }

    #[test]
    fn a_schedule_has_a_longest_length() {
        let list = |times: usize| format!("{} 9 * * *", vec!["0"; times].join(","));
        assert!(parse_cron(&list(90)).is_some());
        assert!(parse_cron(&list(200)).is_none());
    }

    #[test]
    fn missed_times_are_made_up_for_up_to_a_cap() {
        let (due, now) = (dt("2026-01-10T09:00:00Z"), dt("2026-01-15T10:00:00Z"));
        let daily = |catch_up| due_times("0 9 * * *", "UTC", due, now, catch_up);
        assert_eq!(daily(false), Some((1, dt("2026-01-16T09:00:00Z"))));
        assert_eq!(daily(true), Some((6, dt("2026-01-16T09:00:00Z"))));
        // The rest comes with the next tick.
        assert_eq!(
            due_times("0 * * * *", "UTC", due, now, true),
            Some((25, dt("2026-01-11T10:00:00Z")))
        );
        // Too often to make up for.
        assert_eq!(
            due_times("*/30 * * * *", "UTC", due, now, true),
            Some((1, dt("2026-01-15T10:30:00Z")))
        );
        assert_eq!(due_times("0 9 31 2 *", "UTC", due, now, true), None);
    }

    #[tokio::test]
    async fn a_schedule_makes_up_for_missed_runs() {
        let (store, company, agent) = seeded().await;
        let words = ("Look", "always_enqueue", json!([]));
        let routine = agent_routine(&store, company, agent, words).await;
        let id = routine_id(&routine);
        let trigger = due_trigger(&store, company, &routine, Some("0 9 * * *"), None).await;
        let set = async |sql: &'static str, value: String| {
            sqlx::query(sql)
                .bind(value)
                .execute(store.pool())
                .await
                .unwrap();
        };
        let next = async || -> String {
            sqlx::query_scalar("SELECT next_run_at FROM routine_triggers WHERE id = ?")
                .bind(trigger.to_string())
                .fetch_one(store.pool())
                .await
                .unwrap()
        };
        let due = "UPDATE routine_triggers SET next_run_at = ?";
        // Three days down.
        let missed = next_fire_after("0 9 * * *", "UTC", now() - time::Duration::days(3)).unwrap();
        set(
            "UPDATE routines SET catch_up_policy = ?",
            "enqueue_missed_with_cap".to_owned(),
        )
        .await;
        set(due, fmt_utc(missed)).await;
        assert_eq!(tick_once(&store).await.unwrap(), 3);
        assert_eq!(store.list_routine_runs(id).await.unwrap().len(), 3);
        assert!(next().await > fmt_utc(now()));

        // A paused company's schedule is left as it is.
        set("UPDATE companies SET status = ?", "paused".to_owned()).await;
        set(due, fmt_utc(missed)).await;
        assert_eq!(tick_once(&store).await.unwrap(), 0);
        assert_eq!(next().await, fmt_utc(missed));
    }

    #[tokio::test]
    async fn a_schedule_can_wait_for_something_to_happen() {
        let (store, company, agent) = seeded().await;
        let words = ("Look", "always_enqueue", json!([]));
        let routine = agent_routine(&store, company, agent, words).await;
        let id = routine_id(&routine);
        let _ = due_trigger(&store, company, &routine, Some("0 9 * * *"), None).await;
        let project = store
            .create_project(company, None, "Site", None)
            .await
            .unwrap()
            .id;
        let set = async |sql: &'static str, value: String| {
            sqlx::query(sql)
                .bind(value)
                .execute(store.pool())
                .await
                .unwrap();
        };
        let gate = "UPDATE routines SET activity_gate_policy = ?";
        set(gate, "require_external_activity".to_owned()).await;
        let mut minute = 0;
        // Things happen in the minutes after the last run, whose own time is
        // moved back to leave room for them.
        let mut tick = async |happened: &[(&str, &str, &str, String, Value)]| -> usize {
            let past = |minutes: i64| fmt_utc(now() - time::Duration::minutes(minutes));
            set("UPDATE routine_runs SET triggered_at = ?", past(20)).await;
            set("UPDATE activity_log SET created_at = ?", past(30)).await;
            for (actor, action, kind, entity, details) in happened {
                let actor_type = if *actor == "someone" {
                    "user"
                } else {
                    "system"
                };
                store
                    .log_activity(
                        company, actor_type, actor, action, kind, entity, None, None, details,
                    )
                    .await
                    .unwrap();
            }
            set(
                "UPDATE activity_log SET created_at = ? WHERE created_at > '2026-01-01' \
                 AND created_at > (SELECT MIN(triggered_at) FROM routine_runs)",
                past(10),
            )
            .await;
            minute += 1;
            set(
                "UPDATE routine_triggers SET next_run_at = ?",
                past(60 + minute),
            )
            .await;
            tick_once(&store).await.unwrap()
        };
        // It never ran: the first time it does.
        assert_eq!(tick(&[]).await, 1);
        assert_eq!(tick(&[]).await, 0);
        let runs = store.list_routine_runs(id).await.unwrap();
        assert_eq!(runs[0]["status"], "skipped");
        assert_eq!(runs[0]["failureReason"], NO_ACTIVITY);
        let own: String = sqlx::query_scalar("SELECT id FROM issues WHERE origin_id = ?")
            .bind(id.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap();
        // Its own doings, and reading, are nothing new.
        let quiet = [
            (
                "someone",
                "issue.read_marked",
                "issue",
                own.clone(),
                json!({}),
            ),
            (
                "routine-scheduler",
                "routine.updated",
                "routine",
                id.to_string(),
                json!({}),
            ),
            (
                "sweeper",
                "issue.swept",
                "agent",
                agent.to_string(),
                json!({ "sourceIssueId": own }),
            ),
            // Two that wait for each other would never rest.
            (
                "routine-scheduler",
                "routine.run_skipped",
                "routine_run",
                Uuid::now_v7().to_string(),
                json!({ "routineId": Uuid::now_v7() }),
            ),
        ];
        assert_eq!(tick(&quiet).await, 0);
        let news = || {
            (
                "someone",
                "goal.updated",
                "goal",
                Uuid::now_v7().to_string(),
                json!({}),
            )
        };
        assert_eq!(tick(&[news()]).await, 1);
        // In its project only.
        set(
            "UPDATE routines SET activity_gate_scope = ?",
            "project".to_owned(),
        )
        .await;
        assert_eq!(tick(&[news()]).await, 0);
        set("UPDATE routines SET project_id = ?", project.to_string()).await;
        assert_eq!(tick(&[news()]).await, 0);
        let there = (
            "someone",
            "project.updated",
            "project",
            project.to_string(),
            json!({}),
        );
        assert_eq!(tick(&[there]).await, 1);
        let about = json!({ "projectId": project });
        let there = (
            "someone",
            "goal.updated",
            "goal",
            Uuid::now_v7().to_string(),
            about,
        );
        assert_eq!(tick(&[there]).await, 1);
    }
}
