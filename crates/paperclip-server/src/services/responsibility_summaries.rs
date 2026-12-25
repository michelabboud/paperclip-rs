//! Which text a summary of responsibilities has, and when a model writes it
//! anew (W4-32; TS `services/responsibility-summaries.ts`,
//! `responsibility-summary-generator.ts`). A request never waits for a model:
//! that writes for the next one. Plan:
//! `docs/plans/parity/w4-32-responsibility-summaries.md`.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration as Wait;

use paperclip_db::fmt_time;
use paperclip_db::model_calls::{Opened, Settled};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::summary_calls::{NotAdmitted, SummaryAsk};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::fast_responses::{Chosen, FEATURE, chosen};
use super::shared_account::{booked, opened};
use super::summary_facts::Built;
use super::summary_text::{accepted, composed, prompt};
use super::text_provider::{TextRequest, write};
use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_ai_connections::LOCAL_BOARD;
use crate::routes_fast_responses::is_operators;
use crate::routes_issues::board_user_id;
use crate::routes_tool_onboarding::experimental_setting;

/// Another version does not use the texts of this one.
pub(crate) const PROMPT_VERSION: &str = "responsibility-summary-v1";
const MOST_TOKENS: i64 = 200;
const DEADLINE: Wait = Wait::from_secs(30);
/// Longer than one can take with all that belongs to it. After that it is
/// as if it never was.
pub(crate) const FORGOTTEN: Duration = Duration::minutes(2);
/// A text about facts that changed since is not shown for longer.
const MOST_AGE: Duration = Duration::hours(6);
/// Not more than one is written in this time.
const BETWEEN: Duration = Duration::minutes(1);
/// What failed is not tried again before.
const AFTER_FAILURE: Duration = Duration::minutes(10);
const MOST_SUBJECTS: usize = 1_000;
const MOST_TEXTS: usize = 3;
const MOST_FAILURES: usize = 6;

/// A text that a model wrote.
#[derive(Debug, Clone)]
struct Written {
    /// Of the facts.
    hash: String,
    headline: String,
    items: BTreeSet<String>,
    /// Whose view the facts were.
    scope: ReadScope,
    text: String,
    at: OffsetDateTime,
}

/// What is known for one summary.
#[derive(Debug, Default)]
struct Subject {
    /// The newest first.
    texts: Vec<Written>,
    started_at: Option<OffsetDateTime>,
    is_running: bool,
    /// By the facts, when it failed.
    failures: Vec<(String, OffsetDateTime)>,
    used_at: Option<OffsetDateTime>,
}

impl Subject {
    fn is_running(&self, now: OffsetDateTime) -> bool {
        let is_new = self.started_at.is_some_and(|at| now - at < FORGOTTEN);
        self.is_running && is_new
    }
}

/// The texts of this server. They are gone when it stops, and written again
/// when somebody looks.
#[derive(Debug, Default)]
pub struct Summaries(Mutex<HashMap<String, Subject>>);

/// What there is to do for a summary.
enum Next {
    /// This text says just these facts.
    Shown(Written),
    /// A model writes already.
    Running,
    /// Nothing, for some time.
    Wait,
    /// Something, but not yet.
    Soon,
    Start,
}

impl Summaries {
    /// What is in it is whole at any time, so a panic elsewhere spoils nothing.
    fn all(&self) -> MutexGuard<'_, HashMap<String, Subject>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next(&self, key: &str, hash: &str, now: OffsetDateTime) -> Next {
        let mut all = self.all();
        if all.len() >= MOST_SUBJECTS && !all.contains_key(key) {
            let idle = all.iter().filter(|(_, one)| !one.is_running(now));
            let oldest = idle.min_by_key(|(_, one)| one.used_at);
            if let Some(oldest) = oldest.map(|(key, _)| key.clone()) {
                all.remove(&oldest);
            }
        }
        let subject = all.entry(key.to_owned()).or_default();
        subject.used_at = Some(now);
        if let Some(text) = subject.texts.iter().find(|text| text.hash == hash) {
            return Next::Shown(text.clone());
        }
        let mut failures = subject.failures.iter();
        if subject.is_running(now) {
            Next::Running
        } else if failures.any(|(of, at)| of == hash && now - *at < AFTER_FAILURE) {
            Next::Wait
        } else if subject.started_at.is_some_and(|at| now - at < BETWEEN) {
            Next::Soon
        } else {
            Next::Start
        }
    }

    /// Take it up. False when somebody else did meanwhile.
    fn start(&self, key: &str, now: OffsetDateTime) -> bool {
        let mut all = self.all();
        let subject = all.entry(key.to_owned()).or_default();
        let is_free = subject.started_at.is_none_or(|at| now - at >= BETWEEN);
        if subject.is_running(now) || !is_free {
            return false;
        }
        subject.is_running = true;
        subject.started_at = Some(now);
        true
    }

    fn end(&self, key: &str, hash: &str, written: Option<Written>) {
        let mut all = self.all();
        let subject = all.entry(key.to_owned()).or_default();
        subject.is_running = false;
        subject.failures.retain(|(of, _)| of != hash);
        match written {
            Some(written) => {
                subject.texts.retain(|text| text.hash != hash);
                subject.texts.insert(0, written);
                subject.texts.truncate(MOST_TEXTS);
            }
            None => {
                subject.failures.insert(0, (hash.to_owned(), now()));
                subject.failures.truncate(MOST_FAILURES);
            }
        }
    }

    /// A text about facts that changed since, which still says nothing wrong:
    /// the statuses and numbers are the same, and all that it can name is still
    /// there. It is for the same reader, as it can say counts.
    fn older(
        &self,
        key: &str,
        built: &Built,
        scope: &ReadScope,
        now: OffsetDateTime,
    ) -> Option<Written> {
        let all = self.all();
        let texts = all.get(key)?.texts.iter();
        let mut fitting = texts.filter(|text| {
            now - text.at <= MOST_AGE
                && text.scope == *scope
                && text.headline == built.headline
                && text.items.is_subset(&built.items)
        });
        fitting.next().cloned()
    }
}

fn now() -> OffsetDateTime {
    paperclip_domain::now()
}

/// Only a person who looks spends money, and not with a key that may only
/// read.
fn spender(state: &AppState, actor: &Actor) -> Option<String> {
    let is_allowed = matches!(
        actor,
        Actor::Board {
            read_only: false,
            ..
        }
    );
    (is_allowed && !is_operators(&state.config)).then(|| board_user_id(actor))
}

/// Whether a model can write for this person. Nothing is opened or sent.
async fn is_available(state: &AppState, ask: &SummaryAsk) -> bool {
    let whose = (ask.company, ask.person.as_str());
    matches!(chosen(state, whose, None).await, Ok(Ok(_)))
}

/// Which summary, and of what.
pub(crate) struct About {
    pub key: String,
    /// Who it is for is filled in here.
    pub ask: SummaryAsk,
    pub built: Built,
    pub scope: ReadScope,
}

/// The summary as it is shown now. If a model can say it better, it writes
/// that meanwhile.
pub(crate) async fn shown(state: &AppState, actor: &Actor, about: About) -> Value {
    let About {
        key,
        mut ask,
        built,
        scope,
    } = about;
    let at = now();
    let all = &state.summaries;
    let model_text = |text: &Written, is_refreshing: bool| {
        json!({ "text": text.text, "source": "model", "generatedAt": fmt_time(text.at),
                "refreshing": is_refreshing })
    };
    let hashed = json!([PROMPT_VERSION, built.facts, built.items]).to_string();
    let hash = sha256_hex(&hashed);
    let mut is_refreshing = false;
    if !built.is_trivial {
        let next = all.next(&key, &hash, at);
        is_refreshing = match (next, spender(state, actor)) {
            (Next::Shown(text), _) => return model_text(&text, false),
            (Next::Running, _) => true,
            (Next::Wait, _) | (_, None) => false,
            (next, Some(person)) => {
                ask.person = person;
                let can = is_available(state, &ask).await;
                if can && matches!(next, Next::Start) && all.start(&key, at) {
                    write_anew(state, actor, (&key, &hash), ask, (&built, &scope));
                }
                can
            }
        };
    }
    match all.older(&key, &built, &scope, at) {
        Some(text) => model_text(&text, is_refreshing),
        None => json!({
            "text": composed(&built.facts), "source": "computed",
            "generatedAt": fmt_time(at), "refreshing": is_refreshing,
        }),
    }
}

/// Let a model write it, beside the answer.
fn write_anew(
    state: &AppState,
    actor: &Actor,
    (key, hash): (&str, &str),
    ask: SummaryAsk,
    (built, scope): (&Built, &ReadScope),
) {
    let (state, actor) = (state.clone(), actor.clone());
    let (key, hash) = (key.to_owned(), hash.to_owned());
    let (built, scope) = (built.clone(), scope.clone());
    let jobs = state.workspace_jobs.clone();
    jobs.spawn(async move {
        let text = match generated(&state, &actor, &ask, &built).await {
            Ok(Ok(text)) => accepted(&text, &built.facts).ok_or("invalid_output"),
            Ok(Err(why)) => Err(why),
            Err(err) => {
                tracing::error!(company = %ask.company, ?err, "a summary is not written");
                Err("generator_error")
            }
        };
        if let Err(why) = text {
            tracing::warn!(company = %ask.company, feature = ask.feature, why, "no summary");
        }
        let written = text.ok().map(|text| Written {
            hash: hash.clone(),
            headline: built.headline,
            items: built.items,
            scope,
            text,
            at: now(),
        });
        state.summaries.end(&key, &hash, written);
    });
}

/// What the model of the company writes about these facts, or why it does
/// not. What it costs is booked before this ends.
async fn generated(
    state: &AppState,
    actor: &Actor,
    ask: &SummaryAsk,
    built: &Built,
) -> Result<Result<String, &'static str>, ApiError> {
    let whose = (ask.company, ask.person.as_str());
    let Chosen {
        settings,
        account,
        route,
    } = match chosen(state, whose, None).await? {
        Ok(chosen) => chosen,
        Err(why) => return Ok(Err(why)),
    };
    let Some((secret, key)) = opened(state, actor, whose, &account).await else {
        return Ok(Err("connection_unavailable"));
    };
    let opened = Opened {
        chosen_at: &settings.updated_at,
        account: &account,
        secret,
        person: &ask.person,
        is_operator: ask.person == LOCAL_BOARD,
    };
    // Opening it can take a while, and an administrator can turn it off.
    if !experimental_setting(state, FEATURE).await {
        return Ok(Err("disabled"));
    }
    let store = &state.store;
    let call = store.admit_summary(ask, &settings, &opened, route.label());
    let call = match call.await? {
        Ok(call) => call,
        Err(NotAdmitted::Changed) => return Ok(Err("connection_unavailable")),
        Err(NotAdmitted::Blocked) => return Ok(Err("budget_blocked")),
    };
    let (system, prompt) = prompt(&built.facts);
    let request = TextRequest {
        model: &call.model,
        system: &system,
        prompt: &prompt,
        most_tokens: MOST_TOKENS,
        timeout: DEADLINE,
    };
    // What cannot be shown is looked at later. It is an answer all the same.
    let outcome = write(state.model_http.clone(), &route, key, &request, |_| true).await;
    let end = Settled {
        is_answered: outcome.text.is_some(),
        error: outcome.error,
        is_free: outcome.is_free,
        receipt: &outcome.receipt,
    };
    if let Err(err) = booked(call.id, || store.settle_summary(&call, &end)).await {
        tracing::error!(id = %call.id, %err, "the cost of a summary is not booked");
    }
    Ok(outcome
        .text
        .ok_or(outcome.error.unwrap_or("provider_failed")))
}
