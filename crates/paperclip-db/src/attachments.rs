//! The files of tasks and of comments on them (W2-07; TS `services/issues.ts`,
//! the attachment parts).

use std::collections::BTreeSet;

use paperclip_domain::{new_id, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::assets::{Asset, Doer, asset_from, insert_asset_on, require_open_run_on};
use super::{IssueCreator, Store, StoreError, StoreResult, fmt_time, opt_text, parse_uuid, text};

/// Whom the server takes for the author where nobody signs in.
const OPERATOR: &str = "local-board";
/// The address of a file, as people paste it into a text.
const ASSET_PATH: &str = "/api/assets/";
const ID_LENGTH: usize = 36;
const BOUND: &str = "Comment attachments are already bound to another comment";

const SELECT: &str = "SELECT a.*, t.id AS attachment_id, t.issue_id, t.issue_comment_id, \
                      t.originating_run_id, t.created_at AS attached_at, \
                      t.updated_at AS changed_at, t.source_trust AS file_trust \
                      FROM issue_attachments t JOIN assets a \
                      ON a.id = t.asset_id AND a.company_id = t.company_id";

#[derive(Debug, Clone)]
pub struct Attachment {
    pub id: Uuid,
    pub issue: Uuid,
    pub comment: Option<String>,
    /// The run that brought it.
    pub run: Option<String>,
    pub attached_at: String,
    pub changed_at: String,
    /// How far to trust it, if a run without trust brought it.
    pub source_trust: Option<Value>,
    pub file: Asset,
}

/// A file that was kept for a task.
#[derive(Debug)]
pub struct NewAttachment<'a> {
    pub file: &'a Asset,
    pub issue: Uuid,
    pub comment: Option<Uuid>,
    /// It belongs to the task itself, not to a comment that is being written.
    pub is_of_issue: bool,
    /// How far to trust what the run made.
    pub source_trust: Option<&'a Value>,
}

pub fn content_path(attachment: Uuid) -> String {
    format!("/api/attachments/{attachment}/content")
}

fn attachment_from(row: &AnyRow) -> StoreResult<Attachment> {
    Ok(Attachment {
        id: parse_uuid("attachment_id", &text(row, "attachment_id")?)?,
        issue: parse_uuid("issue_id", &text(row, "issue_id")?)?,
        comment: opt_text(row, "issue_comment_id")?,
        run: opt_text(row, "originating_run_id")?,
        attached_at: text(row, "attached_at")?,
        changed_at: text(row, "changed_at")?,
        source_trust: opt_text(row, "file_trust")?
            .map(|trust| serde_json::from_str(&trust))
            .transpose()
            .map_err(|err| wrong(&format!("source_trust: {err}")))?,
        file: asset_from(row)?,
    })
}

impl Attachment {
    pub fn shown(&self) -> Value {
        let (path, file) = (content_path(self.id), &self.file);
        json!({
            "id": self.id,
            "companyId": file.company_id,
            "issueId": self.issue,
            "issueCommentId": self.comment,
            "originatingRunId": self.run,
            "assetId": file.id,
            "provider": file.provider,
            "objectKey": file.object_key,
            "contentType": file.content_type,
            "byteSize": file.byte_size,
            "sha256": file.sha256,
            "originalFilename": file.original_filename,
            "createdByAgentId": file.created_by_agent_id,
            "createdByUserId": file.created_by_user_id,
            "createdAt": self.attached_at,
            "updatedAt": self.changed_at,
            "contentPath": path,
            "openPath": path,
            "downloadPath": format!("{path}?download=1"),
        })
    }
}

fn wrong(why: &str) -> StoreError {
    StoreError::InvalidData("attachment".to_owned(), why.to_owned())
}

/// An agent adds files only to what it says itself in the same run.
async fn require_comment_on(
    conn: &mut AnyConnection,
    comment: Uuid,
    new: &NewAttachment<'_>,
    by: &Doer,
) -> StoreResult<()> {
    let row = sqlx::query(
        "SELECT company_id, issue_id, author_agent_id, created_by_run_id FROM issue_comments \
         WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(comment.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let row = row.ok_or_else(|| StoreError::NotFound(format!("comment {comment}")))?;
    let (company, issue) = (new.file.company_id.to_string(), new.issue.to_string());
    if text(&row, "company_id")? != company || text(&row, "issue_id")? != issue {
        return Err(wrong(
            "Attachment comment must belong to same issue and company",
        ));
    }
    if let Some(agent) = by.agent {
        let author = opt_text(&row, "author_agent_id")?;
        let run = opt_text(&row, "created_by_run_id")?;
        let is_own = author == Some(agent.to_string())
            && by.run.is_some_and(|by| run == Some(by.to_string()));
        if !is_own {
            return Err(wrong(
                "Agent attachment comments must belong to the same agent and current run",
            ));
        }
    }
    Ok(())
}

/// Give files that were uploaded for a task to a comment on it.
pub(super) async fn give_to_comment_on(
    conn: &mut AnyConnection,
    (company, issue, comment): (Uuid, Uuid, Uuid),
    files: &[Uuid],
    by: &Doer,
) -> StoreResult<()> {
    for file in files {
        let sql = format!("{SELECT} WHERE t.id = ? AND t.issue_id = ? AND t.company_id = ?");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(file.to_string())
            .bind(issue.to_string())
            .bind(company.to_string())
            .fetch_optional(&mut *conn)
            .await?;
        let found = row.as_ref().map(attachment_from).transpose()?;
        let found = found
            .ok_or_else(|| wrong("Comment attachments must belong to the same task and company"))?;
        if found.comment.is_some() {
            return Err(StoreError::Conflict(BOUND.to_owned()));
        }
        if let Some(agent) = by.agent {
            let is_own = found.file.created_by_agent_id == Some(agent.to_string())
                && by.run.is_some_and(|run| found.run == Some(run.to_string()));
            if !is_own {
                return Err(wrong(
                    "Agent comment attachments must originate from the same agent and current run",
                ));
            }
        }
        let given = sqlx::query(
            "UPDATE issue_attachments SET issue_comment_id = ?, issue_level = 0, updated_at = ? \
             WHERE id = ? AND issue_comment_id IS NULL",
        )
        .bind(comment.to_string())
        .bind(fmt_time(now()))
        .bind(file.to_string())
        .execute(&mut *conn)
        .await?;
        // Another comment was faster.
        if given.rows_affected() != 1 {
            return Err(StoreError::Conflict(BOUND.to_owned()));
        }
    }
    Ok(())
}

/// The files that a text shows, by their address.
fn pasted(text: &str) -> BTreeSet<Uuid> {
    let after = text.match_indices(ASSET_PATH);
    let ids = after.filter_map(|(at, _)| {
        let rest = &text[at + ASSET_PATH.len()..];
        let id = rest.get(..ID_LENGTH)?;
        rest[ID_LENGTH..].starts_with("/content").then_some(id)
    });
    ids.filter_map(|id| Uuid::parse_str(id).ok()).collect()
}

/// Pictures that the author pasted while writing become files of the task, so
/// that all who read it see them. Whose words they save may be another's:
/// only what they wrote themselves counts, and not what was there `before`.
pub(super) async fn take_drafts_on(
    conn: &mut AnyConnection,
    company: Uuid,
    issue: Uuid,
    (before, words): (Option<&str>, Option<&str>),
    by: &IssueCreator,
) -> StoreResult<()> {
    if !by.wrote {
        return Ok(());
    }
    let user = match &by.user_id {
        Some(user) => Some(user.clone()),
        None if by.is_operator => Some(OPERATOR.to_owned()),
        None => None,
    };
    let agent = by.agent_id.map(|agent| agent.to_string());
    let (column, author) = match (user, agent) {
        (_, Some(agent)) => ("created_by_agent_id", agent),
        (Some(user), None) => ("created_by_user_id", user),
        (None, None) => return Ok(()),
    };
    let known = pasted(before.unwrap_or_default());
    let files = pasted(words.unwrap_or_default());
    // What an agent uploads belongs to whom it works for, too.
    let person = by.responsible_user_id.clone();
    for file in files.difference(&known) {
        let stamp = fmt_time(now());
        // A file belongs to one task, so nobody can take it from there.
        let sql = format!(
            "INSERT INTO issue_attachments (id, company_id, issue_id, asset_id, issue_level, \
               source_trust, created_at, updated_at) \
             SELECT ?, a.company_id, ?, a.id, 1, ?, ?, ? FROM assets a \
             WHERE a.id = ? AND a.company_id = ? AND a.{column} = ? AND a.object_key LIKE ? \
               AND (a.created_by_agent_id IS NULL OR a.created_by_user_id IS NULL \
                 OR a.created_by_user_id = ?) \
             ON CONFLICT (asset_id) DO NOTHING"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(new_id().to_string())
            .bind(issue.to_string())
            .bind(by.trust.as_ref().map(Value::to_string))
            .bind(stamp.clone())
            .bind(stamp)
            .bind(file.to_string())
            .bind(company.to_string())
            .bind(author.clone())
            .bind(format!("{company}/assets/issues/drafts/%"))
            .bind(person.clone())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The files of a task that is deleted go with it.
pub(super) async fn drop_files_on(
    conn: &mut AnyConnection,
    issue: Uuid,
) -> StoreResult<Vec<Attachment>> {
    let sql = format!("{SELECT} WHERE t.issue_id = ?");
    let gone = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(issue.to_string())
        .fetch_all(&mut *conn)
        .await?;
    let gone = gone.iter().map(attachment_from).collect::<Result<_, _>>()?;
    sqlx::query(
        "DELETE FROM assets WHERE id IN \
         (SELECT asset_id FROM issue_attachments WHERE issue_id = ?)",
    )
    .bind(issue.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(gone)
}

impl Store {
    /// The tasks a file is attached to, as their file.
    pub async fn attachments_with_asset(&self, asset: &Asset) -> StoreResult<Vec<Attachment>> {
        let sql = format!("{SELECT} WHERE t.asset_id = ? AND t.company_id = ?");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(asset.id.to_string())
            .bind(asset.company_id.to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(attachment_from).collect()
    }

    /// The files of a task, the last one first.
    pub async fn task_files(&self, issue: Uuid) -> StoreResult<Vec<Attachment>> {
        let sql = format!("{SELECT} WHERE t.issue_id = ? ORDER BY t.created_at DESC, t.id DESC");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(issue.to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(attachment_from).collect()
    }

    pub async fn task_file(&self, id: Uuid) -> StoreResult<Option<Attachment>> {
        let sql = format!("{SELECT} WHERE t.id = ?");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(attachment_from).transpose()
    }

    /// Attach a file to a task. What a run brings is a result of its work.
    pub async fn attach_file(&self, new: &NewAttachment<'_>, by: &Doer) -> StoreResult<Attachment> {
        let id = new_id();
        let file = new.file;
        let company = file.company_id.to_string();
        let stamp = file.created_at.clone();
        let trust = new.source_trust.map(Value::to_string);
        let mut tx = self.begin_write().await?;
        require_open_run_on(&mut tx, file.company_id, by, self.sqlite).await?;
        let task = sqlx::query("SELECT id FROM issues WHERE id = ? AND company_id = ?")
            .bind(new.issue.to_string())
            .bind(company.clone())
            .fetch_optional(&mut *tx)
            .await?;
        if task.is_none() {
            return Err(StoreError::Conflict("The task was deleted".to_owned()));
        }
        if let Some(comment) = new.comment {
            require_comment_on(&mut tx, comment, new, by).await?;
        }
        insert_asset_on(&mut tx, file).await?;
        sqlx::query(
            "INSERT INTO issue_attachments (id, company_id, issue_id, asset_id, \
               issue_comment_id, originating_run_id, issue_level, source_trust, created_at, \
               updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company.clone())
        .bind(new.issue.to_string())
        .bind(file.id.to_string())
        .bind(new.comment.map(|comment| comment.to_string()))
        .bind(by.run.map(|run| run.to_string()))
        .bind(i64::from(new.is_of_issue && new.comment.is_none()))
        .bind(trust.clone())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;
        if let Some(comment) = new.comment {
            // Whoever read it to vouch for it did not see this file.
            sqlx::query(
                "UPDATE issue_comments SET updated_at = ? WHERE id = ? AND company_id = ? \
                 AND JSON_EXTRACT(source_trust, '$.disposition') = 'quarantined'",
            )
            .bind(stamp.clone())
            .bind(comment.to_string())
            .bind(company.clone())
            .execute(&mut *tx)
            .await?;
        }
        let details = json!({
            "attachmentId": id,
            "originalFilename": file.original_filename,
            "contentType": file.content_type,
            "byteSize": file.byte_size,
        });
        self.log_file(
            &mut tx,
            file,
            new.issue,
            by,
            "issue.attachment_added",
            &details,
        )
        .await?;
        if let Some(run) = by.run {
            let product = new_id();
            let path = content_path(id);
            let about = json!({
                "attachmentId": id,
                "contentType": file.content_type,
                "byteSize": file.byte_size,
                "contentPath": path,
                "openPath": path,
                "downloadPath": format!("{path}?download=1"),
                "originalFilename": file.original_filename,
            });
            let title = file.original_filename.as_deref().unwrap_or("Attachment");
            sqlx::query(
                "INSERT INTO issue_work_products (id, company_id, issue_id, type, provider, \
                   external_id, title, status, review_state, is_primary, health_status, \
                   metadata, source_trust, created_by_run_id, created_at, updated_at) \
                 VALUES (?, ?, ?, 'artifact', 'paperclip', ?, ?, 'active', 'none', 0, 'unknown', \
                   ?, ?, ?, ?, ?)",
            )
            .bind(product.to_string())
            .bind(company)
            .bind(new.issue.to_string())
            .bind(id.to_string())
            .bind(title.to_owned())
            .bind(about.to_string())
            .bind(trust)
            .bind(run.to_string())
            .bind(stamp.clone())
            .bind(stamp)
            .execute(&mut *tx)
            .await?;
            let details = json!({
                "workProductId": product,
                "type": "artifact",
                "provider": "paperclip",
                "source": "run_attachment_upload",
            });
            let action = "issue.work_product_created";
            self.log_file(&mut tx, file, new.issue, by, action, &details)
                .await?;
        }
        tx.commit().await?;
        let made = self.task_file(id).await?;
        made.ok_or_else(|| StoreError::NotFound(format!("attachment {id}")))
    }

    /// Whether it was still there.
    pub async fn remove_task_file(&self, gone: &Attachment, by: &Doer) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let removed = sqlx::query("DELETE FROM issue_attachments WHERE id = ?")
            .bind(gone.id.to_string())
            .execute(&mut *tx)
            .await?;
        if removed.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("DELETE FROM assets WHERE id = ?")
            .bind(gone.file.id.to_string())
            .execute(&mut *tx)
            .await?;
        let details = json!({ "attachmentId": gone.id });
        let action = "issue.attachment_removed";
        self.log_file(&mut tx, &gone.file, gone.issue, by, action, &details)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn log_file(
        &self,
        conn: &mut AnyConnection,
        file: &Asset,
        issue: Uuid,
        by: &Doer,
        action: &str,
        details: &Value,
    ) -> StoreResult<()> {
        self.log_activity_on(
            conn,
            file.company_id,
            by.kind,
            &by.id,
            action,
            "issue",
            &issue.to_string(),
            by.agent,
            by.run,
            details,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_files_are_found() {
        let id = Uuid::from_u128(7);
        let text = format!(
            "![a](/api/assets/{id}/content) https://x.test/api/assets/{id}/content \
             /api/assets/{id}/other /api/assets/short/content /api/assets/é"
        );
        assert_eq!(pasted(&text), BTreeSet::from([id]));
        assert!(pasted("").is_empty());
    }
}
