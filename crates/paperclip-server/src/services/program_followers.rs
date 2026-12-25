//! Following the log of what happens in channels (P56; TS
//! `services/headless-board-event-stream.ts`).
//!
//! Whoever follows reads the log itself, from where they were. The bell only
//! says that it is worth looking again, so nothing is lost when it is missed.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use paperclip_db::board_events::{
    BoardEvent, COMMENT_WORDS, EventPage, EventQuery, event_cursor, event_seq,
};
use paperclip_db::channel_posts::LabelFilter;
use paperclip_db::resource_visibility::ReadScope;
use serde_json::{Value, json};
use tokio::sync::broadcast::{self, error::RecvError};
use uuid::Uuid;

use super::authorization::require_read_scope;
use super::post_schemas::{SchemaRef, is_schema_name};
use super::program_labels;
use super::programs::{Caller, Program};
use super::trust_preset::LOW_TRUST_QUARANTINED_BODY;
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::shows_quarantined;
use crate::routes_program_channels::channel_path;
use crate::routes_program_posts::{listed, wrong};

/// When the bell was not heard: another server can use the same store. Also how
/// long a stream goes on at most when its key is taken back.
const LOOK_AGAIN: Duration = Duration::from_secs(15);
/// Rings that wait for a slow follower. When it misses some it just looks.
const MOST_RINGS: usize = 64;
/// All that can happen (TS `BOARD_EVENT_TYPES`).
const KINDS: [&str; 22] = [
    "thread.posted",
    "comment.posted",
    "task.created",
    "task.ready",
    "task.claimed",
    "task.lease_renewed",
    "task.lease_released",
    "task.lease_expired_requeued",
    "task.lease_poison_blocked",
    "task.completed",
    "task.failed",
    "task.blocked",
    "task.unblocked",
    "task.assigned",
    "task.handed_off",
    "task.cancelled",
    "task.reopened",
    "task.dependencies_changed",
    "labels.changed",
    "interaction.created",
    "interaction.resolved",
    "approval.resolved",
];
/// Where an entry has words that can name somebody.
const WORDS: [&str; 5] = ["text", "body", "title", "message", "description"];

/// Rings for a company when something was added to its log.
#[derive(Debug)]
pub(crate) struct LogBell(broadcast::Sender<Uuid>);

impl Default for LogBell {
    fn default() -> Self {
        Self(broadcast::channel(MOST_RINGS).0)
    }
}

impl LogBell {
    /// After it was saved.
    pub(crate) fn ring(&self, company: Uuid) {
        // It is an error when nobody listens.
        let _ = self.0.send(company);
    }

    /// The rings for all companies.
    pub(crate) fn listen_to_all(&self) -> broadcast::Receiver<Uuid> {
        self.0.subscribe()
    }

    pub(crate) fn listen(&self, company: Uuid) -> Rings {
        Rings {
            company,
            all: self.0.subscribe(),
        }
    }
}

/// The rings for one company from when it was asked for them.
pub(crate) struct Rings {
    company: Uuid,
    all: broadcast::Receiver<Uuid>,
}

impl Rings {
    /// Until it is worth looking again.
    pub(crate) async fn rung(&mut self) {
        let company = self.company;
        let rings = &mut self.all;
        let heard = async {
            loop {
                match rings.recv().await {
                    Ok(other) if other != company => {}
                    Ok(_) | Err(RecvError::Lagged(_)) => return,
                    // The server ends.
                    Err(RecvError::Closed) => std::future::pending().await,
                }
            }
        };
        // Either way they look.
        let _ = tokio::time::timeout(LOOK_AGAIN, heard).await;
        // One look is for all rings so far.
        while self.all.try_recv().is_ok() {}
    }
}

/// Somebody who waits for something, with what they came. It is checked again
/// at each look, as a key can be taken back meanwhile.
pub(crate) struct Standing {
    state: AppState,
    parts: Parts,
    company: Uuid,
    /// What they do.
    action: &'static str,
}

impl Standing {
    pub(crate) fn new(state: AppState, parts: Parts, company: Uuid, action: &'static str) -> Self {
        Self {
            state,
            parts,
            company,
            action,
        }
    }

    /// Who they are now, if they still may do that at all.
    pub(crate) async fn now(&self) -> Result<(Caller, Program), ApiError> {
        let mut parts = self.parts.clone();
        let caller = Caller::from_request_parts(&mut parts, &self.state).await?;
        let program = (caller.known(&self.state, self.company, Some(self.action))).await?;
        Ok((caller, program))
    }
}

/// What somebody follows.
#[derive(Debug, Default)]
struct Wanted {
    query: EventQuery,
    labels: Vec<LabelFilter>,
    /// A name without `@`, in lower case.
    mentions: Option<String>,
    /// Only what comes with such data, in this version or in any.
    schema: Option<(String, Option<i64>)>,
}

impl Wanted {
    fn of(asked: &BTreeMap<String, Vec<String>>) -> Result<Self, ApiError> {
        let one = |name: &str| {
            let said = asked.get(name).and_then(|all| all.first());
            said.map(|text| text.trim()).filter(|text| !text.is_empty())
        };
        // To follow everything where only some was wanted would be worse.
        let schema = one("schema").map(|said| {
            let named = match said.contains('@') {
                true => SchemaRef::read(said).map(|at| (at.name, Some(at.version))),
                false => is_schema_name(said).then(|| (said.to_owned(), None)),
            };
            named.ok_or_else(|| {
                wrong("schema must be a name, or a name and version as in finding@1")
            })
        });
        let schema = schema.transpose()?;
        let kinds: BTreeSet<String> = listed(asked, "event").into_iter().collect();
        if let Some(kind) = kinds.iter().find(|kind| !KINDS.contains(&kind.as_str())) {
            return Err(wrong(&format!("Invalid board event type \"{kind}\"")));
        }
        let labels = asked.get("label").into_iter().flatten();
        if kinds.is_empty() && one("event").is_some() {
            return Err(wrong("event names no kind of event"));
        }
        let mentions = one("mentions").map(|name| name.trim_start_matches('@').to_lowercase());
        if mentions.as_ref().is_some_and(String::is_empty) {
            return Err(wrong("mentions names nobody"));
        }
        Ok(Self {
            query: EventQuery {
                kinds,
                channel: one("channel").map(channel_path).transpose()?,
                task: one("issueId").map(str::to_owned),
            },
            labels: labels
                .filter(|label| !label.trim().is_empty())
                .map(|label| program_labels::filter(label))
                .collect::<Result<_, _>>()?,
            mentions,
            schema,
        })
    }

    fn is(&self, event: &BoardEvent) -> bool {
        let is_named = |name: &String| {
            let mut words = WORDS.iter().filter_map(|word| event.payload[word].as_str());
            words.any(|text| is_mentioned(text, name))
        };
        self.labels.iter().all(|label| has(event, label))
            && self.mentions.as_ref().is_none_or(is_named)
            && self.schema.as_ref().is_none_or(|(name, version)| {
                let blocks = event.payload["blocks"].as_array();
                blocks.into_iter().flatten().any(|block| {
                    block["schema"] == name.as_str()
                        && version.is_none_or(|version| block["version"] == version)
                })
            })
    }
}

/// Whether a text says `@name`, where `name` is in lower case.
fn is_mentioned(text: &str, name: &str) -> bool {
    let text = text.to_lowercase();
    let mention = format!("@{name}");
    text.match_indices(&mention).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + mention.len()..].chars().next();
        before.is_none_or(char::is_whitespace)
            && after.is_none_or(|next| !next.is_alphanumeric() && next != '_')
    })
}

/// Whether the task had such a label when that happened.
fn has(event: &BoardEvent, label: &LabelFilter) -> bool {
    let labels = match event.kind.as_str() {
        "labels.changed" => &event.payload["current"],
        _ => &event.payload["kvLabels"],
    };
    match label {
        LabelFilter::Has(name) => {
            let tags = event.payload["tagLabels"].as_array();
            labels.get(name).is_some()
                || tags.is_some_and(|tags| tags.iter().any(|tag| tag == name.as_str()))
        }
        LabelFilter::Is(name, values) => {
            let value = labels.get(name).and_then(Value::as_str);
            value.is_some_and(|value| values.iter().any(|one| one == value))
        }
    }
}

pub(crate) fn event_view(company: Uuid, event: &BoardEvent) -> Value {
    json!({
        "cursor": event_cursor(event.seq),
        "seq": event.seq,
        "type": event.kind,
        "companyId": company,
        "channel": event.channel,
        "issueId": event.task,
        "identifier": event.identifier,
        "actor": {
            "type": event.actor_type,
            "id": event.actor.id,
            "name": event.actor.name,
            "profile": event.actor.profile,
        },
        "payload": event.payload,
        "createdAt": event.created_at,
    })
}

/// Somebody who follows the log of a company.
pub(crate) struct Follower {
    standing: Standing,
    pub(crate) company: Uuid,
    wanted: Wanted,
    /// All up to this one was looked at.
    pub(crate) seen: i64,
    rings: Rings,
}

impl Follower {
    /// `asked` says what they follow, and from where on; else that is from now.
    pub(crate) async fn new(
        state: AppState,
        parts: Parts,
        company: Uuid,
        asked: &BTreeMap<String, Vec<String>>,
    ) -> Result<Self, ApiError> {
        // First, so that nothing is added unheard after the first look.
        let rings = state.log_bell.listen(company);
        let mut follower = Self {
            standing: Standing::new(state, parts, company, "events.read"),
            company,
            wanted: Wanted::default(),
            seen: 0,
            rings,
        };
        follower.allowed().await?;
        follower.wanted = Wanted::of(asked)?;
        let after = asked.get("after").and_then(|all| all.first());
        follower.seen = match after.map(|after| after.trim()) {
            None | Some("") => follower.standing.state.store.last_event(company).await?,
            Some(after) => event_seq(after).ok_or_else(|| {
                let why = "Invalid cursor: expected evt_ and a number, such as evt_12";
                wrong(why)
            })?,
        };
        Ok(follower)
    }

    /// What they may read now, if they still may at all.
    async fn allowed(&self) -> Result<(Actor, Program, ReadScope), ApiError> {
        let (caller, program) = self.standing.now().await?;
        let scope = require_read_scope(&caller.actor)?;
        Ok((caller.actor, program, scope))
    }

    /// The next part of the log, with what they follow of it.
    pub(crate) async fn look(&mut self) -> Result<EventPage, ApiError> {
        let (actor, program, scope) = self.allowed().await?;
        let query = &self.wanted.query;
        let state = &self.standing.state;
        let store = &state.store;
        let mut page = store
            .events_after(self.company, &scope, self.seen, query)
            .await?;
        // Before it is looked for who is named there.
        let mut shown: BTreeMap<Uuid, bool> = BTreeMap::new();
        for event in &mut page.events {
            let (true, Some(task)) = (event.payload["quarantined"] == true, event.task) else {
                continue;
            };
            let is_shown = match shown.get(&task) {
                Some(is_shown) => *is_shown,
                None => shows_quarantined(state, &actor, task).await,
            };
            shown.insert(task, is_shown);
            if !is_shown {
                if event.kind == "comment.posted" {
                    event.payload["body"] = json!(LOW_TRUST_QUARANTINED_BODY);
                }
                event.payload["labels"] = json!({});
                if event.payload.get("blocks").is_some() {
                    event.payload["blocks"] = json!([]);
                }
                for said in COMMENT_WORDS {
                    if event.payload.get(said).is_some() {
                        event.payload[said] = json!(LOW_TRUST_QUARANTINED_BODY);
                    }
                }
            }
        }
        page.events.retain(|event| {
            let may_use = match &event.channel {
                Some(channel) => program.may_use(channel),
                // A key that is limited to channels is for those only.
                None => program.is_everywhere(),
            };
            may_use && self.wanted.is(event)
        });
        self.seen = page.seen;
        Ok(page)
    }

    /// Until it is worth looking again.
    pub(crate) async fn rung(&mut self) {
        self.rings.rung().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_mentioned_as_a_word() {
        for (text, is) in [
            ("@bo look", true),
            ("Hey @Bo, look", true),
            ("line\n@bo", true),
            ("@bob", false),
            ("a@bo", false),
            ("@bo_x", false),
            ("@bob and @bo.", true),
            ("bo", false),
            ("Ä @bo", true),
        ] {
            assert_eq!(is_mentioned(text, "bo"), is, "{text}");
        }
    }

    #[test]
    fn what_is_followed_has_to_be_known() {
        let of = |name: &str, value: &str| {
            Wanted::of(&BTreeMap::from([(name.to_owned(), vec![value.to_owned()])]))
        };
        let kinds = of("event", "task.ready, labels.changed").unwrap();
        assert_eq!(kinds.query.kinds.len(), 2);
        assert_eq!(of("mentions", "@Bo").unwrap().mentions.unwrap(), "bo");
        for (name, value) in [
            ("event", "task.none"),
            ("event", ","),
            ("mentions", "@"),
            ("label", "A"),
            ("channel", "a//b"),
            ("schema", "Note"),
            ("schema", "note@0"),
        ] {
            assert!(of(name, value).is_err(), "{name}={value}");
        }
    }
}
