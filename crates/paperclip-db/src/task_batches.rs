//! Many tasks that are made in one go (P63). See migration 0171.

use paperclip_domain::{Issue, now};
use serde_json::json;
use sqlx::AnyConnection;
use uuid::Uuid;

use super::{IssueCreator, NewIssue, Store, StoreError, StoreResult, fmt_time};

/// With what somebody makes them only once.
#[derive(Debug, Clone)]
pub struct BatchOnce {
    /// `agent:<id>` or `user:<id>`, whose key it is.
    pub author: String,
    pub key: String,
    /// Of all that is asked for.
    pub digest: String,
}

/// The tasks of a batch by the names they had in it, as they were made.
pub type BatchTasks = Vec<(Option<String>, Uuid)>;

#[derive(Debug, Clone)]
pub enum BatchMade {
    New(Vec<Issue>),
    /// The same was asked for before.
    Before(BatchTasks),
    /// Something else was asked for with this key.
    KeyIsUsed,
}

async fn before_on(
    conn: &mut AnyConnection,
    company: Uuid,
    once: &BatchOnce,
) -> StoreResult<Option<BatchMade>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT digest, tasks FROM task_batches \
         WHERE company_id = ? AND author = ? AND idempotency_key = ?",
    )
    .bind(company.to_string())
    .bind(once.author.clone())
    .bind(once.key.clone())
    .fetch_optional(conn)
    .await?;
    let Some((digest, tasks)) = row else {
        return Ok(None);
    };
    if digest != once.digest {
        return Ok(Some(BatchMade::KeyIsUsed));
    }
    let tasks = serde_json::from_str(&tasks)
        .map_err(|err| StoreError::InvalidJson("tasks".to_owned(), err.to_string()))?;
    Ok(Some(BatchMade::Before(tasks)))
}

impl Store {
    /// What was made with this key before.
    pub async fn batch_before(
        &self,
        company: Uuid,
        once: &BatchOnce,
    ) -> StoreResult<Option<BatchMade>> {
        let mut conn = self.pool().acquire().await?;
        before_on(&mut conn, company, once).await
    }

    /// Make all of these tasks or none. Each can wait for those before it.
    pub async fn create_batch(
        &self,
        company: Uuid,
        all: &[(Uuid, &NewIssue, &IssueCreator)],
        once: Option<&BatchOnce>,
        names: &BatchTasks,
    ) -> StoreResult<BatchMade> {
        let mut tx = self.begin_tree_write(company).await?;
        if let Some(once) = once
            && let Some(before) = before_on(&mut tx, company, once).await?
        {
            return Ok(before);
        }
        let mut made = Vec::with_capacity(all.len());
        for (id, new, creator) in all {
            let trust = creator.trust.as_ref();
            Self::create_issue_in_tx(&mut tx, company, *id, new, creator, trust).await?;
            made.push(Self::get_issue_on(&mut *tx, *id).await?);
        }
        if let Some(once) = once {
            sqlx::query(
                "INSERT INTO task_batches (company_id, author, idempotency_key, digest, tasks, \
                   created_at) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(company.to_string())
            .bind(once.author.clone())
            .bind(once.key.clone())
            .bind(once.digest.clone())
            .bind(json!(names).to_string())
            .bind(fmt_time(now()))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(BatchMade::New(made))
    }
}
