//! The numbered log of what happens in channels (P55; TS
//! `services/headless-board-events-write.ts`). An entry is saved with what it is
//! about, so that whoever follows the numbers misses nothing.

use std::collections::BTreeSet;

use paperclip_domain::now;
use serde_json::Value;
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::resource_visibility::{ReadScope, channel_read_condition};
use super::{Store, StoreResult, fmt_time, int, json_text, opt_text, parse_uuid, text};

/// So many entries are looked at in one go.
const ONE_LOOK: i64 = 200;

/// Who did something, as programs are told.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventActor {
    pub is_agent: bool,
    pub id: Option<String>,
    /// Of an agent.
    pub name: Option<String>,
    /// The name by which a program works.
    pub profile: Option<String>,
}

pub(crate) struct NewEvent<'a> {
    pub kind: &'static str,
    pub channel: (Uuid, &'a str),
    pub task: (Uuid, &'a str),
    pub payload: Value,
}

/// How programs name a place in the log.
pub fn event_cursor(seq: i64) -> String {
    format!("evt_{seq}")
}

/// The place that somebody names.
pub fn event_seq(cursor: &str) -> Option<i64> {
    let digits = cursor.trim().strip_prefix("evt_")?;
    let is_number = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    is_number.then(|| digits.parse().ok()).flatten()
}

/// Add an entry, and tell its number. The company has to be locked for writing,
/// else a later number could be seen first.
pub(crate) async fn append_on(
    conn: &mut AnyConnection,
    company: Uuid,
    by: &EventActor,
    event: NewEvent<'_>,
) -> StoreResult<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO board_events (company_id, event_type, channel_id, channel_path, issue_id, \
         identifier, actor_type, actor_id, actor_name, actor_profile, payload, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING seq",
    )
    .bind(company.to_string())
    .bind(event.kind)
    .bind(event.channel.0.to_string())
    .bind(event.channel.1.to_owned())
    .bind(event.task.0.to_string())
    .bind(event.task.1.to_owned())
    .bind(if by.is_agent { "agent" } else { "user" })
    .bind(by.id.clone())
    .bind(by.name.clone())
    .bind(by.profile.clone())
    .bind(event.payload.to_string())
    .bind(fmt_time(now()))
    .fetch_one(conn)
    .await?)
}

/// An entry of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEvent {
    pub seq: i64,
    pub kind: String,
    channel_id: Option<Uuid>,
    /// Its name when it happened.
    pub channel: Option<String>,
    pub task: Option<Uuid>,
    pub identifier: Option<String>,
    pub actor_type: String,
    pub actor: EventActor,
    pub payload: Value,
    pub created_at: String,
}

fn event(row: &AnyRow) -> StoreResult<BoardEvent> {
    let id = |column: &str| -> StoreResult<Option<Uuid>> {
        let id = opt_text(row, column)?;
        id.map(|id| parse_uuid(column, &id)).transpose()
    };
    let actor_type = text(row, "actor_type")?;
    Ok(BoardEvent {
        seq: int(row, "seq")?,
        kind: text(row, "event_type")?,
        channel_id: id("channel_id")?,
        channel: opt_text(row, "channel_path")?,
        task: id("issue_id")?,
        identifier: opt_text(row, "identifier")?,
        actor: EventActor {
            is_agent: actor_type == "agent",
            id: opt_text(row, "actor_id")?,
            name: opt_text(row, "actor_name")?,
            profile: opt_text(row, "actor_profile")?,
        },
        actor_type,
        payload: json_text(row, "payload")?,
        created_at: text(row, "created_at")?,
    })
}

/// Which entries somebody follows.
#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    /// None is all.
    pub kinds: BTreeSet<String>,
    /// The name of a channel, and whether those below it are meant too.
    pub channel: Option<(String, bool)>,
    /// The id of a task, or what people call it.
    pub task: Option<String>,
}

/// What one look at the log finds.
#[derive(Debug, Clone, Default)]
pub struct EventPage {
    pub events: Vec<BoardEvent>,
    /// All up to this one were looked at.
    pub seen: i64,
    /// There was nothing after that.
    pub is_end: bool,
}

impl Store {
    /// The next entries after a place in the log that one may read now. Of a
    /// few entries only, so there can be more where none is found.
    pub async fn events_after(
        &self,
        company: Uuid,
        scope: &ReadScope,
        after: i64,
        wanted: &EventQuery,
    ) -> StoreResult<EventPage> {
        // Before the entries, so that none that comes meanwhile is passed.
        let last = self.last_event(company).await?;
        let mut sql = "SELECT e.seq, e.event_type, e.channel_id, e.channel_path, e.issue_id, \
             e.identifier, e.actor_type, e.actor_id, e.actor_name, e.actor_profile, e.payload, \
             e.created_at FROM board_events e \
             WHERE e.company_id = ? AND e.seq > CAST(? AS INTEGER) AND NOT EXISTS (\
               SELECT 1 FROM issues h WHERE h.id = e.issue_id AND h.hidden_at IS NOT NULL)"
            .to_owned();
        let mut binds = vec![company.to_string(), after.to_string()];
        if !wanted.kinds.is_empty() {
            let marks = vec!["?"; wanted.kinds.len()].join(", ");
            sql.push_str(&format!(" AND e.event_type IN ({marks})"));
            binds.extend(wanted.kinds.iter().cloned());
        }
        match &wanted.channel {
            None => {}
            Some((path, false)) => {
                sql.push_str(" AND e.channel_path = ?");
                binds.push(path.clone());
            }
            Some((path, true)) => {
                sql.push_str(" AND (e.channel_path = ? OR INSTR(e.channel_path, ?) = 1)");
                binds.extend([path.clone(), format!("{path}/")]);
            }
        }
        if let Some(task) = &wanted.task {
            sql.push_str(" AND (e.issue_id = ? OR e.identifier = ?)");
            binds.extend([task.to_lowercase(), task.to_uppercase()]);
        }
        sql.push_str(&format!(" ORDER BY e.seq LIMIT {ONE_LOOK}"));
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind(bind);
        }
        let rows = query.fetch_all(self.pool()).await?;
        let mut events: Vec<BoardEvent> = rows.iter().map(event).collect::<StoreResult<_>>()?;
        let is_end = events.len() < usize::try_from(ONE_LOOK).unwrap_or_default();
        let newest = events.last().map_or(after, |event| event.seq);
        let seen = if is_end { newest.max(last) } else { newest };

        let tasks: BTreeSet<Uuid> = events.iter().filter_map(|event| event.task).collect();
        let tasks = self.readable_issue_ids(company, scope, &tasks).await?;
        let channels = events.iter().filter_map(|event| event.channel_id);
        let channels = self
            .readable_channel_ids(company, scope, &channels.collect())
            .await?;
        events.retain(|event| {
            let is_open = event.task.is_none_or(|task| tasks.contains(&task));
            // One that was in a channel which is gone could have been private.
            let is_in = match event.channel_id {
                Some(channel) => channels.contains(&channel),
                None => event.channel.is_none(),
            };
            is_open && is_in
        });
        Ok(EventPage {
            events,
            seen,
            is_end,
        })
    }

    /// Those of these channels that one may read, also when they are put away.
    async fn readable_channel_ids(
        &self,
        company: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        if ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let marks = vec!["?"; ids.len()].join(", ");
        let readable = channel_read_condition("c", scope);
        let sql = format!(
            "SELECT c.id FROM channels c WHERE c.company_id = ? AND c.id IN ({marks}) AND {}",
            readable.sql
        );
        let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
        for bind in ids.iter().map(Uuid::to_string).chain(readable.binds) {
            query = query.bind(bind);
        }
        let found: Vec<String> = query.fetch_all(self.pool()).await?;
        found.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// The number of the last entry of a company, 0 when there is none.
    pub async fn last_event(&self, company: Uuid) -> StoreResult<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) FROM board_events WHERE company_id = ?",
        )
        .bind(company.to_string())
        .fetch_one(self.pool())
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_in_the_log_is_written_one_way() {
        assert_eq!(event_seq(&event_cursor(12)), Some(12));
        for wrong in ["12", "evt_", "evt_-1", "evt_1x", "evt_99999999999999999999"] {
            assert_eq!(event_seq(wrong), None, "{wrong}");
        }
    }
}
