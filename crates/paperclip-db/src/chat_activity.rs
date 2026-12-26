//! What happened in the chat connections of others, and having the agent hear a
//! message again (P117, plan `docs/plans/parity/p117-chat-activity.md`; TS
//! `services/chat-channels/activity.ts`).

use paperclip_domain::now;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, int, opt_text, parse_uuid, text};

/// What came in, for which `WHERE` is still to follow.
const CAME_IN: &str = "SELECT x.id, 0 AS is_ours, x.event_kind, x.state, x.redacted_error, \
       x.created_at, c.issue_id, \
       CASE WHEN x.person_id IS NULL THEN 0 ELSE 1 END AS has_person \
     FROM chat_deliveries x LEFT JOIN chat_conversations c ON c.id = x.conversation_id";
/// What went out, in the same columns.
const WENT_OUT: &str = "SELECT x.id, 1 AS is_ours, '' AS event_kind, x.state, x.redacted_error, \
       x.created_at, x.issue_id, 0 AS has_person \
     FROM chat_publications x";

/// A message that came in or went out.
#[derive(Debug, Clone)]
pub struct Happened {
    pub id: Uuid,
    /// It went out from here. The others came in.
    pub is_ours: bool,
    /// Of one that came in, such as `mention`.
    pub kind: String,
    pub state: String,
    pub why: Option<String>,
    pub at: String,
    /// The task it is about, if it got to one.
    pub task: Option<Uuid>,
    /// A linked person said it, so that its agent is to be woken for it.
    pub has_person: bool,
}

impl Happened {
    /// Its agent could not be woken, and can be tried to be once more.
    pub fn can_be_heard_again(&self) -> bool {
        !self.is_ours && self.state == "failed" && self.task.is_some() && self.has_person
    }
}

fn happened(row: &AnyRow) -> StoreResult<Happened> {
    let task = opt_text(row, "issue_id")?;
    Ok(Happened {
        id: parse_uuid("id", &text(row, "id")?)?,
        is_ours: int(row, "is_ours")? == 1,
        kind: text(row, "event_kind")?,
        state: text(row, "state")?,
        why: opt_text(row, "redacted_error")?,
        at: text(row, "created_at")?,
        task: task.map(|task| parse_uuid("issue_id", &task)).transpose()?,
        has_person: int(row, "has_person")? == 1,
    })
}

impl Store {
    /// What happened in a connection, the newest first. `before` is the time
    /// and the id of the last one that was seen.
    pub async fn chat_activity(
        &self,
        endpoint: Uuid,
        before: Option<(&str, Uuid)>,
        most: i64,
    ) -> StoreResult<Vec<Happened>> {
        let older = match before {
            Some(_) => "AND (x.created_at < ? OR (x.created_at = ? AND x.id < ?))",
            None => "",
        };
        let newest = "ORDER BY x.created_at DESC, x.id DESC LIMIT ?";
        let sql = format!(
            "SELECT * FROM (SELECT * FROM ({CAME_IN} WHERE x.endpoint_id = ? {older} {newest}) a \
             UNION ALL SELECT * FROM ({WENT_OUT} WHERE x.endpoint_id = ? {older} {newest}) b) x \
             {newest}"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for _ in 0..2 {
            query = query.bind(endpoint.to_string());
            if let Some((at, id)) = before {
                query = query.bind(at.to_owned()).bind(at.to_owned());
                query = query.bind(id.to_string());
            }
            query = query.bind(most);
        }
        let rows = query.bind(most).fetch_all(self.pool()).await?;
        rows.iter().map(happened).collect()
    }

    /// A message that came in.
    pub async fn chat_delivery(&self, endpoint: Uuid, id: Uuid) -> StoreResult<Option<Happened>> {
        let sql = format!("{CAME_IN} WHERE x.endpoint_id = ? AND x.id = ?");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(endpoint.to_string())
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(happened).transpose()
    }

    /// Has the agent woken once more for a message for which it could not be.
    /// Whether its writer may still have that is looked at right before.
    pub async fn hear_again(&self, endpoint: Uuid, delivery: Uuid) -> StoreResult<()> {
        let set = sqlx::query(
            "UPDATE chat_deliveries SET state = 'processing', attempts = 0, \
               next_attempt_at = NULL, redacted_error = NULL, updated_at = ? \
             WHERE endpoint_id = ? AND id = ? AND state = 'failed' AND person_id IS NOT NULL",
        )
        .bind(fmt_time(now()))
        .bind(endpoint.to_string())
        .bind(delivery.to_string())
        .execute(self.pool())
        .await?;
        if set.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "This delivery is already being replayed".to_owned(),
            ));
        }
        Ok(())
    }
}
