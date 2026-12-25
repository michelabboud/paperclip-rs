//! Imports that go on after their request was answered (P80; TS `ImportJobRecord`
//! in `routes/companies.ts`). They are only known here, so that nobody can ask
//! for them after the server was started again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::error::ApiError;
use crate::services::import_transfers::Uploads;

/// Somebody may only come back later to see what became of it.
const KEPT_FOR: Duration = Duration::HOUR;
/// Of all people together. What is older goes first.
const MOST_KEPT: usize = 100;
/// A package is in memory while it is brought in, and more than once.
const AT_ONCE: usize = 2;
/// The same of those that are made here.
const EXPORTS_AT_ONCE: usize = 2;
/// Those that are sent. They are larger than what is shown of a package.
const EXPORTS_SENT_AT_ONCE: usize = 3;
/// Answers that somebody still reads. They are in memory until then.
const SHOWN_AT_ONCE: usize = 8;
const RETRY_AFTER_MS: u32 = 1000;

#[derive(Debug)]
struct Job {
    /// Who began it, and the only one who may see it.
    by: String,
    /// Of all that was sent.
    signature: String,
    began: OffsetDateTime,
    ended: Option<(OffsetDateTime, Result<Value, String>)>,
}

#[derive(Debug)]
pub(crate) struct ImportJobs {
    jobs: Mutex<HashMap<String, Job>>,
    room: Arc<Semaphore>,
    shown: Arc<Semaphore>,
    exports: Arc<Semaphore>,
    sent: Arc<Semaphore>,
    pub(crate) uploads: Arc<Uploads>,
}

impl Default for ImportJobs {
    fn default() -> Self {
        Self {
            jobs: Mutex::default(),
            room: Arc::new(Semaphore::new(AT_ONCE)),
            shown: Arc::new(Semaphore::new(SHOWN_AT_ONCE)),
            exports: Arc::new(Semaphore::new(EXPORTS_AT_ONCE)),
            sent: Arc::new(Semaphore::new(EXPORTS_SENT_AT_ONCE)),
            uploads: Arc::default(),
        }
    }
}

fn shown_time(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}

impl Job {
    fn shown(&self, id: &str) -> Value {
        let status = match &self.ended {
            None => "running",
            Some((_, Ok(_))) => "succeeded",
            Some((_, Err(_))) => "failed",
        };
        let changed = self.ended.as_ref().map_or(self.began, |(at, _)| *at);
        let mut job = json!({
            "id": id,
            "status": status,
            "createdAt": shown_time(self.began),
            "updatedAt": shown_time(changed),
        });
        let mut told = json!({});
        match &self.ended {
            None => told["retryAfterMs"] = json!(RETRY_AFTER_MS),
            Some((at, ended)) => {
                job["completedAt"] = json!(shown_time(*at));
                match ended {
                    Ok(result) => {
                        let count = |key: &str| result[key].as_array().map_or(0, Vec::len);
                        job["result"] = json!({
                            "companyId": result["company"]["id"],
                            "agentCount": count("agents"),
                            "warningCount": count("warnings"),
                            "companyAction": result["company"]["action"],
                        });
                        job["importResult"] = result.clone();
                    }
                    Err(why) => {
                        job["error"] = json!({ "message": why });
                        told["error"] = json!(why);
                    }
                }
            }
        }
        told["job"] = job;
        told
    }
}

/// What whoever began a job is told of it.
fn pointer(id: &str) -> Value {
    json!({
        "job": { "id": id, "status": "running" },
        "statusUrl": format!("/api/companies/import/jobs/{id}"),
        "retryAfterMs": RETRY_AFTER_MS,
    })
}

impl ImportJobs {
    /// Room for one more package. It is taken until this is dropped.
    pub(crate) fn room(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        Self::take(&self.room, "Other packages are being brought in.")
    }

    /// The same for one more answer that shows a package.
    pub(crate) fn room_to_show(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        Self::take(&self.shown, "Others are looking at packages.")
    }

    /// The same for one more package that is made, and for sending it.
    pub(crate) fn room_to_export(
        &self,
    ) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), ApiError> {
        let why = "Other companies are being exported.";
        Ok((
            Self::take(&self.exports, why)?,
            Self::take(&self.sent, why)?,
        ))
    }

    fn take(of: &Arc<Semaphore>, why: &str) -> Result<OwnedSemaphorePermit, ApiError> {
        let room = Arc::clone(of).try_acquire_owned();
        room.map_err(|_| ApiError::TooManyRequests(format!("{why} Try again in a moment.")))
    }

    fn jobs(&self) -> MutexGuard<'_, HashMap<String, Job>> {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        let now = OffsetDateTime::now_utc();
        jobs.retain(|_, job| {
            let ended = job.ended.as_ref();
            ended.is_none_or(|(at, _)| now - *at < KEPT_FOR)
        });
        while jobs.len() > MOST_KEPT {
            let ended = jobs
                .iter()
                .filter_map(|(id, job)| Some((id, job.ended.as_ref()?.0)));
            let Some(oldest) = ended.min_by_key(|(_, at)| *at).map(|(id, _)| id.clone()) else {
                break;
            };
            jobs.remove(&oldest);
        }
        jobs
    }

    /// Begin one, and tell its id and what to answer. Somebody only has one at a
    /// time: when they send the same again, they are told of the one that is
    /// there.
    pub(crate) fn begin(&self, by: &str, signature: &str) -> Result<(String, Value), Value> {
        let mut jobs = self.jobs();
        let mut running = jobs.iter().filter(|(_, job)| job.ended.is_none());
        if let Some((id, job)) = running.find(|(_, job)| job.by == by) {
            if job.signature != signature {
                return Err(json!({
                    "error": "A different import is already running for this account. Wait for it \
                              to finish before starting another.",
                }));
            }
            let mut told = pointer(id);
            told["error"] = json!("An import is already running for this account");
            return Err(told);
        }
        let id = format!("import-{}", Uuid::new_v4());
        let job = Job {
            by: by.to_owned(),
            signature: signature.to_owned(),
            began: OffsetDateTime::now_utc(),
            ended: None,
        };
        jobs.insert(id.clone(), job);
        let told = pointer(&id);
        Ok((id, told))
    }

    pub(crate) fn end(&self, id: &str, result: Result<Value, String>) {
        if let Some(job) = self.jobs().get_mut(id) {
            job.ended = Some((OffsetDateTime::now_utc(), result));
        }
    }

    pub(crate) fn told(&self, id: &str, by: &str) -> Option<Value> {
        let jobs = self.jobs();
        let job = jobs.get(id).filter(|job| job.by == by)?;
        Some(job.shown(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_is_only_known_to_whoever_began_it() {
        let jobs = ImportJobs::default();
        let (id, told) = jobs.begin("ann", "one").unwrap();
        assert_eq!(
            told["statusUrl"],
            format!("/api/companies/import/jobs/{id}")
        );
        assert_eq!(jobs.told(&id, "ben"), None);
        let same = jobs.begin("ann", "one").unwrap_err();
        assert_eq!(same["job"]["id"], id.as_str());
        assert_eq!(jobs.begin("ann", "two").unwrap_err().get("job"), None);
        let (other, _) = jobs.begin("ben", "two").unwrap();
        let seen = jobs.told(&id, "ann").unwrap();
        assert_eq!(seen["job"]["status"], "running");
        assert_eq!(seen["retryAfterMs"], 1000);

        let result = json!({
            "company": { "id": "c", "action": "created" }, "agents": [1, 2], "warnings": [],
        });
        jobs.end(&id, Ok(result.clone()));
        let seen = jobs.told(&id, "ann").unwrap();
        assert_eq!(seen["job"]["status"], "succeeded");
        assert_eq!(seen["job"]["result"]["agentCount"], 2);
        assert_eq!(seen["job"]["importResult"], result);
        jobs.end(&other, Err("no".to_owned()));
        let seen = jobs.told(&other, "ben").unwrap();
        assert_eq!(
            (&seen["error"], &seen["job"]["status"]),
            (&json!("no"), &json!("failed"))
        );
        // It is over, so that the same may be done again.
        jobs.begin("ann", "one").unwrap();
    }

    #[test]
    fn what_is_over_is_not_kept_forever() {
        let jobs = ImportJobs::default();
        let (id, _) = jobs.begin("ann", "one").unwrap();
        let long_ago = OffsetDateTime::now_utc() - KEPT_FOR;
        let ended = Some((long_ago, Err(String::new())));
        jobs.jobs.lock().unwrap().get_mut(&id).unwrap().ended = ended;
        assert_eq!(jobs.told(&id, "ann"), None);
        let first = jobs.begin("first", "").unwrap().0;
        jobs.end(&first, Ok(json!({})));
        for at in 0..MOST_KEPT {
            let by = at.to_string();
            let (id, _) = jobs.begin(&by, "").unwrap();
            jobs.end(&id, Ok(json!({})));
        }
        assert_eq!(jobs.told(&first, "first"), None);
        assert_eq!(jobs.jobs().len(), MOST_KEPT);
    }

    #[test]
    fn only_so_many_packages_are_in_memory() {
        let jobs = ImportJobs::default();
        let all: Vec<_> = (0..AT_ONCE).map(|_| jobs.room().unwrap()).collect();
        assert_eq!(jobs.room().unwrap_err().status().as_u16(), 429);
        drop(all);
        assert!(jobs.room().is_ok());
    }
}
