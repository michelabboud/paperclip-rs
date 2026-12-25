//! What is to be posted later (P61). See migration 0169.

use std::collections::BTreeMap;

use paperclip_domain::now;
use serde_json::{Value, json};
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::channels::{ChannelUser, channel_for_post_on};
use super::{Store, StoreError, StoreResult, fmt_time, int, json_text, opt_text, parse_uuid, text};

/// So long somebody has to post one that is due.
const ONE_POST: Duration = Duration::minutes(5);
/// When something that is to be posted once is tried again.
const AGAIN: Duration = Duration::minutes(1);
/// So often in a row it can go wrong.
const MOST_TRIES: i64 = 5;
/// So many are shown.
const MOST_SHOWN: i64 = 500;

const COLUMNS: &str = "id, company_id, target, issue_id, message, post_only, kv_labels, \
     interval_ms, until_at, next_run_at, last_run_at, run_count, error, status, author_user_id, \
     author_agent_id, author_profile, came_with, asked_scopes, created_at";

#[derive(Debug, Clone, PartialEq)]
pub struct ScheduledPost {
    pub id: Uuid,
    pub company: Uuid,
    pub target: String,
    pub task: Option<Uuid>,
    pub message: String,
    pub is_post_only: bool,
    pub labels: BTreeMap<String, String>,
    /// In milliseconds, if again and again.
    pub every: Option<i64>,
    pub until: Option<String>,
    pub next: String,
    pub last: Option<String>,
    pub count: i64,
    pub error: Option<String>,
    pub status: String,
    pub user: Option<String>,
    pub agent: Option<Uuid>,
    pub profile: Option<String>,
    /// With what the author came.
    pub came_with: Value,
    pub asked: Option<String>,
    pub created_at: String,
}

fn post_of(row: &AnyRow) -> StoreResult<ScheduledPost> {
    let id = |name: &str| -> StoreResult<Option<Uuid>> {
        opt_text(row, name)?
            .map(|id| parse_uuid(name, &id))
            .transpose()
    };
    let labels = serde_json::from_value(json_text(row, "kv_labels")?)
        .map_err(|err| StoreError::InvalidData("kv_labels".to_owned(), err.to_string()))?;
    let every: Option<i64> = sqlx::Row::try_get(row, "interval_ms")?;
    Ok(ScheduledPost {
        id: parse_uuid("id", &text(row, "id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        target: text(row, "target")?,
        task: id("issue_id")?,
        message: text(row, "message")?,
        is_post_only: int(row, "post_only")? != 0,
        labels,
        every,
        until: opt_text(row, "until_at")?,
        next: text(row, "next_run_at")?,
        last: opt_text(row, "last_run_at")?,
        count: int(row, "run_count")?,
        error: opt_text(row, "error")?,
        status: text(row, "status")?,
        user: opt_text(row, "author_user_id")?,
        agent: id("author_agent_id")?,
        profile: opt_text(row, "author_profile")?,
        came_with: json_text(row, "came_with")?,
        asked: opt_text(row, "asked_scopes")?,
        created_at: text(row, "created_at")?,
    })
}

/// Why something was not posted.
#[derive(Debug, Clone)]
pub struct NotPosted {
    pub why: String,
    /// It cannot go well later either.
    pub for_good: bool,
}

impl Store {
    /// Save one, whose `status`, `count`, `last` and `error` do not matter,
    /// unless its author has `most` that wait already.
    pub async fn schedule_post(&self, new: &ScheduledPost, most: i64) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let agent = new.agent.map(|id| id.to_string());
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM scheduled_board_posts WHERE company_id = ? \
             AND status = 'scheduled' AND COALESCE(author_agent_id, '') = ? \
             AND COALESCE(author_user_id, '') = ?",
        )
        .bind(new.company.to_string())
        .bind(agent.clone().unwrap_or_default())
        .bind(new.user.clone().unwrap_or_default())
        .fetch_one(&mut *tx)
        .await?;
        if count >= most {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO scheduled_board_posts (id, company_id, target, issue_id, message, \
               post_only, kv_labels, interval_ms, until_at, next_run_at, author_user_id, \
               author_agent_id, author_profile, came_with, asked_scopes, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new.id.to_string())
        .bind(new.company.to_string())
        .bind(new.target.clone())
        .bind(new.task.map(|id| id.to_string()))
        .bind(new.message.clone())
        .bind(i64::from(new.is_post_only))
        .bind(json!(new.labels).to_string())
        .bind(new.every)
        .bind(new.until.clone())
        .bind(new.next.clone())
        .bind(new.user.clone())
        .bind(agent)
        .bind(new.profile.clone())
        .bind(new.came_with.to_string())
        .bind(new.asked.clone())
        .bind(new.created_at.clone())
        .bind(new.created_at.clone())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn scheduled_post(
        &self,
        company: Uuid,
        id: Uuid,
    ) -> StoreResult<Option<ScheduledPost>> {
        let sql =
            format!("SELECT {COLUMNS} FROM scheduled_board_posts WHERE company_id = ? AND id = ?");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(post_of).transpose()
    }

    /// Those of a company, or to one channel by its name or one task by its id
    /// there, first those that wait.
    pub async fn scheduled_posts(
        &self,
        company: Uuid,
        target: Option<&str>,
    ) -> StoreResult<Vec<ScheduledPost>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM scheduled_board_posts WHERE company_id = ? \
             AND (? = '' OR target = ? OR issue_id = ?) \
             ORDER BY CASE status WHEN 'scheduled' THEN 0 ELSE 1 END, next_run_at, id \
             LIMIT CAST(? AS INTEGER)"
        );
        let target = target.unwrap_or_default();
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(target.to_owned())
            .bind(target.to_owned())
            .bind(target.to_owned())
            .bind(MOST_SHOWN)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(post_of).collect()
    }

    /// Returns whether it waited.
    pub async fn cancel_scheduled_post(&self, id: Uuid) -> StoreResult<bool> {
        let done = sqlx::query(
            "UPDATE scheduled_board_posts SET status = 'cancelled', updated_at = ? \
             WHERE id = ? AND status = 'scheduled'",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// One that is due and that nobody else posts now.
    pub async fn take_due_post(&self, at: OffsetDateTime) -> StoreResult<Option<ScheduledPost>> {
        let mut tx = self.begin_write().await?;
        let sql = format!(
            "SELECT {COLUMNS} FROM scheduled_board_posts WHERE status = 'scheduled' \
             AND next_run_at <= ? AND (taken_until IS NULL OR taken_until <= ?) \
             ORDER BY next_run_at, id LIMIT 1"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(fmt_time(at))
            .bind(fmt_time(at))
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else { return Ok(None) };
        let id = text(&row, "id")?;
        sqlx::query("UPDATE scheduled_board_posts SET taken_until = ? WHERE id = ?")
            .bind(fmt_time(at + ONE_POST))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        post_of(&row).map(Some)
    }

    /// What became of one that was due. If it was cancelled meanwhile, it stays
    /// so.
    pub async fn settle_due_post(
        &self,
        id: Uuid,
        at: OffsetDateTime,
        done: Result<(), &NotPosted>,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT interval_ms, until_at, next_run_at, tries FROM scheduled_board_posts \
             WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else { return Ok(()) };
        let every: Option<i64> = sqlx::Row::try_get(&row, "interval_ms")?;
        let until = opt_text(&row, "until_at")?;
        let next = every
            .map(|every| fmt_time(at + Duration::milliseconds(every)))
            .filter(|next| until.as_ref().is_none_or(|until| next <= until));
        let (tries, status, next) = match (done, next) {
            (Ok(()), Some(next)) => (0, "scheduled", next),
            (Ok(()), None) => (0, "completed", text(&row, "next_run_at")?),
            (Err(not), next) => {
                let tries = int(&row, "tries")? + 1;
                // One that is to come again and again just waits for its next time.
                let next = match every {
                    Some(_) => next,
                    None => Some(fmt_time(at + AGAIN)),
                };
                match next.filter(|_| !not.for_good && tries < MOST_TRIES) {
                    Some(next) => (tries, "scheduled", next),
                    None => (tries, "failed", text(&row, "next_run_at")?),
                }
            }
        };
        sqlx::query(
            "UPDATE scheduled_board_posts SET \
               status = CASE status WHEN 'scheduled' THEN ? ELSE status END, next_run_at = ?, \
               tries = CAST(? AS INTEGER), error = ?, run_count = run_count + CAST(? AS INTEGER), \
               last_run_at = COALESCE(?, last_run_at), taken_until = NULL, updated_at = ? \
             WHERE id = ?",
        )
        .bind(status)
        .bind(next)
        .bind(tries)
        .bind(done.err().map(|not| not.why.clone()))
        .bind(i64::from(done.is_ok()))
        .bind(done.is_ok().then(|| fmt_time(at)))
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Whether somebody may file something in a channel, which is not made for
    /// that yet.
    pub async fn may_post_in(
        &self,
        company: Uuid,
        (who, path): &(ChannelUser, String),
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let could = channel_for_post_on(&mut tx, company, who, path).await?;
        tx.rollback().await?;
        Ok(could.is_ok())
    }
}
