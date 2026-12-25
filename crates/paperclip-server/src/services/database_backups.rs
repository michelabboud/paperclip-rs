//! Copies of the database, by themselves and when somebody asks (P68; TS
//! `services/database-backup-owner.ts`, `services/database-backup-health.ts`
//! and `packages/db/src/backup-lib.ts`).
//!
//! A copy is written beside where it will be, read once from front to back and
//! compressed, and only then gets its name. Only then are old ones removed.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use flate2::Compression;
use flate2::write::GzEncoder;
use paperclip_db::database_copies::check_copy;
use paperclip_db::fmt_time;
use paperclip_domain::now;
use serde_json::{Value, json};
use time::{Date, OffsetDateTime};
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use super::agent_files::blocking;
use crate::AppState;
use crate::error::ApiError;

/// How often it is looked whether it is time for a copy.
const LOOK: Duration = Duration::from_secs(60);
/// Not `.sql.gz`, as those are of the original, and are left alone.
const ENDING: &str = ".sqlite.gz";
const BEGINNING: &str = "paperclip-";
/// What is not ready, or was left so.
const PART: &str = ".paperclip-copy-";
/// A part this old is of a server that stopped.
const LEFT_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// So much stays free on the disk, for the database itself.
const STAYS_FREE: u64 = 256 * 1024 * 1024;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const ALERT: &str = "db-backup-to-s3.failure";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    Manual,
    Scheduled,
}

impl Trigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Scheduled => "scheduled",
        }
    }
}

fn failed(what: &str, err: &dyn std::fmt::Display) -> ApiError {
    ApiError::internal(format!("{what}: {err}"))
}

/// How long copies are kept (`backupRetention` of the settings).
#[derive(Debug, Clone, Copy)]
struct Kept {
    days: i64,
    weeks: i64,
    months: i64,
}

impl Kept {
    fn of(settings: &Value) -> Self {
        let number = |name: &str| settings[name].as_i64().unwrap_or(1).max(1);
        Self {
            days: number("dailyDays"),
            weeks: number("weeklyWeeks"),
            months: number("monthlyMonths"),
        }
    }

    /// The first day of the month from which on one of each month is kept.
    fn first_month(self, now: OffsetDateTime) -> Date {
        let months = i64::from(now.year()) * 12 + i64::from(u8::from(now.month())) - 1;
        let months = months - self.months;
        let year = i32::try_from(months.div_euclid(12)).unwrap_or_default();
        let month = u8::try_from(months.rem_euclid(12) + 1).unwrap_or(1);
        let month = time::Month::try_from(month).unwrap_or(time::Month::January);
        Date::from_calendar_date(year, month, 1).unwrap_or(Date::MIN)
    }

    /// Which of these are not kept: all of the last days are, then the last of
    /// each week, then the last of each month.
    fn gone(self, mut all: Vec<(PathBuf, OffsetDateTime)>, now: OffsetDateTime) -> Vec<PathBuf> {
        all.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        let first_month = self.first_month(now);
        let (mut weeks, mut months) = (BTreeSet::new(), BTreeSet::new());
        let is_gone = |(path, at): (PathBuf, OffsetDateTime)| {
            let is_kept = if at >= now - time::Duration::days(self.days) {
                true
            } else if at >= now - time::Duration::weeks(self.weeks) {
                let (year, week, _) = at.to_iso_week_date();
                weeks.insert((year, week))
            } else {
                at.date() >= first_month && months.insert((at.year(), u8::from(at.month())))
            };
            (!is_kept).then_some(path)
        };
        all.into_iter().filter_map(is_gone).collect()
    }
}

/// The copies in a folder, with when each was made.
fn copies_in(dir: &Path) -> std::io::Result<Vec<(PathBuf, OffsetDateTime)>> {
    let mut all = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(all),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let is_copy = name
            .to_str()
            .is_some_and(|name| name.starts_with(BEGINNING) && name.ends_with(ENDING));
        if !is_copy {
            continue;
        }
        // It can be gone by now.
        let Ok(what) = entry.metadata() else { continue };
        if what.is_file() {
            all.push((entry.path(), what.modified()?.into()));
        }
    }
    Ok(all)
}

/// Remove what a server left that stopped while it made a copy.
fn remove_parts(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let is_part = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(PART));
        let is_old = || -> std::io::Result<bool> {
            let at = entry.metadata()?.modified()?;
            let age = SystemTime::now().duration_since(at).unwrap_or_default();
            Ok(age > LEFT_AFTER)
        };
        if is_part && is_old()? {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// A file that is not there yet and only this user reads: a copy has all that
/// the database has.
fn new_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// The two files that a copy goes through, removed in the end in any case.
struct Parts {
    plain: PathBuf,
    packed: PathBuf,
}

impl Parts {
    fn new(dir: &Path) -> std::io::Result<Self> {
        let id = Uuid::new_v4().simple().to_string();
        let parts = Self {
            plain: dir.join(format!("{PART}{id}")),
            packed: dir.join(format!("{PART}{id}.gz")),
        };
        new_file(&parts.plain)?;
        Ok(parts)
    }

    /// Compress the copy, and give it its name.
    fn finish(&self, dir: &Path, at: OffsetDateTime) -> std::io::Result<(PathBuf, u64)> {
        let mut from = BufReader::new(File::open(&self.plain)?);
        let to = BufWriter::new(new_file(&self.packed)?);
        let mut to = GzEncoder::new(to, Compression::fast());
        std::io::copy(&mut from, &mut to)?;
        let mut to = to.finish()?;
        to.flush()?;
        let to = to.into_inner().map_err(|err| err.into_error())?;
        to.sync_all()?;
        let size = to.metadata()?.len();
        let (date, time) = (at.date(), at.time());
        let name = format!(
            "{BEGINNING}{:04}{:02}{:02}-{:02}{:02}{:02}",
            date.year(),
            u8::from(date.month()),
            date.day(),
            time.hour(),
            time.minute(),
            time.second()
        );
        // Unlike to rename, this never takes the place of another. That one
        // can be of the same second.
        let mut path = dir.join(format!("{name}{ENDING}"));
        if let Err(err) = std::fs::hard_link(&self.packed, &path) {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err);
            }
            path = dir.join(format!("{name}-{}{ENDING}", Uuid::new_v4().simple()));
            std::fs::hard_link(&self.packed, &path)?;
        }
        File::open(dir)?.sync_all()?;
        Ok((path, size))
    }
}

impl Drop for Parts {
    fn drop(&mut self) {
        // What stays is removed after a day.
        let _ = std::fs::remove_file(&self.plain);
        let _ = std::fs::remove_file(&self.packed);
    }
}

/// Copy the database, and remove copies that are too old. Tells what was made.
pub(crate) async fn copy(state: &AppState, trigger: Trigger) -> Result<Value, ApiError> {
    let Ok(_alone) = state.copying.try_lock() else {
        return Err(ApiError::conflict("Database backup already in progress"));
    };
    let Some(size) = state.store.database_size().await? else {
        return Err(ApiError::detailed(
            StatusCode::NOT_IMPLEMENTED,
            "This server copies only SQLite databases. Use pg_dump for this one",
            "database_backup_unsupported",
            json!({}),
        ));
    };
    let settings = state.store.get_instance_general(None).await?;
    let retention = settings["backupRetention"].clone();
    let kept = Kept::of(&retention);
    let begun = now();
    let dir = state.config.backups.dir.clone();
    let place = dir.clone();
    let parts = blocking(move || {
        let cannot = |err: std::io::Error| failed("The folder for backups cannot be used", &err);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&place)
            .map_err(cannot)?;
        remove_parts(&place).map_err(cannot)?;
        let free = nix::sys::statvfs::statvfs(&place);
        let free = free.map_err(|err| cannot(err.into()))?;
        let free = free.blocks_available().saturating_mul(free.fragment_size());
        // It is there twice for a moment, once compressed.
        let needed = size.saturating_mul(2).saturating_add(STAYS_FREE);
        if free < needed {
            return Err(ApiError::internal(format!(
                "A backup needs {needed} bytes free on the disk, and there are {free}"
            )));
        }
        Parts::new(&place).map_err(cannot)
    })
    .await?;
    state.store.copy_database(&parts.plain).await?;
    if let Err(why) = check_copy(&parts.plain).await? {
        return Err(failed("The copy of the database is damaged", &why));
    }
    let place = dir.clone();
    let (file, size, pruned) = blocking(move || {
        let made = parts.finish(&place, begun);
        let (file, size) = made.map_err(|err| failed("The backup could not be saved", &err))?;
        let old = copies_in(&place).map(|all| kept.gone(all, now()));
        let mut pruned = 0;
        let removed = old.and_then(|old| {
            for path in old.iter().filter(|path| **path != file) {
                std::fs::remove_file(path)?;
                pruned += 1;
            }
            Ok(())
        });
        // The new one is there all the same.
        if let Err(err) = removed {
            tracing::warn!(%err, "old backups could not be removed");
        }
        Ok((file, size, pruned))
    })
    .await?;
    let ended = now();
    tracing::info!(file = %file.display(), size, pruned, trigger = trigger.as_str(), "database copied");
    Ok(json!({
        "backupFile": file,
        "sizeBytes": size,
        "prunedCount": pruned,
        "trigger": trigger.as_str(),
        "backupDir": dir,
        "retention": retention,
        "startedAt": fmt_time(begun),
        "finishedAt": fmt_time(ended),
        "durationMs": i64::try_from((ended - begun).whole_milliseconds()).unwrap_or(i64::MAX),
    }))
}

/// When the last copy was made.
async fn last_copy(state: &AppState) -> Result<Option<OffsetDateTime>, ApiError> {
    let dir = state.config.backups.dir.clone();
    let all = blocking(move || {
        copies_in(&dir).map_err(|err| failed("The folder for backups cannot be read", &err))
    });
    Ok(all.await?.into_iter().map(|(_, at)| at).max())
}

/// Make a copy when the last one is old enough, until the server stops.
pub async fn watch(state: AppState) {
    let settings = &state.config.backups;
    if !settings.enabled || state.config.cloud_managed {
        return;
    }
    if !state.store.sqlite {
        tracing::warn!("this server copies only SQLite databases; use pg_dump for this one");
        return;
    }
    let every = settings.every;
    let mut tick = tokio::time::interval(LOOK.min(every));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // After one that failed, the next is made when it would be time again.
    let mut not_before = None;
    loop {
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        if not_before.is_some_and(|at| tokio::time::Instant::now() < at) {
            continue;
        }
        let done = async {
            let last = last_copy(&state).await?;
            // One that is from later than now is of a clock that was wrong.
            let is_due = last.is_none_or(|at| (now() - at).unsigned_abs() >= every);
            if is_due {
                copy(&state, Trigger::Scheduled).await?;
            }
            Ok::<_, ApiError>(())
        };
        // One that is under way is finished.
        match done.await {
            Ok(()) => not_before = None,
            Err(ApiError::Conflict(_)) => {}
            Err(err) => {
                tracing::error!(%err, "the database was not copied");
                not_before = Some(tokio::time::Instant::now() + every);
            }
        }
    }
}

/// How it is with the copies, for everybody: not where they are. None when
/// none are made.
pub(crate) async fn health(state: &AppState) -> Option<Value> {
    let settings = &state.config.backups;
    if !settings.enabled || state.config.cloud_managed || !state.store.sqlite {
        return None;
    }
    let mut warnings = Vec::new();
    let mut warn = |code: &str, message: &str| {
        warnings.push(json!({ "code": code, "message": message }));
    };
    match last_copy(state).await {
        Err(_) => warn(
            "database_backup_check_failed",
            "Database backup health check failed.",
        ),
        Ok(None) => warn(
            "database_backup_missing",
            "No recent database backup was found.",
        ),
        Ok(Some(at)) => {
            let hours = i64::try_from(settings.max_age_hours).unwrap_or(i64::MAX);
            if (now() - at).whole_hours() >= hours {
                warn("database_backup_stale", "Latest database backup is stale.");
            }
        }
    }
    let dir = settings.dir.clone();
    let mut alerts = vec![dir.join(ALERT)];
    if let Some(above) = dir.parent() {
        alerts.extend([above.join("health").join(ALERT), above.join(ALERT)]);
    }
    alerts.extend(settings.alert_file.clone());
    let is_told = blocking(move || Ok(alerts.iter().any(|path| path.exists())));
    if is_told.await.unwrap_or_default() {
        warn(
            "database_backup_last_failure",
            "Database backup failure marker is present.",
        );
    }
    let status = if warnings.is_empty() { "ok" } else { "warning" };
    Some(json!({ "enabled": true, "status": status, "warnings": warnings }))
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    use flate2::read::GzDecoder;
    use time::macros::datetime;

    use super::*;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::World;

    fn names(dir: &Path) -> Vec<String> {
        let all = std::fs::read_dir(dir).unwrap();
        let name = |entry: std::io::Result<std::fs::DirEntry>| {
            entry.unwrap().file_name().into_string().unwrap()
        };
        let mut all: Vec<_> = all.map(name).collect();
        all.sort();
        all
    }

    #[tokio::test]
    async fn a_copy_has_all_and_is_only_for_this_user() {
        let w = World::new().await;
        let dir = w.state.config.backups.dir.clone();
        w.task("Remember me", "todo", &w.ann, false).await;
        let before = health(&w.state).await.unwrap();
        assert_eq!(before["warnings"][0]["code"], "database_backup_missing");
        let told = copy(&w.state, Trigger::Scheduled).await.unwrap();
        assert_eq!(
            (&told["trigger"], &told["prunedCount"]),
            (&json!("scheduled"), &json!(0))
        );
        let file = PathBuf::from(told["backupFile"].as_str().unwrap());
        assert_eq!(file.parent(), Some(dir.as_path()));
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&file)), (0o700, 0o600));
        // Nothing else is left there.
        assert_eq!(names(&dir).len(), 1);
        assert_eq!(health(&w.state).await.unwrap()["status"], "ok");

        let mut plain = Vec::new();
        let packed = File::open(&file).unwrap();
        GzDecoder::new(packed).read_to_end(&mut plain).unwrap();
        let back = dir.join("back.db");
        std::fs::write(&back, plain).unwrap();
        assert_eq!(check_copy(&back).await.unwrap(), Ok(()));
        let url = format!("sqlite://{}", back.display());
        let store = paperclip_db::Store::connect(&url).await.unwrap();
        let title: String = sqlx::query_scalar("SELECT title FROM issues")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(title, "Remember me");
    }

    #[tokio::test]
    async fn only_who_runs_the_server_has_it_copied_and_one_at_a_time() {
        let w = World::new().await;
        let ann = w.limited_key(None, None).await;
        let at = "/api/instance/database-backups";
        let told = asks(&w, Some(&ann), ("POST", at), json!({})).await;
        assert_eq!(told.0, 403, "{}", told.1);
        let held = w.state.copying.clone();
        let held = held.lock().await;
        let twice = copy(&w.state, Trigger::Manual).await.unwrap_err();
        assert_eq!(twice.status(), StatusCode::CONFLICT);
        drop(held);
        // Two in the same second do not take each other's place.
        copy(&w.state, Trigger::Manual).await.unwrap();
        copy(&w.state, Trigger::Manual).await.unwrap();
        let dir = &w.state.config.backups.dir;
        assert_eq!(names(dir).len(), 2);
        std::fs::write(dir.join(ALERT), "no").unwrap();
        let told = health(&w.state).await.unwrap();
        assert_eq!(told["warnings"][0]["code"], "database_backup_last_failure");
    }

    #[tokio::test]
    async fn old_copies_go_and_others_stay() {
        let w = World::new().await;
        let dir = w.state.config.backups.dir.clone();
        std::fs::create_dir_all(&dir).unwrap();
        let old = SystemTime::now() - 400 * DAY;
        let put = |name: &str| {
            let file = File::create(dir.join(name)).unwrap();
            file.set_modified(old).unwrap();
        };
        put("paperclip-20250101-000000.sqlite.gz");
        put(".paperclip-copy-left");
        // Of the original, and of somebody else.
        put("paperclip-20250101-000000.sql.gz");
        put("mine.sqlite.gz");
        let told = copy(&w.state, Trigger::Manual).await.unwrap();
        assert_eq!(told["prunedCount"], 1);
        let left = names(&dir);
        assert_eq!(left.len(), 3, "{left:?}");
        assert!(left.contains(&"mine.sqlite.gz".to_owned()));
        assert!(left.contains(&"paperclip-20250101-000000.sql.gz".to_owned()));
    }

    #[test]
    fn it_is_kept_by_day_then_week_then_month() {
        let kept = Kept {
            days: 7,
            weeks: 4,
            months: 1,
        };
        let now = datetime!(2026-12-25 12:00 UTC);
        let all: Vec<_> = [
            (datetime!(2026-12-25 11:00 UTC), true),
            (datetime!(2026-12-25 10:00 UTC), true),
            (datetime!(2026-12-18 12:00 UTC), true),
            // A Thursday and the days before.
            (datetime!(2026-12-17 12:00 UTC), true),
            (datetime!(2026-12-16 12:00 UTC), false),
            (datetime!(2026-12-14 00:00 UTC), false),
            (datetime!(2026-12-13 23:00 UTC), true),
            // More than four weeks ago.
            (datetime!(2026-11-27 11:00 UTC), true),
            (datetime!(2026-11-02 12:00 UTC), false),
            (datetime!(2026-10-31 12:00 UTC), false),
        ]
        .into_iter()
        .collect();
        let path = |at: &OffsetDateTime| PathBuf::from(fmt_time(*at));
        let given = all.iter().map(|(at, _)| (path(at), *at)).collect();
        let gone = kept.gone(given, now);
        for (at, stays) in &all {
            assert_eq!(!gone.contains(&path(at)), *stays, "{at}");
        }
        let january = datetime!(2026-01-10 12:00 UTC);
        let first = kept.first_month(january);
        assert_eq!(first, time::macros::date!(2025 - 12 - 01));
    }
}
