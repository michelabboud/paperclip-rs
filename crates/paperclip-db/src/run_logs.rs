//! What a run said, as one log that is read by bytes (P18; TS
//! `run-log-store.ts`). TS keeps a file with one line of JSON for each piece
//! of output. Here the pieces are events, and each knows where its line ends.

use paperclip_domain::now;
use sqlx::Row;
use time::Duration;
use uuid::Uuid;

use super::{Store, StoreResult, int, opt_text, parse_time, text};

/// More of a message is not kept in one event.
pub const MOST_CHARS: usize = 8192;
/// Events read at once.
const PAGE: i64 = 64;
/// How long an event that is missing between two others is waited for. Two
/// can be written in the other order than they were counted.
const LATE: Duration = Duration::seconds(10);

/// A part of a log, of whole characters.
#[derive(Debug, PartialEq, Eq)]
pub struct LogPart {
    pub content: String,
    /// Where the next part begins, unless it is right after this one and there
    /// is nothing yet.
    pub next: Option<i64>,
}

/// Always as long for the same words, whatever the number of the event is.
pub(super) fn line(at: &str, stream: Option<&str>, chunk: &str, seq: i64) -> String {
    let quoted = |text: &str| serde_json::Value::from(text).to_string();
    format!(
        "{{\"ts\":{},\"stream\":{},\"chunk\":{},\"seq\":{seq:>6}}}\n",
        quoted(at),
        quoted(stream.unwrap_or("system")),
        quoted(chunk),
    )
}

impl Store {
    /// The log of a run from byte `offset`, about `limit` bytes. With
    /// `whole_line` also what is before that on the same line.
    pub async fn run_log(
        &self,
        run: Uuid,
        offset: i64,
        limit: usize,
        whole_line: bool,
    ) -> StoreResult<LogPart> {
        let offset = offset.max(0);
        let mut content = String::new();
        // Where this part begins and ends in the log.
        let (mut begin, mut end) = (offset, offset);
        // Where the last line that was read ends, and what the next page comes
        // after: an end where lines have one, and else a number.
        let is_counted = self.run_log_bytes(run).await?.is_some();
        let (mut at, mut last) = (0, if is_counted { offset } else { 0 });
        let mut more = false;
        let sql = if is_counted {
            "SELECT seq, stream, message, created_at, log_end FROM heartbeat_run_events \
             WHERE run_id = ? AND log_end > ? AND message IS NOT NULL ORDER BY log_end LIMIT ?"
        } else {
            "SELECT seq, stream, message, created_at, log_end FROM heartbeat_run_events \
             WHERE run_id = ? AND seq > ? AND event_type = 'log' AND message IS NOT NULL \
             ORDER BY seq LIMIT ?"
        };
        'read: loop {
            let rows = sqlx::query(sql)
                .bind(run.to_string())
                .bind(last)
                .bind(PAGE)
                .fetch_all(self.pool())
                .await?;
            for row in &rows {
                let seq = int(row, "seq")?;
                let created_at = text(row, "created_at")?;
                let message = text(row, "message")?;
                let line = line(
                    &created_at,
                    opt_text(row, "stream")?.as_deref(),
                    &message,
                    seq,
                );
                let stored: Option<i64> = row.try_get("log_end")?;
                last = stored.filter(|_| is_counted).unwrap_or(seq);
                let start = stored.map_or(at, |stored| stored - line.len() as i64);
                if start > at.max(offset) && now() - parse_time("created_at", &created_at)? < LATE {
                    break 'read;
                }
                at = start + line.len() as i64;
                if at <= offset {
                    continue;
                }
                if content.len() >= limit {
                    more = true;
                    break 'read;
                }
                let is_first = content.is_empty();
                let skipped = usize::try_from(offset - start).unwrap_or(0);
                let from = line.ceil_char_boundary(skipped);
                let room = limit - content.len();
                let mut to = line.floor_char_boundary((from + room).min(line.len()));
                if to == from && is_first {
                    // One character at least, or a reader never comes to the end.
                    to = line.ceil_char_boundary(from + 1);
                }
                let shown = if whole_line && is_first { 0 } else { from };
                if is_first {
                    begin = start + shown as i64;
                }
                content.push_str(&line[shown..to]);
                end = start + to as i64;
                if to < line.len() {
                    more = true;
                    break 'read;
                }
            }
            if rows.len() < PAGE as usize {
                break;
            }
        }
        let is_next = begin == offset && end == offset + content.len() as i64;
        Ok(LogPart {
            content,
            next: (more || !is_next).then_some(end),
        })
    }

    /// How many bytes the log of a run has.
    pub async fn run_log_bytes(&self, run: Uuid) -> StoreResult<Option<i64>> {
        let found: Option<Option<i64>> =
            sqlx::query_scalar("SELECT log_bytes FROM heartbeat_runs WHERE id = ?")
                .bind(run.to_string())
                .fetch_optional(self.pool())
                .await?;
        Ok(found.flatten())
    }
}
