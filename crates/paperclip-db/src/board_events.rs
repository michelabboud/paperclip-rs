//! The numbered log of what happens in channels (P55; TS
//! `services/headless-board-events-write.ts`). An entry is saved with what it is
//! about, so that whoever follows the numbers misses nothing.

use paperclip_domain::now;
use serde_json::Value;
use sqlx::AnyConnection;
use uuid::Uuid;

use super::{Store, StoreResult, fmt_time};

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

impl Store {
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
