//! Hold back new work of agents, as before the server is updated (P69; TS
//! `services/task-admission.ts`). What runs goes on to its end, and what comes
//! waits. Only this process knows of it, so that it ends with a restart.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use paperclip_db::fmt_time;
use paperclip_db::live_runs::{ShownRun, WaitsFor};
use paperclip_domain::now;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

/// New work is held back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Drain {
    started_at: OffsetDateTime,
    /// None is until somebody ends it.
    expires_at: Option<OffsetDateTime>,
    /// Whose it is, when only they may end it. The server itself begins nothing
    /// new meanwhile, either.
    pub(crate) owner: Option<Uuid>,
}

impl Drain {
    pub(crate) fn new(lasts: Option<Duration>, is_owned: bool) -> Self {
        let started_at = now();
        Self {
            started_at,
            expires_at: lasts.map(|lasts| started_at + lasts),
            owner: is_owned.then(Uuid::new_v4),
        }
    }

    pub(crate) fn told(&self) -> Value {
        let mut told = json!({
            "startedAt": fmt_time(self.started_at),
            "expiresAt": self.expires_at.map(fmt_time),
        });
        if let Some(owner) = self.owner {
            told["ownerId"] = json!(owner);
        }
        told
    }
}

#[derive(Debug, Default)]
struct Now {
    drain: Option<Drain>,
    runs: usize,
    wakes: usize,
    planned: usize,
}

impl Now {
    fn count(&mut self, kind: Kind) -> &mut usize {
        match kind {
            Kind::Run => &mut self.runs,
            Kind::Wake => &mut self.wakes,
            Kind::Planned => &mut self.planned,
        }
    }

    fn drain(&mut self) -> Option<&Drain> {
        let is_over = |drain: &Drain| drain.expires_at.is_some_and(|at| at <= now());
        if self.drain.as_ref().is_some_and(is_over) {
            self.drain = None;
        }
        self.drain.as_ref()
    }
}

/// Whether new work is held back, and how much is under way.
#[derive(Debug, Clone, Default)]
pub struct TaskDrain {
    now: Arc<Mutex<Now>>,
    /// Held by who begins or ends it, from the look at it to the change, so
    /// that the feed tells it in the order in which it was.
    pub(crate) turn: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Run,
    Wake,
    Planned,
}

/// Something is under way until this is dropped.
#[derive(Debug)]
pub struct UnderWay {
    now: Arc<Mutex<Now>>,
    kind: Kind,
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        *now.count(self.kind) -= 1;
    }
}

impl TaskDrain {
    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count something, unless it is held back. Both are one step: what is told
    /// to be at rest stays so.
    fn begin(&self, kind: Kind, is_held: impl FnOnce(&Drain) -> bool) -> Option<UnderWay> {
        let mut now = self.now();
        if now.drain().is_some_and(is_held) {
            return None;
        }
        *now.count(kind) += 1;
        let now = self.now.clone();
        Some(UnderWay { now, kind })
    }

    /// A run may start.
    pub fn run(&self) -> Option<UnderWay> {
        self.begin(Kind::Run, |_| true)
    }

    /// The server may look which agents it is time to wake.
    pub fn wake(&self) -> Option<UnderWay> {
        self.begin(Kind::Wake, |_| true)
    }

    /// The server may begin what is planned for this time. That is not put off
    /// while it only waits for an update: the agents then have it to do after.
    pub fn planned(&self) -> Option<UnderWay> {
        self.begin(Kind::Planned, |drain| drain.owner.is_some())
    }

    pub(crate) fn drain(&self) -> Option<Drain> {
        self.now().drain().cloned()
    }

    pub fn is_on(&self) -> bool {
        self.now().drain().is_some()
    }

    pub(crate) fn set(&self, drain: Option<Drain>) {
        self.now().drain = drain;
    }

    pub(crate) fn status(&self) -> Value {
        let mut now = self.now();
        // Else it would seem at rest and then not, as they go on.
        let has_planned = now.drain().is_some_and(|drain| drain.owner.is_some());
        let drain = now.drain().map(Drain::told);
        let wakes = now.wakes + if has_planned { now.planned } else { 0 };
        let mut told = json!({
            "draining": drain.is_some(),
            "startedAt": null,
            "expiresAt": null,
            "activeRuns": now.runs,
            "pendingWakes": wakes,
            "quiescent": now.runs == 0 && wakes == 0,
        });
        if let (Some(Value::Object(drain)), Some(told)) = (drain, told.as_object_mut()) {
            told.extend(drain);
        }
        told
    }

    /// Say of runs that have not started that this is why.
    pub(crate) fn tell(&self, runs: &mut [ShownRun]) {
        if !self.is_on() {
            return;
        }
        for run in runs {
            if run.status == "queued" && run.started_at.is_none() {
                run.waits_for = Some(WaitsFor::Maintenance);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_holds_back_what_is_new_and_counts_what_is_not() {
        let drain = TaskDrain::default();
        let run = drain.run().unwrap();
        let wake = drain.wake().unwrap();
        drain.set(Some(Drain::new(None, false)));
        assert!(drain.run().is_none() && drain.wake().is_none());
        // Nothing that is planned is missed, unless all is to rest.
        drop(drain.planned().unwrap());
        let told = drain.status();
        let is = |key: &str| told[key].clone();
        assert_eq!(
            (is("draining"), is("quiescent")),
            (json!(true), json!(false))
        );
        assert_eq!((is("activeRuns"), is("pendingWakes")), (json!(1), json!(1)));
        assert!(told["startedAt"].is_string() && told["expiresAt"].is_null());
        assert!(told.get("ownerId").is_none());
        drop((run, wake));
        assert_eq!(drain.status()["quiescent"], json!(true));
        let planned = drain.planned().unwrap();
        assert_eq!(drain.status()["quiescent"], json!(true));
        drain.set(Some(Drain::new(None, true)));
        assert_eq!(drain.status()["pendingWakes"], json!(1));
        drop(planned);
        assert_eq!(drain.status()["quiescent"], json!(true));
        assert!(drain.planned().is_none());
        assert!(drain.status()["ownerId"].is_string());
        drain.set(None);
        assert!(drain.run().is_some());
        assert_eq!(drain.status()["startedAt"], Value::Null);
    }

    #[test]
    fn it_ends_by_itself() {
        let drain = TaskDrain::default();
        drain.set(Some(Drain::new(Some(Duration::ZERO), false)));
        assert!(drain.run().is_some());
        assert_eq!(drain.status()["draining"], json!(false));
        drain.set(Some(Drain::new(Some(Duration::from_secs(60)), false)));
        assert!(drain.run().is_none());
    }
}
