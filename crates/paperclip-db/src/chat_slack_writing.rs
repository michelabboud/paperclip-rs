//! What agents do in Slack, and where it may go (P122, plan
//! `docs/plans/parity/p122-slack-writing.md`; TS `connectors/slack-writes.ts`
//! and `slackPublicationAllowed`).

use paperclip_domain::now;
use serde_json::Value;
use sqlx::any::AnyRow;
use time::Duration;
use uuid::Uuid;

use super::chat_slack_reading::{RunOnTask, SlackRights};
use super::{Store, StoreError, StoreResult, fmt_time, new_id, opt_text, parse_uuid, text};

/// Whoever sent it is gone after that, and nobody knows whether it arrived.
const LONGEST_SENDING: Duration = Duration::minutes(5);

/// What Slack is to do.
#[derive(Debug, Clone, Copy)]
pub struct NewSlackWrite<'a> {
    pub tool: &'a str,
    pub key: &'a str,
    pub hash: &'a str,
    pub channel: Option<&'a str>,
    pub thread: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackWrite {
    pub id: Uuid,
    pub tool: String,
    pub key: String,
    pub channel: Option<String>,
    pub thread: Option<String>,
    /// `sending`, `done`, `failed` or `uncertain`.
    pub status: String,
    pub code: Option<String>,
    pub retry_at: Option<String>,
    pub receipt: Value,
}

/// What is to happen with something that is to be done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begun {
    /// Now, by whoever asked.
    Go(Uuid),
    /// Nothing, as it was asked for before.
    Before(SlackWrite),
    /// The key belongs to something else.
    KeyIsUsed,
}

/// What became of it.
#[derive(Debug, Clone, Copy)]
pub enum Became<'a> {
    Done(&'a Value),
    Failed {
        code: &'a str,
        /// In so many seconds it can be tried again.
        again_in: Option<i64>,
    },
    Uncertain,
}

const COLUMNS: &str = "id, tool, request_key, request_hash, account_id, channel, thread, status, code, retry_at, receipt";

fn write_from(row: &AnyRow) -> StoreResult<SlackWrite> {
    let receipt = text(row, "receipt")?;
    let receipt = serde_json::from_str(&receipt)
        .map_err(|err| StoreError::InvalidJson("receipt".to_owned(), err.to_string()))?;
    Ok(SlackWrite {
        id: parse_uuid("id", &text(row, "id")?)?,
        tool: text(row, "tool")?,
        key: text(row, "request_key")?,
        channel: opt_text(row, "channel")?,
        thread: opt_text(row, "thread")?,
        status: text(row, "status")?,
        code: opt_text(row, "code")?,
        retry_at: opt_text(row, "retry_at")?,
        receipt,
    })
}

/// What a key stands for, for who says it again.
fn was_before(row: &AnyRow, hash: &str, account: &str) -> StoreResult<Begun> {
    let is_same = text(row, "request_hash")? == hash && text(row, "account_id")? == account;
    Ok(match is_same {
        true => Begun::Before(write_from(row)?),
        false => Begun::KeyIsUsed,
    })
}

impl Store {
    /// Files what Slack is to do, once for each key.
    pub async fn begin_slack_write(
        &self,
        of: RunOnTask,
        rights: &SlackRights,
        new: NewSlackWrite<'_>,
    ) -> StoreResult<Begun> {
        let (id, stamp) = (new_id(), fmt_time(now()));
        self.forget_old_sending(rights.endpoint.id, of.task).await?;
        let made = sqlx::query(
            "INSERT INTO chat_slack_writes (id, company_id, endpoint_id, issue_id, run_id, \
               agent_id, account_id, tool, request_key, request_hash, channel, thread, status, \
               created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'sending', ?, ?) \
             ON CONFLICT (endpoint_id, issue_id, request_key) DO NOTHING",
        )
        .bind(id.to_string())
        .bind(of.company.to_string())
        .bind(rights.endpoint.id.to_string())
        .bind(of.task.to_string())
        .bind(of.run.to_string())
        .bind(of.agent.to_string())
        .bind(rights.account.clone())
        .bind(new.tool.to_owned())
        .bind(new.key.to_owned())
        .bind(new.hash.to_owned())
        .bind(new.channel.map(str::to_owned))
        .bind(new.thread.map(str::to_owned))
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(self.pool())
        .await?;
        if made.rows_affected() > 0 {
            return Ok(Begun::Go(id));
        }
        // Slack said that it did not do this one, and when to try again.
        let again = sqlx::query(
            "UPDATE chat_slack_writes SET status = 'sending', code = NULL, retry_at = NULL, \
               run_id = ?, updated_at = ? \
             WHERE endpoint_id = ? AND issue_id = ? AND request_key = ? AND request_hash = ? \
               AND account_id = ? AND status = 'failed' AND retry_at <= ?",
        )
        .bind(of.run.to_string())
        .bind(stamp.clone())
        .bind(rights.endpoint.id.to_string())
        .bind(of.task.to_string())
        .bind(new.key.to_owned())
        .bind(new.hash.to_owned())
        .bind(rights.account.clone())
        .bind(stamp)
        .execute(self.pool())
        .await?;
        let sql = format!(
            "SELECT {COLUMNS} FROM chat_slack_writes \
             WHERE endpoint_id = ? AND issue_id = ? AND request_key = ?"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(rights.endpoint.id.to_string())
            .bind(of.task.to_string())
            .bind(new.key.to_owned())
            .fetch_one(self.pool())
            .await?;
        let before = write_from(&row)?;
        if again.rows_affected() > 0 {
            return Ok(Begun::Go(before.id));
        }
        was_before(&row, new.hash, &rights.account)
    }

    /// What there is with this key already, unless it is to be tried again now.
    pub async fn slack_write_before(
        &self,
        rights: &SlackRights,
        task: Uuid,
        (key, hash): (&str, &str),
    ) -> StoreResult<Option<Begun>> {
        self.forget_old_sending(rights.endpoint.id, task).await?;
        let sql = format!(
            "SELECT {COLUMNS} FROM chat_slack_writes \
             WHERE endpoint_id = ? AND issue_id = ? AND request_key = ? \
               AND NOT (status = 'failed' AND COALESCE(retry_at, '9') <= ?)"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(rights.endpoint.id.to_string())
            .bind(task.to_string())
            .bind(key.to_owned())
            .bind(fmt_time(now()))
            .fetch_optional(self.pool())
            .await?;
        row.as_ref()
            .map(|row| was_before(row, hash, &rights.account))
            .transpose()
    }

    /// Notes what became of something that was being sent, or was not certain.
    pub async fn end_slack_write(&self, id: Uuid, became: Became<'_>) -> StoreResult<()> {
        let at = now();
        let nothing = Value::Object(serde_json::Map::new());
        let (status, code, again, receipt) = match became {
            Became::Done(receipt) => ("done", None, None, receipt),
            Became::Failed { code, again_in } => {
                let again = again_in.map(|wait| fmt_time(at + Duration::seconds(wait)));
                ("failed", Some(code), again, &nothing)
            }
            Became::Uncertain => ("uncertain", None, None, &nothing),
        };
        sqlx::query(
            "UPDATE chat_slack_writes SET status = ?, code = ?, retry_at = ?, receipt = ?, \
               updated_at = ? WHERE id = ? AND status IN ('sending', 'uncertain')",
        )
        .bind(status)
        .bind(code.map(str::to_owned))
        .bind(again)
        .bind(receipt.to_string())
        .bind(fmt_time(at))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn forget_old_sending(&self, endpoint: Uuid, task: Uuid) -> StoreResult<()> {
        let at = now();
        sqlx::query(
            "UPDATE chat_slack_writes SET status = 'uncertain', updated_at = ? \
             WHERE endpoint_id = ? AND issue_id = ? AND status = 'sending' AND updated_at < ?",
        )
        .bind(fmt_time(at))
        .bind(endpoint.to_string())
        .bind(task.to_string())
        .bind(fmt_time(at - LONGEST_SENDING))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Something that was done for the same person on the same task.
    pub async fn slack_write(
        &self,
        rights: &SlackRights,
        task: Uuid,
        id: Uuid,
    ) -> StoreResult<Option<SlackWrite>> {
        self.forget_old_sending(rights.endpoint.id, task).await?;
        let sql = format!(
            "SELECT {COLUMNS} FROM chat_slack_writes \
             WHERE id = ? AND endpoint_id = ? AND issue_id = ? AND account_id = ?"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.to_string())
            .bind(rights.endpoint.id.to_string())
            .bind(task.to_string())
            .bind(rights.account.clone())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(write_from).transpose()
    }

    /// Whether a canvas or list was made on this task, in this channel and for the
    /// same person.
    pub async fn is_slack_document_made(
        &self,
        rights: &SlackRights,
        task: Uuid,
        (channel, document): (&str, &str),
    ) -> StoreResult<bool> {
        let receipts: Vec<String> = sqlx::query_scalar(
            "SELECT receipt FROM chat_slack_writes WHERE endpoint_id = ? AND issue_id = ? \
               AND account_id = ? AND channel = ? AND status = 'done' \
               AND tool IN ('slack_create_canvas', 'slack_create_list')",
        )
        .bind(rights.endpoint.id.to_string())
        .bind(task.to_string())
        .bind(rights.account.clone())
        .bind(channel.to_owned())
        .fetch_all(self.pool())
        .await?;
        Ok(receipts.iter().any(|receipt| {
            let receipt: Value = serde_json::from_str(receipt).unwrap_or_default();
            receipt["canvasId"] == document || receipt["listId"] == document
        }))
    }

    /// Whether answers are switched on in a channel.
    pub async fn is_slack_channel_on(&self, endpoint: Uuid, channel: &str) -> StoreResult<bool> {
        let on: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM chat_endpoint_resources WHERE endpoint_id = ? \
               AND provider_resource_id = ? AND availability = 'available' AND enabled = 1 LIMIT 1",
        )
        .bind(endpoint.to_string())
        .bind(channel.to_owned())
        .fetch_optional(self.pool())
        .await?;
        Ok(on.is_some())
    }

    /// Whether what a task knows may be told in a channel. What it read where not
    /// everybody may look goes back there, or to who had it read. That also
    /// counts for the task that it is a part of and all other parts of that, as
    /// they tell each other.
    pub async fn may_tell_in_slack(
        &self,
        rights: &SlackRights,
        task: Uuid,
        channel: &str,
        is_theirs: bool,
    ) -> StoreResult<bool> {
        let kept: Option<i64> = sqlx::query_scalar(
            "WITH RECURSIVE up(id) AS ( \
               SELECT id FROM issues WHERE id = ? AND company_id = ? \
               UNION SELECT i.parent_id FROM up JOIN issues i ON i.id = up.id \
                 WHERE i.parent_id IS NOT NULL), \
             down(id) AS ( \
               SELECT id FROM up UNION SELECT i.id FROM down JOIN issues i ON i.parent_id = down.id \
                 AND i.company_id = ?) \
             SELECT 1 FROM chat_slack_sources s \
             WHERE s.company_id = ? AND s.issue_id IN (SELECT id FROM down) \
               AND s.channel <> ? AND COALESCE(s.direct_channel, '') <> ? \
               AND NOT (? = 1 AND s.account_id = ?) LIMIT 1",
        )
        .bind(task.to_string())
        .bind(rights.endpoint.company_id.to_string())
        .bind(rights.endpoint.company_id.to_string())
        .bind(rights.endpoint.company_id.to_string())
        .bind(channel.to_owned())
        .bind(channel.to_owned())
        .bind(i64::from(is_theirs))
        .bind(rights.account.clone())
        .fetch_optional(self.pool())
        .await?;
        Ok(kept.is_none())
    }
}
