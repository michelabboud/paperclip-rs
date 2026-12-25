//! Copies of the database, by themselves and when somebody asks (P68; TS
//! `services/database-backup-owner.ts`, `services/database-backup-health.ts`
//! and `packages/db/src/backup-lib.ts`).
//!
//! A copy is written beside where it will be, read once from front to back and
//! compressed, and only then gets its name. Only then are old ones removed. The
//! name says of which database it is, and those of others are left alone.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use paperclip_db::database_copies::check_copy;
use paperclip_db::fmt_time;
use paperclip_domain::now;
use serde_json::{Value, json};
use time::{Date, OffsetDateTime, Time};
use tokio::time::{Instant, MissedTickBehavior};
use uuid::Uuid;

use super::agent_files::blocking;
use crate::AppState;
use crate::config::BackupSettings;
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
/// So many days with copies keep one, however long ago they were: a clock that
/// jumped, or a server that was off for months, takes the last ones with it
/// else.
const LEAST_DAYS: usize = 3;
/// A copy can be from so much later than now. One that is from later was made
/// while the clock was wrong, and says nothing.
const SLACK: time::Duration = time::Duration::minutes(5);
/// So much of the id of a database is in the names of its copies.
const ID_LEN: usize = 12;
/// So long is what `/api/health` found out told again.
const SEEN_FOR: Duration = Duration::from_secs(10);
/// A folder that does not answer by then is told as broken.
const ANSWERS_IN: Duration = Duration::from_secs(3);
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
    /// each week, then the last of each month. The last of the newest days with
    /// any are in any case.
    fn gone(self, mut all: Vec<(PathBuf, OffsetDateTime)>, now: OffsetDateTime) -> Vec<PathBuf> {
        all.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        let first_month = self.first_month(now);
        let (mut weeks, mut months) = (BTreeSet::new(), BTreeSet::new());
        // What is from later than now does not count for these.
        let mut days = BTreeSet::new();
        let is_gone = |(path, at): (PathBuf, OffsetDateTime)| {
            let is_last = at <= now + SLACK && days.len() < LEAST_DAYS && days.insert(at.date());
            let is_kept = if at >= now - time::Duration::days(self.days) {
                true
            } else if at >= now - time::Duration::weeks(self.weeks) {
                let (year, week, _) = at.to_iso_week_date();
                weeks.insert((year, week))
            } else {
                at.date() >= first_month && months.insert((at.year(), u8::from(at.month())))
            };
            (!is_kept && !is_last).then_some(path)
        };
        all.into_iter().filter_map(is_gone).collect()
    }
}

/// The name of a copy of this database, without its ending.
fn name_of(id: &str, at: OffsetDateTime) -> String {
    let (date, time) = (at.date(), at.time());
    format!(
        "{BEGINNING}{id}-{:04}{:02}{:02}-{:02}{:02}{:02}",
        date.year(),
        u8::from(date.month()),
        date.day(),
        time.hour(),
        time.minute(),
        time.second()
    )
}

/// When the copy of this name was made. None is a file that is no copy of this
/// database.
fn made_at(name: &str, id: &str) -> Option<OffsetDateTime> {
    let rest = name.strip_prefix(BEGINNING)?.strip_suffix(ENDING)?;
    let rest = rest.strip_prefix(id)?.strip_prefix('-')?;
    let (when, second) = rest.split_at_checked(15)?;
    let is_second = second
        .strip_prefix('-')
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    if !(second.is_empty() || is_second) {
        return None;
    }
    let (date, time) = when.split_once('-')?;
    let is_number = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    if date.len() != 8 || !is_number(date) || !is_number(time) {
        return None;
    }
    let part = |text: &str, from: usize| text[from..from + 2].parse::<u8>().ok();
    let month = time::Month::try_from(part(date, 4)?).ok()?;
    let date = Date::from_calendar_date(date[..4].parse().ok()?, month, part(date, 6)?).ok()?;
    let time = Time::from_hms(part(time, 0)?, part(time, 2)?, part(time, 4)?).ok()?;
    Some(OffsetDateTime::new_utc(date, time))
}

/// A file that is gone was removed by another server, which is as good.
fn or_gone<T>(done: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match done {
        Ok(done) => Ok(Some(done)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// The copies of this database in a folder, with when each was made.
fn copies_in(dir: &Path, id: &str) -> std::io::Result<Vec<(PathBuf, OffsetDateTime)>> {
    let mut all = Vec::new();
    let Some(entries) = or_gone(std::fs::read_dir(dir))? else {
        return Ok(all);
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(at) = name.to_str().and_then(|name| made_at(name, id)) else {
            continue;
        };
        let what = or_gone(entry.metadata())?;
        // An empty one only keeps a name, for a copy that did not come.
        if what.is_some_and(|what| what.is_file() && what.len() > 0) {
            all.push((entry.path(), at));
        }
    }
    Ok(all)
}

/// Remove the copies that are not kept any more, but not this one. Tells how
/// many.
fn prune(dir: &Path, id: &str, kept: Kept, not: Option<&Path>) -> usize {
    let mut pruned = 0;
    let removed = copies_in(dir, id).and_then(|all| {
        for path in kept.gone(all, now()) {
            if Some(path.as_path()) != not && or_gone(std::fs::remove_file(path))?.is_some() {
                pruned += 1;
            }
        }
        Ok(())
    });
    if let Err(err) = removed {
        tracing::warn!(%err, "old backups could not be removed");
    }
    pruned
}

/// Remove what a server left that stopped while it made a copy.
fn remove_parts(dir: &Path, id: &str) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let is_part = name.starts_with(PART);
        if !is_part && made_at(name, id).is_none() {
            continue;
        }
        // An empty one kept the name for a copy.
        let is_left = |what: &std::fs::Metadata| what.is_file() && (is_part || what.len() == 0);
        let Some(what) = or_gone(entry.metadata())? else {
            continue;
        };
        let age = SystemTime::now().duration_since(what.modified()?);
        if is_left(&what) && age.unwrap_or_default() > LEFT_AFTER {
            or_gone(std::fs::remove_file(entry.path()))?;
        }
    }
    Ok(())
}

/// The bytes that are free in a folder for this user.
fn free_in(dir: &Path) -> std::io::Result<u64> {
    let free = nix::sys::statvfs::statvfs(dir)?;
    Ok(free.blocks_available().saturating_mul(free.fragment_size()))
}

/// Make the folder, when it is not there. Who else can write to it could put
/// another file where the copy goes, and read all of the database.
fn open_folder(dir: &Path, id: &str) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    if std::fs::metadata(dir)?.permissions().mode() & 0o002 != 0 {
        return Err(std::io::Error::other("every user can write to it"));
    }
    remove_parts(dir, id)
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

    /// Compress the copy, read it once more, and give it its name.
    fn finish(&self, dir: &Path, name: &str) -> std::io::Result<(PathBuf, u64)> {
        let mut from = BufReader::new(File::open(&self.plain)?);
        let to = BufWriter::new(new_file(&self.packed)?);
        let mut to = GzEncoder::new(to, Compression::fast());
        let size = std::io::copy(&mut from, &mut to)?;
        let mut to = to.finish()?;
        to.flush()?;
        let to = to.into_inner().map_err(|err| err.into_error())?;
        to.sync_all()?;
        let packed_size = to.metadata()?.len();
        let packed = BufReader::new(File::open(&self.packed)?);
        // This checks its sum, too.
        if std::io::copy(&mut GzDecoder::new(packed), &mut std::io::sink())? != size {
            return Err(std::io::Error::other("it is not whole when it is read"));
        }
        // An empty file takes the name first, as to rename takes the place of
        // whatever is there. That can be a copy of the same second. Not every
        // disk has hard links.
        let mut path = dir.join(format!("{name}{ENDING}"));
        if let Err(err) = new_file(&path) {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err);
            }
            path = dir.join(format!("{name}-{}{ENDING}", Uuid::new_v4().simple()));
            new_file(&path)?;
        }
        if let Err(err) = std::fs::rename(&self.packed, &path) {
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        File::open(dir)?.sync_all()?;
        Ok((path, packed_size))
    }
}

impl Drop for Parts {
    fn drop(&mut self) {
        // What stays is removed after a day.
        let _ = std::fs::remove_file(&self.plain);
        let _ = std::fs::remove_file(&self.packed);
    }
}

/// What the names of the copies of this database have.
async fn short_id(state: &AppState) -> Result<String, ApiError> {
    let mut id = state.store.database_id().await?;
    id.truncate(ID_LEN);
    Ok(id)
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
    let id = short_id(state).await?;
    let begun = now();
    let dir = state.config.backups.dir.clone();
    let (place, own) = (dir.clone(), id.clone());
    let parts = blocking(move || {
        let cannot = |err: std::io::Error| failed("The folder for backups cannot be used", &err);
        open_folder(&place, &own).map_err(cannot)?;
        // It is there twice for a moment, once compressed.
        let needed = size.saturating_mul(2).saturating_add(STAYS_FREE);
        let mut free = free_in(&place).map_err(cannot)?;
        if free < needed && prune(&place, &own, kept, None) > 0 {
            free = free_in(&place).map_err(cannot)?;
        }
        if free < needed {
            return Err(ApiError::internal(format!(
                "A backup needs {needed} bytes free on the disk, and there are {free}"
            )));
        }
        Parts::new(&place).map_err(cannot)
    })
    .await?;
    state.store.copy_database(&parts.plain).await?;
    let whole_id = state.store.database_id().await?;
    if let Err(why) = check_copy(&parts.plain, &whole_id).await? {
        return Err(failed("The copy of the database is damaged", &why));
    }
    let place = dir.clone();
    let (file, size, pruned) = blocking(move || {
        let made = parts.finish(&place, &name_of(&id, begun));
        let (file, size) = made.map_err(|err| failed("The backup could not be saved", &err))?;
        let pruned = prune(&place, &id, kept, Some(&file));
        Ok((file, size, pruned))
    })
    .await?;
    state.copies_seen.forget();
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

/// When the last copy was made. One that is from later than now is of a clock
/// that was wrong.
fn last_of(all: Vec<(PathBuf, OffsetDateTime)>, now: OffsetDateTime) -> Option<OffsetDateTime> {
    let all = all.into_iter().map(|(_, at)| at);
    all.filter(|at| *at <= now + SLACK).max()
}

/// Make a copy when the last one is old enough. Tells whether it did.
async fn copy_if_due(state: &AppState) -> Result<bool, ApiError> {
    let settings = &state.config.backups;
    let (dir, id) = (settings.dir.clone(), short_id(state).await?);
    let all = blocking(move || {
        copies_in(&dir, &id).map_err(|err| failed("The folder for backups cannot be read", &err))
    });
    let now = now();
    let last = last_of(all.await?, now);
    let is_due = last.is_none_or(|at| now - at >= settings.every);
    if is_due {
        copy(state, Trigger::Scheduled).await?;
    }
    Ok(is_due)
}

/// Make copies in time, until the server stops.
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
    // By a clock that does not jump: whatever the files say, the next one is
    // not made sooner, also after one that failed.
    let mut not_before = Instant::now();
    loop {
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        if Instant::now() < not_before {
            continue;
        }
        // One that is under way is finished.
        match copy_if_due(&state).await {
            Ok(false) | Err(ApiError::Conflict(_)) => {}
            Ok(true) => not_before = Instant::now() + every.saturating_sub(LOOK),
            Err(err) => {
                tracing::error!(%err, "the database was not copied");
                not_before = Instant::now() + every;
            }
        }
    }
}

/// How it was with the copies when it was last looked, so that who asks again
/// and again does not have the folder read each time.
#[derive(Default)]
pub(crate) struct Seen {
    last: Mutex<Option<(Instant, Vec<Value>)>>,
    /// Held while it is looked, also when nobody waits for it any more: a disk
    /// that does not answer holds up one thread and not all.
    looking: Arc<tokio::sync::Mutex<()>>,
}

impl Seen {
    fn last(&self) -> std::sync::MutexGuard<'_, Option<(Instant, Vec<Value>)>> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn forget(&self) {
        *self.last() = None;
    }

    /// What was found, unless that is too long ago.
    fn told(&self) -> Option<Vec<Value>> {
        let last = self.last();
        let (at, told) = last.as_ref()?;
        (at.elapsed() < SEEN_FOR).then(|| told.clone())
    }
}

fn warning(code: &str, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn check_failed() -> Vec<Value> {
    let message = "Database backup health check failed.";
    vec![warning("database_backup_check_failed", message)]
}

/// What is wrong with the copies of this database.
fn warnings(settings: &BackupSettings, id: &str) -> Vec<Value> {
    let now = now();
    let mut warnings = match copies_in(&settings.dir, id).map(|all| last_of(all, now)) {
        Err(_) => check_failed(),
        Ok(None) => vec![warning(
            "database_backup_missing",
            "No recent database backup was found.",
        )],
        Ok(Some(at)) => {
            let hours = i64::try_from(settings.max_age_hours).unwrap_or(i64::MAX);
            let is_stale = (now - at).whole_hours() >= hours;
            let stale = || warning("database_backup_stale", "Latest database backup is stale.");
            is_stale.then(stale).into_iter().collect()
        }
    };
    let mut alerts = vec![settings.dir.join(ALERT)];
    if let Some(above) = settings.dir.parent() {
        alerts.extend([above.join("health").join(ALERT), above.join(ALERT)]);
    }
    alerts.extend(settings.alert_file.clone());
    if alerts.iter().any(|path| path.exists()) {
        warnings.push(warning(
            "database_backup_last_failure",
            "Database backup failure marker is present.",
        ));
    }
    warnings
}

async fn look(state: &AppState) -> Result<Vec<Value>, ApiError> {
    let looking = state.copies_seen.looking.clone().lock_owned().await;
    // Somebody else looked meanwhile.
    if let Some(told) = state.copies_seen.told() {
        return Ok(told);
    }
    let id = short_id(state).await?;
    let (settings, seen) = (state.config.backups.clone(), state.copies_seen.clone());
    blocking(move || {
        let _looking = looking;
        let told = warnings(&settings, &id);
        *seen.last() = Some((Instant::now(), told.clone()));
        Ok(told)
    })
    .await
}

/// How it is with the copies, for everybody: not where they are. None when
/// none are made.
pub(crate) async fn health(state: &AppState) -> Option<Value> {
    let settings = &state.config.backups;
    if !settings.enabled || state.config.cloud_managed || !state.store.sqlite {
        return None;
    }
    let warnings = match state.copies_seen.told() {
        Some(told) => told,
        None => match tokio::time::timeout(ANSWERS_IN, look(state)).await {
            Ok(Ok(told)) => told,
            Ok(Err(_)) | Err(_) => check_failed(),
        },
    };
    let status = if warnings.is_empty() { "ok" } else { "warning" };
    Some(json!({ "enabled": true, "status": status, "warnings": warnings }))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use axum::extract::State;
    use time::macros::datetime;

    use super::*;
    use crate::auth::{Actor, BoardSource};
    use crate::routes_database_backups::copy_now;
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
        let w = World::with_a_file().await;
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
        let id = w.state.store.database_id().await.unwrap();
        assert_eq!(check_copy(&back, &id).await.unwrap(), Ok(()));
        assert!(check_copy(&back, "another").await.unwrap().is_err());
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
        let w = World::with_a_file().await;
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
        let admin = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        for _ in 0..2 {
            let made = copy_now(State(w.state.clone()), admin.clone()).await;
            assert_eq!(made.unwrap().0, StatusCode::CREATED);
        }
        let mut cloud = w.state.clone();
        cloud.config.cloud_managed = true;
        let refused = copy_now(State(cloud), admin).await.unwrap_err();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let dir = &w.state.config.backups.dir;
        assert_eq!(names(dir).len(), 2);
        assert_eq!(health(&w.state).await.unwrap()["status"], "ok");
        std::fs::write(dir.join(ALERT), "no").unwrap();
        assert_eq!(health(&w.state).await.unwrap()["status"], "ok");
        // It is looked again after a while.
        w.state.copies_seen.forget();
        let told = health(&w.state).await.unwrap();
        assert_eq!(told["warnings"][0]["code"], "database_backup_last_failure");
    }

    /// SQLite writes nothing when the database is only in memory, and says that
    /// all went well.
    #[tokio::test]
    async fn an_empty_copy_does_not_count() {
        let w = World::new().await;
        let old = put(&w, now() - time::Duration::days(400)).await;
        let why = copy(&w.state, Trigger::Manual).await.unwrap_err();
        assert!(why.to_string().contains("of which database"), "{why}");
        assert_eq!(names(&w.state.config.backups.dir), [old]);
    }

    /// Put a copy of this database there that was made then.
    async fn put(w: &World, at: OffsetDateTime) -> String {
        let name = name_of(&short_id(&w.state).await.unwrap(), at) + ENDING;
        std::fs::create_dir_all(&w.state.config.backups.dir).unwrap();
        std::fs::write(w.state.config.backups.dir.join(&name), "a copy").unwrap();
        name
    }

    #[tokio::test]
    async fn old_copies_go_and_others_stay() {
        let w = World::with_a_file().await;
        let dir = w.state.config.backups.dir.clone();
        let old = now() - time::Duration::days(400);
        let mut ours = Vec::new();
        for days in 0..4 {
            ours.push(put(&w, old + time::Duration::days(days)).await);
        }
        let part = File::create(dir.join(".paperclip-copy-left")).unwrap();
        part.set_modified(SystemTime::now() - 2 * LEFT_AFTER)
            .unwrap();
        std::fs::create_dir(dir.join(".paperclip-copy-folder")).unwrap();
        let empty = File::create(dir.join(put(&w, old).await)).unwrap();
        empty
            .set_modified(SystemTime::now() - 2 * LEFT_AFTER)
            .unwrap();
        let others = [
            // Of the original, of a person, and of another database.
            "paperclip-20250101-000000.sql.gz",
            "paperclip-before-upgrade.sqlite.gz",
            "paperclip-20250101-000000.sqlite.gz",
            "paperclip-0123456789ab-20250101-000000.sqlite.gz",
            "mine.sqlite.gz",
        ];
        for name in others {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let told = copy(&w.state, Trigger::Manual).await.unwrap();
        // The new one is of one day, and two others stay.
        assert_eq!(told["prunedCount"], 1);
        let left = names(&dir);
        assert_eq!(left.len(), 1 + 2 + 1 + others.len(), "{left:?}");
        for name in others.into_iter().chain([&*ours[2], &*ours[3]]) {
            assert!(left.contains(&name.to_owned()), "{name} of {left:?}");
        }
    }

    #[tokio::test]
    async fn a_clock_that_was_wrong_does_not_have_it_copied_again_and_again() {
        let w = World::with_a_file().await;
        let ahead = put(&w, now() + time::Duration::days(2)).await;
        let told = health(&w.state).await.unwrap();
        assert_eq!(told["warnings"][0]["code"], "database_backup_missing");
        assert!(copy_if_due(&w.state).await.unwrap());
        assert!(!copy_if_due(&w.state).await.unwrap());
        let left = names(&w.state.config.backups.dir);
        assert!(left.len() == 2 && left.contains(&ahead), "{left:?}");
        assert_eq!(health(&w.state).await.unwrap()["status"], "ok");
    }

    #[tokio::test]
    async fn each_database_has_its_own_copies_in_one_folder() {
        let (one, other) = (World::with_a_file().await, World::with_a_file().await);
        let mut other = other.state.clone();
        other.config.backups.dir = one.state.config.backups.dir.clone();
        assert!(copy_if_due(&one.state).await.unwrap());
        let told = health(&other).await.unwrap();
        assert_eq!(told["warnings"][0]["code"], "database_backup_missing");
        assert!(copy_if_due(&other).await.unwrap());
        assert_eq!(names(&other.config.backups.dir).len(), 2);
        // Two that are made at once have others, too, also in short.
        let (a, b) = (World::new().await, World::new().await);
        let ids = tokio::join!(short_id(&a.state), short_id(&b.state));
        assert_ne!(ids.0.unwrap(), ids.1.unwrap());
        // It is the same database wherever it lies.
        let id = one.state.store.database_id().await.unwrap();
        assert_eq!(one.state.store.database_id().await.unwrap(), id);
        assert_ne!(other.store.database_id().await.unwrap(), id);
    }

    #[tokio::test]
    async fn no_copy_goes_where_all_can_write() {
        let w = World::with_a_file().await;
        let old = put(&w, now() - time::Duration::days(400)).await;
        let dir = &w.state.config.backups.dir;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(copy(&w.state, Trigger::Manual).await.is_err());
        assert_eq!(names(dir), [old]);
    }

    #[test]
    fn only_the_whole_name_is_that_of_a_copy() {
        let at = datetime!(2026-02-28 23:59:58 UTC);
        let name = name_of("0123456789ab", at);
        assert_eq!(name, "paperclip-0123456789ab-20260228-235958");
        let read = |rest: &str| made_at(&format!("{name}{rest}"), "0123456789ab");
        assert_eq!(read(ENDING), Some(at));
        let second = format!("-{}{ENDING}", "a".repeat(32));
        assert_eq!(read(&second), Some(at));
        for rest in ["", "-x.sqlite.gz", "0.sqlite.gz", ".sql.gz", "-é.sqlite.gz"] {
            assert_eq!(read(rest), None, "{rest}");
        }
        for when in [
            "20260230-000000",
            "20260101-240000",
            "2026010-1000000",
            "é260101-000000",
        ] {
            let name = format!("paperclip-0123456789ab-{when}{ENDING}");
            assert_eq!(made_at(&name, "0123456789ab"), None, "{when}");
        }
        assert_eq!(made_at(&format!("{name}{ENDING}"), "ba9876543210"), None);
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
        // A clock that jumped by years does not take all of them.
        let given = all.iter().map(|(at, _)| (path(at), *at)).collect();
        let gone = kept.gone(given, datetime!(2030-01-01 00:00 UTC));
        assert_eq!(gone.len(), all.len() - LEAST_DAYS);
        assert!(!gone.contains(&path(&all[0].0)));
        // Those of a clock that was ahead do not take their places.
        let ahead = [1, 2, 3].map(|days| now + time::Duration::days(days));
        let old = now - time::Duration::days(400);
        let given = ahead.iter().chain([&old]).map(|at| (path(at), *at));
        assert!(kept.gone(given.collect(), now).is_empty());
        let january = datetime!(2026-01-10 12:00 UTC);
        let first = kept.first_month(january);
        assert_eq!(first, time::macros::date!(2025 - 12 - 01));
    }
}
