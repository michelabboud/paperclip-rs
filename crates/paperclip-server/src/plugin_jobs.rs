//! W3-39 plugin job scheduler: hand-ported TS cron
//! (`server/src/services/cron.ts`) + poll-tick dispatch over
//! the generic `PluginManager::call` substrate (TS
//! `plugin-job-scheduler.ts`).
//!
//! Live: declaration sync hooks (disk-start, enable, boot),
//! 30s tick, manual trigger dispatch, `runJob` execution +
//! settlement. Deferred loudly (plan Q8): deadline-work
//! wakeups + `plugin-schedules` outbox, cross-restart
//! settlement replay, unregister cancel sweep, idle
//! projection, coordinator bus sync.
//!
//! The cron port intentionally differs from
//! `services::routines` cron: TS plugin cron requires
//! day-of-month AND day-of-week to match (routines uses the
//! Vixie OR rule) and bounds dow to 0..=6 (no 7=Sunday).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paperclip_db::{PluginJobDeclaration, PluginJobRow, Store};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::plugin_worker::PluginManager;
use crate::services::task_drain::TaskDrain;

// -- time helpers -----------------------------------------------------------

pub fn fmt_iso(value: OffsetDateTime) -> String {
    value.format(&Rfc3339).unwrap_or_default()
}

pub fn parse_iso(text: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text, &Rfc3339).ok()
}

fn now_utc() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

// -- cron (TS cron.ts port) -------------------------------------------------

struct FieldSpec {
    min: i64,
    max: i64,
    name: &'static str,
}

const FIELD_SPECS: [FieldSpec; 5] = [
    FieldSpec {
        min: 0,
        max: 59,
        name: "minute",
    },
    FieldSpec {
        min: 0,
        max: 23,
        name: "hour",
    },
    FieldSpec {
        min: 1,
        max: 31,
        name: "day of month",
    },
    FieldSpec {
        min: 1,
        max: 12,
        name: "month",
    },
    FieldSpec {
        min: 0,
        max: 6,
        name: "day of week",
    },
];

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCron {
    pub minutes: Vec<i64>,
    pub hours: Vec<i64>,
    pub days_of_month: Vec<i64>,
    pub months: Vec<i64>,
    pub days_of_week: Vec<i64>,
}

/// JS `parseInt(s, 10)` prefix semantics: optional sign, then
/// the longest digit run; `None` when no digits (NaN).
fn parse_int_prefix(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let mut idx = 0;
    let mut negative = false;
    if idx < bytes.len() && (bytes[idx] == b'+' || bytes[idx] == b'-') {
        negative = bytes[idx] == b'-';
        idx += 1;
    }
    let start = idx;
    let mut value: i64 = 0;
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        value = value
            .saturating_mul(10)
            .saturating_add(i64::from(bytes[idx] - b'0'));
        idx += 1;
    }
    if idx == start {
        return None;
    }
    Some(if negative { -value } else { value })
}

fn validate_bounds(value: i64, spec: &FieldSpec) -> Result<(), String> {
    if value < spec.min || value > spec.max {
        return Err(format!(
            "Value {value} out of range [{}\u{2013}{}] for cron {} field",
            spec.min, spec.max, spec.name
        ));
    }
    Ok(())
}

fn parse_field(token: &str, spec: &FieldSpec) -> Result<Vec<i64>, String> {
    let mut values: Vec<i64> = Vec::new();
    let push = |v: i64, values: &mut Vec<i64>| {
        if !values.contains(&v) {
            values.push(v);
        }
    };
    for part in token.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err(format!("Empty element in cron {} field", spec.name));
        }
        if let Some(slash) = trimmed.find('/') {
            let base = &trimmed[..slash];
            let step_str = &trimmed[slash + 1..];
            let step = parse_int_prefix(step_str)
                .filter(|s| *s > 0)
                .ok_or_else(|| {
                    format!("Invalid step \"{step_str}\" in cron {} field", spec.name)
                })?;
            let (range_start, range_end) = if base == "*" {
                (spec.min, spec.max)
            } else if base.contains('-') {
                let pieces: Vec<&str> = base.split('-').collect();
                let a = parse_int_prefix(pieces[0]).ok_or_else(|| {
                    format!("Invalid range \"{base}\" in cron {} field", spec.name)
                })?;
                let b =
                    parse_int_prefix(pieces.get(1).copied().unwrap_or("")).ok_or_else(|| {
                        format!("Invalid range \"{base}\" in cron {} field", spec.name)
                    })?;
                (a, b)
            } else {
                let start = parse_int_prefix(base).ok_or_else(|| {
                    format!("Invalid start \"{base}\" in cron {} field", spec.name)
                })?;
                (start, spec.max)
            };
            validate_bounds(range_start, spec)?;
            validate_bounds(range_end, spec)?;
            let mut i = range_start;
            while i <= range_end {
                push(i, &mut values);
                i += step;
            }
            continue;
        }
        if trimmed.contains('-') {
            let pieces: Vec<&str> = trimmed.split('-').collect();
            let a = parse_int_prefix(pieces[0]).ok_or_else(|| {
                format!("Invalid range \"{trimmed}\" in cron {} field", spec.name)
            })?;
            let b = parse_int_prefix(pieces.get(1).copied().unwrap_or("")).ok_or_else(|| {
                format!("Invalid range \"{trimmed}\" in cron {} field", spec.name)
            })?;
            validate_bounds(a, spec)?;
            validate_bounds(b, spec)?;
            if a > b {
                return Err(format!(
                    "Invalid range {a}-{b} in cron {} field (start > end)",
                    spec.name
                ));
            }
            for i in a..=b {
                push(i, &mut values);
            }
            continue;
        }
        if trimmed == "*" {
            for i in spec.min..=spec.max {
                push(i, &mut values);
            }
            continue;
        }
        let val = parse_int_prefix(trimmed)
            .ok_or_else(|| format!("Invalid value \"{trimmed}\" in cron {} field", spec.name))?;
        validate_bounds(val, spec)?;
        push(val, &mut values);
    }
    if values.is_empty() {
        return Err(format!("Empty result for cron {} field", spec.name));
    }
    values.sort_unstable();
    Ok(values)
}

pub fn parse_cron(expression: &str) -> Result<ParsedCron, String> {
    let trimmed = expression.trim();
    if trimmed.is_empty() {
        return Err("Cron expression must not be empty".to_owned());
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() != 5 {
        return Err(format!(
            "Cron expression must have exactly 5 fields, got {}: \"{trimmed}\"",
            tokens.len()
        ));
    }
    Ok(ParsedCron {
        minutes: parse_field(tokens[0], &FIELD_SPECS[0])?,
        hours: parse_field(tokens[1], &FIELD_SPECS[1])?,
        days_of_month: parse_field(tokens[2], &FIELD_SPECS[2])?,
        months: parse_field(tokens[3], &FIELD_SPECS[3])?,
        days_of_week: parse_field(tokens[4], &FIELD_SPECS[4])?,
    })
}

/// TS `validateCron`: `None` when valid, else the error text.
pub fn validate_cron(expression: &str) -> Option<String> {
    parse_cron(expression).err()
}

/// TS `nextCronTick`: first minute strictly after `after`
/// matching all fields (day-of-month AND day-of-week), search
/// capped at 4*366 days of minutes. Result minute-aligned UTC.
pub fn next_cron_tick(cron: &ParsedCron, after: OffsetDateTime) -> Option<OffsetDateTime> {
    let start = after.to_offset(time::UtcOffset::UTC);
    let mut candidate =
        start.replace_second(0).ok()?.replace_nanosecond(0).ok()? + time::Duration::minutes(1);
    let max_iterations = 4 * 366 * 24 * 60;
    for _ in 0..max_iterations {
        let matches = cron.months.contains(&(candidate.month() as i64))
            && cron.days_of_month.contains(&i64::from(candidate.day()))
            && cron
                .days_of_week
                .contains(&(candidate.weekday().number_from_sunday() as i64 - 1))
            && cron.hours.contains(&i64::from(candidate.hour()))
            && cron.minutes.contains(&i64::from(candidate.minute()));
        if matches {
            return Some(candidate);
        }
        candidate += time::Duration::minutes(1);
    }
    None
}

pub fn next_cron_from_expression(
    expression: &str,
    after: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let cron = parse_cron(expression).ok()?;
    next_cron_tick(&cron, after)
}

/// TS scheduler `nextCron`: empty or invalid schedule -> None.
fn next_cron(schedule: &str, now: OffsetDateTime) -> Option<OffsetDateTime> {
    if schedule.is_empty() || validate_cron(schedule).is_some() {
        return None;
    }
    next_cron_from_expression(schedule, now)
}

// -- manifest declarations --------------------------------------------------

/// Typed `{jobKey, schedule?}` declarations from a manifest
/// `jobs` array (W3-39 Q6; TS `PluginJobDeclaration`,
/// packages/shared). Items without a string `jobKey` skipped.
pub fn declarations_from_jobs_array(jobs: &[Value]) -> Vec<PluginJobDeclaration> {
    jobs.iter()
        .filter_map(|job| {
            let job_key = job.get("jobKey")?.as_str()?.to_owned();
            Some(PluginJobDeclaration {
                job_key,
                schedule: job
                    .get("schedule")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

pub fn declarations_from_manifest_json(manifest_json: &str) -> Vec<PluginJobDeclaration> {
    let parsed: Value = match serde_json::from_str(manifest_json) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    match parsed.get("jobs").and_then(Value::as_array) {
        Some(jobs) => declarations_from_jobs_array(jobs),
        None => Vec::new(),
    }
}

pub fn declarations_from_manifest(
    manifest: &crate::plugin_host::PluginManifest,
) -> Vec<PluginJobDeclaration> {
    declarations_from_jobs_array(&manifest.jobs)
}

// -- scheduler ---------------------------------------------------------------

pub const MAX_CONCURRENT_JOBS: usize = 10;
pub const JOB_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone)]
pub struct TriggeredJob {
    pub run_id: Uuid,
    pub job_id: Uuid,
}

/// TS `createPluginJobScheduler` subset (Q7/Q8): in-memory
/// active-set reservation replaces TS activeJobs +
/// pendingSettlements (settlement persistence retry across
/// restart deferred loudly). Tick/trigger take the manager
/// per call so tests can swap `AppState.plugins`.
pub struct PluginJobScheduler {
    store: Store,
    active: Mutex<HashSet<Uuid>>,
}

impl PluginJobScheduler {
    pub fn new(store: Store) -> Arc<Self> {
        Arc::new(Self {
            store,
            active: Mutex::new(HashSet::new()),
        })
    }

    fn active_contains(&self, job_id: Uuid) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&job_id)
    }

    fn active_len(&self) -> usize {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn reserve(&self, job_id: Uuid) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id)
    }

    fn release(&self, job_id: Uuid) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
    }

    /// Test/diagnostic snapshot of reserved job ids.
    pub fn active_job_ids(&self) -> Vec<Uuid> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect()
    }

    async fn plugin_key_for(&self, plugin_id: Uuid) -> Option<String> {
        self.store
            .get_plugin_by_id(plugin_id)
            .await
            .ok()
            .flatten()
            .map(|row| row.plugin_key)
    }

    /// Shared dispatch boundary (TS `dispatch`): reserve ->
    /// transactional re-checks -> createRun queued -> spawn
    /// execute. Schedule triggers park quietly (`Ok(None)`);
    /// manual contention errors with TS messages.
    async fn dispatch(
        self: &Arc<Self>,
        plugins: &Arc<PluginManager>,
        job: &PluginJobRow,
        trigger: &str,
    ) -> Result<Option<Uuid>, String> {
        if self.active_contains(job.id) {
            if trigger != "schedule" {
                return Err(format!("Job \"{}\" is already running", job.job_key));
            }
            return Ok(None);
        }
        if trigger == "schedule" && self.active_len() >= MAX_CONCURRENT_JOBS {
            return Ok(None);
        }
        if !self.reserve(job.id) {
            if trigger != "schedule" {
                return Err(format!("Job \"{}\" is already running", job.job_key));
            }
            return Ok(None);
        }
        let dispatched = self.dispatch_reserved(plugins, job, trigger).await;
        match dispatched {
            Ok(Some(run_id)) => Ok(Some(run_id)),
            Ok(None) => {
                self.release(job.id);
                if trigger != "schedule" {
                    return Err(format!("Job \"{}\" is no longer available", job.job_key));
                }
                Ok(None)
            }
            Err(err) => {
                self.release(job.id);
                Err(err)
            }
        }
    }

    async fn dispatch_reserved(
        self: &Arc<Self>,
        plugins: &Arc<PluginManager>,
        job: &PluginJobRow,
        trigger: &str,
    ) -> Result<Option<Uuid>, String> {
        let current = self
            .store
            .get_job_by_id(job.id)
            .await
            .map_err(|e| e.to_string())?;
        let Some(current) = current else {
            return Ok(None);
        };
        if current.status != "active" {
            return Ok(None);
        }
        let Some(plugin_key) = self.plugin_key_for(job.plugin_id).await else {
            return Ok(None);
        };
        if !plugins.is_running(&plugin_key).await {
            return Ok(None);
        }
        if trigger == "schedule"
            && (current.schedule != job.schedule || current.next_run_at != job.next_run_at)
        {
            return Ok(None);
        }
        let outstanding = self
            .store
            .count_outstanding_plugin_job_runs(job.id)
            .await
            .map_err(|e| e.to_string())?;
        if outstanding > 0 {
            return Ok(None);
        }
        let run = self
            .store
            .create_plugin_job_run(job.id, job.plugin_id, None, trigger)
            .await
            .map_err(|e| e.to_string())?;
        let scheduler = Arc::clone(self);
        let plugins = Arc::clone(plugins);
        let job_snapshot = job.clone();
        let run_id = run.id;
        let plugin_key_snapshot = plugin_key.clone();
        let trigger_owned = trigger.to_owned();
        tokio::spawn(async move {
            scheduler
                .execute(
                    &plugins,
                    &plugin_key_snapshot,
                    &job_snapshot,
                    run_id,
                    trigger_owned,
                )
                .await;
        });
        Ok(Some(run_id))
    }

    /// Execute one reserved run (TS `execute`): mark running,
    /// `runJob` RPC (5min), settle, advance schedule pointers
    /// for `schedule` triggers whose snapshot still matches.
    async fn execute(
        &self,
        plugins: &PluginManager,
        plugin_key: &str,
        job: &PluginJobRow,
        run_id: Uuid,
        trigger: String,
    ) {
        let started = Instant::now();
        let mut error: Option<String> = None;
        if let Err(err) = self.store.mark_plugin_job_run_running(run_id).await {
            error = Some(err.to_string());
        } else {
            let scheduled_at = if trigger == "schedule" {
                job.next_run_at
                    .clone()
                    .unwrap_or_else(|| fmt_iso(now_utc()))
            } else {
                fmt_iso(now_utc())
            };
            let params = json!({
                "job": {
                    "jobKey": job.job_key,
                    "runId": run_id.to_string(),
                    "trigger": trigger,
                    "scheduledAt": scheduled_at,
                }
            });
            match plugins
                .call(plugin_key, None, "runJob", params, Some(JOB_TIMEOUT))
                .await
            {
                Ok(_) => {}
                Err(err) => {
                    tracing::error!(job_id = %job.id, run_id = %run_id, error = %err, "plugin job failed");
                    // TS stores the RPC error's message (the
                    // worker-supplied text), not a wrapped form.
                    error = Some(match &err {
                        crate::plugin_worker::PluginError::Rpc { message, .. } => message.clone(),
                        other => other.to_string(),
                    });
                }
            }
        }
        let finished_at = now_utc();
        let duration_ms = started.elapsed().as_millis() as i64;
        let status = if error.is_none() {
            "succeeded"
        } else {
            "failed"
        };
        if let Err(err) = self
            .store
            .complete_plugin_job_run(run_id, status, error.as_deref(), Some(duration_ms))
            .await
        {
            tracing::error!(job_id = %job.id, run_id = %run_id, error = %err, "plugin job settlement failed");
        }
        if trigger == "schedule"
            && let Ok(Some(current)) = self.store.get_job_by_id(job.id).await
            && current.schedule == job.schedule
            && current.next_run_at == job.next_run_at
        {
            let next = next_cron(&current.schedule, finished_at);
            if let Err(err) = self
                .store
                .update_run_timestamps(
                    job.id,
                    &fmt_iso(finished_at),
                    next.as_ref().map(|d| fmt_iso(*d)).as_deref(),
                )
                .await
            {
                tracing::error!(job_id = %job.id, error = %err, "plugin job schedule advance failed");
            }
        }
        self.release(job.id);
    }
}

impl PluginJobScheduler {
    /// One scheduler pass (TS `refresh` subset, Q7):
    /// outstanding settlements are synchronous in this port
    /// (no pending settlement map); load active jobs of ready
    /// plugins, keep worker-running + valid cron + no
    /// outstanding run, persist missing `nextRunAt`, dispatch
    /// due jobs through the shared reservation boundary.
    pub async fn tick(self: &Arc<Self>, plugins: &Arc<PluginManager>, now: OffsetDateTime) {
        let jobs = match self.store.list_active_jobs_for_ready_plugins().await {
            Ok(jobs) => jobs,
            Err(err) => {
                tracing::error!(error = %err, "plugin job tick load failed");
                return;
            }
        };
        let mut running_cache: std::collections::HashMap<Uuid, bool> =
            std::collections::HashMap::new();
        for job in &jobs {
            if self.active_contains(job.id) {
                continue;
            }
            if job.schedule.is_empty() || validate_cron(&job.schedule).is_some() {
                continue;
            }
            let running = match running_cache.get(&job.plugin_id) {
                Some(flag) => *flag,
                None => {
                    let flag = match self.plugin_key_for(job.plugin_id).await {
                        Some(key) => plugins.is_running(&key).await,
                        None => false,
                    };
                    running_cache.insert(job.plugin_id, flag);
                    flag
                }
            };
            if !running {
                continue;
            }
            let outstanding = match self.store.count_outstanding_plugin_job_runs(job.id).await {
                Ok(count) => count,
                Err(err) => {
                    tracing::error!(job_id = %job.id, error = %err, "plugin job outstanding check failed");
                    continue;
                }
            };
            if outstanding > 0 {
                continue;
            }
            let mut job = job.clone();
            if job.next_run_at.is_none() {
                let Some(deadline) = next_cron(&job.schedule, now) else {
                    continue;
                };
                match self.store.get_job_by_id(job.id).await {
                    Ok(Some(current))
                        if current.next_run_at.is_none()
                            && current.schedule == job.schedule
                            && current.status == "active" =>
                    {
                        let last = current
                            .last_run_at
                            .clone()
                            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
                        let deadline_iso = fmt_iso(deadline);
                        if let Err(err) = self
                            .store
                            .update_run_timestamps(job.id, &last, Some(&deadline_iso))
                            .await
                        {
                            tracing::error!(job_id = %job.id, error = %err, "plugin job nextRunAt persist failed");
                            continue;
                        }
                        job.next_run_at = Some(deadline_iso);
                    }
                    Ok(_) => continue,
                    Err(err) => {
                        tracing::error!(job_id = %job.id, error = %err, "plugin job reload failed");
                        continue;
                    }
                }
            }
            let Some(next_text) = job.next_run_at.clone() else {
                continue;
            };
            let due = parse_iso(&next_text).is_some_and(|at| at <= now);
            if due
                && self.active_len() < MAX_CONCURRENT_JOBS
                && let Err(err) = self.dispatch(plugins, &job, "schedule").await
            {
                tracing::error!(job_id = %job.id, error = %err, "plugin job dispatch failed");
            }
        }
    }

    /// Manual trigger (TS `triggerJob`, Q9): TS error strings
    /// verbatim; route maps any error to 400.
    pub async fn trigger_job(
        self: &Arc<Self>,
        plugins: &Arc<PluginManager>,
        job_id: Uuid,
    ) -> Result<TriggeredJob, String> {
        let job = self
            .store
            .get_job_by_id(job_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Job not found: {job_id}"))?;
        if job.status != "active" {
            return Err(format!(
                "Job \"{}\" is not active (status: {})",
                job.job_key, job.status
            ));
        }
        if self.active_contains(job.id) {
            return Err(format!("Job \"{}\" is already running", job.job_key));
        }
        let outstanding = self
            .store
            .count_outstanding_plugin_job_runs(job.id)
            .await
            .map_err(|e| e.to_string())?;
        if outstanding > 0 {
            return Err(format!(
                "Job \"{}\" already has a running execution",
                job.job_key
            ));
        }
        let running = match self.plugin_key_for(job.plugin_id).await {
            Some(key) => plugins.is_running(&key).await,
            None => false,
        };
        if !running {
            return Err(format!(
                "Worker for plugin \"{}\" is not running",
                job.plugin_id
            ));
        }
        let run_id = self
            .dispatch(plugins, &job, "manual")
            .await?
            .ok_or_else(|| format!("Job \"{}\" is no longer available", job.job_key))?;
        Ok(TriggeredJob {
            run_id,
            job_id: job.id,
        })
    }
}

/// 30s poll ticker (TS `tickIntervalMs` default), spawned from
/// `main.rs` like the routines ticker; aborted on shutdown.
pub fn spawn_ticker(
    scheduler: Arc<PluginJobScheduler>,
    plugins: Arc<PluginManager>,
    drain: TaskDrain,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    let interval = interval.max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await;
            let Some(_under_way) = drain.planned() else {
                continue;
            };
            scheduler.tick(&plugins, now_utc()).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::NewPlugin;
    use std::path::{Path, PathBuf};

    fn dt(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &Rfc3339).expect("test timestamp")
    }

    #[test]
    fn cron_validation_pins() {
        assert_eq!(
            validate_cron(""),
            Some("Cron expression must not be empty".to_owned())
        );
        assert_eq!(
            validate_cron("0 * * *"),
            Some("Cron expression must have exactly 5 fields, got 4: \"0 * * *\"".to_owned())
        );
        assert_eq!(
            validate_cron("60 * * * *"),
            Some("Value 60 out of range [0\u{2013}59] for cron minute field".to_owned())
        );
        assert_eq!(
            validate_cron("*/0 * * * *"),
            Some("Invalid step \"0\" in cron minute field".to_owned())
        );
        assert_eq!(
            validate_cron("5-1 * * * *"),
            Some("Invalid range 5-1 in cron minute field (start > end)".to_owned())
        );
        assert!(validate_cron("*/15 9-17 1,15 * 1-5").is_none());
        assert!(
            validate_cron("0 0 * * 7").is_some(),
            "dow 7 out of range (TS)"
        );
    }

    #[test]
    fn cron_next_tick_pins() {
        let next =
            |expr: &str, after: &str| next_cron_from_expression(expr, dt(after)).map(fmt_iso);
        assert_eq!(
            next("0 * * * *", "2026-01-01T10:15:00Z").as_deref(),
            Some("2026-01-01T11:00:00Z")
        );
        assert_eq!(
            next("*/30 * * * *", "2026-01-01T10:15:00Z").as_deref(),
            Some("2026-01-01T10:30:00Z")
        );
        // DOM and DOW both must match: Friday the 13th.
        // 2026-02-13 is a Friday; 2026-01-13 is a Tuesday.
        assert_eq!(
            next("0 0 13 * 5", "2026-01-01T00:00:00Z").as_deref(),
            Some("2026-02-13T00:00:00Z")
        );
        // Feb 29 within the 4-year search window.
        assert_eq!(
            next("0 0 29 2 *", "2025-01-01T00:00:00Z").as_deref(),
            Some("2028-02-29T00:00:00Z")
        );
        // Impossible schedule: Feb 31 never fires.
        assert_eq!(next("0 0 31 2 *", "2026-01-01T00:00:00Z"), None);
        // Strictly after: exact match moves to next minute window.
        assert_eq!(
            next("15 10 * * *", "2026-01-01T10:15:00Z").as_deref(),
            Some("2026-01-02T10:15:00Z")
        );
    }

    fn write_fake_worker(parent: &Path) -> PathBuf {
        let root = parent.join("acme.jobs");
        std::fs::create_dir_all(&root).expect("plugin root");
        let script = root.join("worker.py");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "method" not in msg:
        continue
    m = msg.get("method"); mid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True, "supportedMethods": ["initialize", "health", "shutdown", "runJob"]}}), flush=True)
    elif m == "runJob":
        params = msg.get("params", {}) or {}
        job = params.get("job", {}) or {}
        if job.get("jobKey") == "boom":
            print(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32001, "message": "job boom"}}), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True, "echo": params}}), flush=True)
    elif m == "shutdown":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
        break
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}}), flush=True)
"#,
        )
        .expect("worker script");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let manifest = json!({
            "id": "acme.jobs",
            "apiVersion": 1,
            "capabilities": [],
            "entrypoints": { "worker": "worker.py" },
            "apiRoutes": true,
            "jobs": [
                { "jobKey": "nightly", "schedule": "*/30 * * * *" },
                { "jobKey": "boom", "schedule": "*/30 * * * *" },
                { "jobKey": "manualonly" }
            ]
        });
        std::fs::write(
            root.join("manifest.json"),
            serde_json::to_string(&manifest).expect("manifest json"),
        )
        .expect("manifest file");
        root
    }

    async fn setup() -> (
        Store,
        Arc<PluginManager>,
        Arc<PluginJobScheduler>,
        Uuid,
        PathBuf,
    ) {
        let store = Store::connect_memory().await.expect("memory store");
        let row = store
            .install_plugin(&NewPlugin {
                plugin_key: "acme.jobs".to_owned(),
                package_name: "acme.jobs".to_owned(),
                version: "1.0.0".to_owned(),
                api_version: 1,
                categories_json: "[]".to_owned(),
                manifest_json: "{}".to_owned(),
                package_path: None,
            })
            .await
            .expect("seed plugin");
        store
            .update_plugin_status(row.id, "ready", None)
            .await
            .expect("ready");
        let dir = std::env::temp_dir().join(format!(
            "paperclip-jobs-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        write_fake_worker(&dir);
        let manager = Arc::new(PluginManager::new_with_store(
            Some(dir.clone()),
            Some(store.clone()),
        ));
        let scheduler = PluginJobScheduler::new(store.clone());
        (store, manager, scheduler, row.id, dir)
    }

    async fn wait_settled(store: &Store, run_id: Uuid) -> paperclip_db::PluginJobRunRow {
        for _ in 0..100 {
            let run = store
                .get_plugin_job_run_by_id(run_id)
                .await
                .expect("run")
                .expect("run row");
            if matches!(run.status.as_str(), "succeeded" | "failed" | "cancelled") {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("run {run_id} never settled");
    }

    #[tokio::test]
    async fn tick_computes_next_and_dispatches_due() {
        let (store, manager, scheduler, plugin_id, dir) = setup().await;
        manager.start("acme.jobs").await.expect("start");
        // Disk-start sync hook populated declarations.
        let jobs = store.list_jobs(plugin_id, None).await.expect("jobs");
        assert_eq!(jobs.len(), 3, "start syncs manifest jobs: {jobs:?}");
        let nightly = jobs
            .iter()
            .find(|j| j.job_key == "nightly")
            .expect("nightly")
            .clone();
        let manualonly = jobs
            .iter()
            .find(|j| j.job_key == "manualonly")
            .expect("manualonly")
            .clone();

        // Tick 1: compute nextRunAt only (not yet due).
        scheduler.tick(&manager, dt("2026-01-01T10:15:00Z")).await;
        let after = store
            .get_job_by_id(nightly.id)
            .await
            .expect("get")
            .expect("job");
        assert_eq!(after.next_run_at.as_deref(), Some("2026-01-01T10:30:00Z"));
        assert_eq!(
            after.last_run_at.as_deref(),
            Some("1970-01-01T00:00:00Z"),
            "TS epoch fallback"
        );
        let manual = store
            .get_job_by_id(manualonly.id)
            .await
            .expect("get")
            .expect("job");
        assert_eq!(manual.next_run_at, None, "manual-only stays quiet");
        assert!(
            store
                .list_plugin_job_runs_by_job(nightly.id, 10, None)
                .await
                .expect("runs")
                .is_empty()
        );

        // Tick 2 at due time: dispatch + settle + advance.
        scheduler.tick(&manager, dt("2026-01-01T10:30:00Z")).await;
        let runs = store
            .list_plugin_job_runs_by_job(nightly.id, 10, None)
            .await
            .expect("runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].trigger, "schedule");
        let settled = wait_settled(&store, runs[0].id).await;
        assert_eq!(settled.status, "succeeded", "run: {settled:?}");
        assert!(settled.duration_ms.is_some());
        let advanced = store
            .get_job_by_id(nightly.id)
            .await
            .expect("get")
            .expect("job");
        assert!(
            advanced.next_run_at.as_deref() > Some("2026-01-01T10:30:00Z"),
            "nextRunAt advanced past due: {:?}",
            advanced.next_run_at
        );
        assert!(advanced.last_run_at.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tick_parks_without_worker_and_failed_run_advances() {
        let (store, manager, scheduler, plugin_id, dir) = setup().await;
        store
            .sync_job_declarations(
                plugin_id,
                &[
                    PluginJobDeclaration {
                        job_key: "nightly".into(),
                        schedule: Some("*/30 * * * *".into()),
                    },
                    PluginJobDeclaration {
                        job_key: "boom".into(),
                        schedule: Some("*/30 * * * *".into()),
                    },
                ],
            )
            .await
            .expect("sync");
        let nightly = store.list_jobs(plugin_id, None).await.expect("jobs")[0].clone();
        // No worker started: tick parks, no run rows.
        scheduler.tick(&manager, dt("2026-01-01T10:15:00Z")).await;
        assert!(
            store
                .list_plugin_job_runs_by_job(nightly.id, 10, None)
                .await
                .expect("runs")
                .is_empty(),
            "no-worker parks without run row"
        );

        manager.start("acme.jobs").await.expect("start");
        let boom = store
            .list_jobs(plugin_id, None)
            .await
            .expect("jobs")
            .into_iter()
            .find(|j| j.job_key == "boom")
            .expect("boom");
        store
            .set_job_next_run_at(boom.id, Some("2000-01-01T00:00:00Z"))
            .await
            .expect("set past due");
        scheduler.tick(&manager, OffsetDateTime::now_utc()).await;
        let runs = store
            .list_plugin_job_runs_by_job(boom.id, 10, None)
            .await
            .expect("runs");
        assert_eq!(runs.len(), 1);
        let settled = wait_settled(&store, runs[0].id).await;
        assert_eq!(settled.status, "failed");
        assert_eq!(settled.error.as_deref(), Some("job boom"));
        let advanced = store
            .get_job_by_id(boom.id)
            .await
            .expect("get")
            .expect("job");
        assert!(
            advanced.next_run_at.as_deref() > Some("2000-01-01T00:00:00Z"),
            "failed scheduled run advances: {:?}",
            advanced.next_run_at
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manual_trigger_errors_and_success() {
        let (store, manager, scheduler, plugin_id, dir) = setup().await;
        store
            .sync_job_declarations(
                plugin_id,
                &[PluginJobDeclaration {
                    job_key: "nightly".into(),
                    schedule: Some("*/30 * * * *".into()),
                }],
            )
            .await
            .expect("sync");
        let job = store.list_jobs(plugin_id, None).await.expect("jobs")[0].clone();

        // Missing job + no worker + paused errors (TS strings).
        let missing = Uuid::new_v4();
        assert_eq!(
            scheduler.trigger_job(&manager, missing).await.unwrap_err(),
            format!("Job not found: {missing}")
        );
        assert_eq!(
            scheduler.trigger_job(&manager, job.id).await.unwrap_err(),
            format!("Worker for plugin \"{plugin_id}\" is not running")
        );
        store
            .update_job_status(job.id, "paused")
            .await
            .expect("pause");
        assert_eq!(
            scheduler.trigger_job(&manager, job.id).await.unwrap_err(),
            "Job \"nightly\" is not active (status: paused)"
        );
        store
            .update_job_status(job.id, "active")
            .await
            .expect("activate");
        store
            .set_job_next_run_at(job.id, Some("2030-01-01T00:00:00Z"))
            .await
            .expect("set future");

        manager.start("acme.jobs").await.expect("start");
        let triggered = scheduler
            .trigger_job(&manager, job.id)
            .await
            .expect("trigger");
        assert_eq!(triggered.job_id, job.id);
        let settled = wait_settled(&store, triggered.run_id).await;
        assert_eq!(settled.status, "succeeded");
        assert_eq!(settled.trigger, "manual");
        // Manual runs do NOT advance schedule pointers.
        let after = store
            .get_job_by_id(job.id)
            .await
            .expect("get")
            .expect("job");
        assert_eq!(after.next_run_at.as_deref(), Some("2030-01-01T00:00:00Z"));
        assert_eq!(after.last_run_at, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
