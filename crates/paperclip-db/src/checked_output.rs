//! What an agent without trust made and a person checked (P100; TS
//! `routes/issues.ts`, `low-trust/promotions`).

use paperclip_domain::{new_id, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Store, StoreResult, fmt_time, opt_text, parse_time, text};

/// Parts further below a task than this are not its own (TS
/// `LOW_TRUST_ISSUE_ANCESTRY_MAX_DEPTH`).
const DEEPEST: i64 = 12;

/// What somebody checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Made {
    Comment,
    Document,
    WorkProduct,
    /// The task itself or one below it.
    Task,
}

impl Made {
    pub fn name(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::Document => "document",
            Self::WorkProduct => "work_product",
            Self::Task => "issue",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Comment => "issue_comments",
            Self::Document => "documents",
            Self::WorkProduct => "issue_work_products",
            Self::Task => "issues",
        }
    }

    /// Whether `t` belongs to a task. Takes that task.
    fn is_of(self) -> String {
        match self {
            Self::Comment => "t.issue_id = ? AND t.deleted_at IS NULL".to_owned(),
            Self::WorkProduct => "t.issue_id = ?".to_owned(),
            Self::Document => "EXISTS (SELECT 1 FROM issue_documents l \
                 WHERE l.document_id = t.id AND l.issue_id = ?)"
                .to_owned(),
            Self::Task => format!(
                "t.id IN (WITH RECURSIVE part (id, depth) AS (SELECT ?, 0 \
                   UNION SELECT c.id, part.depth + 1 FROM issues c \
                   JOIN part ON c.parent_id = part.id WHERE part.depth < {DEEPEST}) \
                 SELECT id FROM part) AND t.hidden_at IS NULL"
            ),
        }
    }
}

/// What a person says about it.
#[derive(Debug, Clone, Copy)]
pub struct Checked<'a> {
    pub company: Uuid,
    pub task: Uuid,
    pub project: Option<Uuid>,
    pub made: Made,
    pub id: Uuid,
    /// When it was last changed as far as they know.
    pub seen: Option<OffsetDateTime>,
    pub title: &'a str,
    pub summary: &'a str,
    pub person: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Promoted {
    /// The work product that says so.
    Yes(Uuid),
    /// It does not belong to this task.
    NotFound,
    /// Agents may read it anyway.
    NotHidden,
    /// It is not what they saw any more.
    Changed,
}

/// The mark of what is kept from agents, as it is saved, and when it was changed.
async fn mark_on(
    conn: &mut AnyConnection,
    checked: &Checked<'_>,
) -> StoreResult<Option<(String, OffsetDateTime)>> {
    let sql = format!(
        "SELECT t.source_trust, t.updated_at FROM {} t WHERE t.id = ? AND t.company_id = ? AND {}",
        checked.made.table(),
        checked.made.is_of()
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(checked.id.to_string())
        .bind(checked.company.to_string())
        .bind(checked.task.to_string())
        .fetch_optional(conn)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mark = opt_text(&row, "source_trust")?.unwrap_or_default();
    let at = parse_time("updated_at", &text(&row, "updated_at")?)?;
    Ok(Some((mark, at)))
}

/// The files that belong to it, which are kept from agents by themselves.
async fn release_files_on(
    conn: &mut AnyConnection,
    checked: &Checked<'_>,
    (promoted, stamp): (&str, &str),
) -> StoreResult<()> {
    let whose = match checked.made {
        Made::Comment => "f.issue_comment_id = ?",
        Made::WorkProduct => {
            "f.id = (SELECT JSON_EXTRACT(p.metadata, '$.attachmentId') \
               FROM issue_work_products p WHERE p.id = ? \
                 AND p.type = 'artifact' AND p.provider = 'paperclip')"
        }
        Made::Document | Made::Task => return Ok(()),
    };
    let sql = format!(
        "UPDATE issue_attachments AS f SET source_trust = ?, updated_at = ? \
         WHERE f.company_id = ? AND f.issue_id = ? \
           AND JSON_EXTRACT(f.source_trust, '$.disposition') = 'quarantined' AND {whose}"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(promoted.to_owned())
        .bind(stamp.to_owned())
        .bind(checked.company.to_string())
        .bind(checked.task.to_string())
        .bind(checked.id.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

impl Store {
    /// Let agents read what one without trust made, now that a person checked
    /// it, and keep what they found as a work product.
    pub async fn promote_output(&self, checked: &Checked<'_>) -> StoreResult<Promoted> {
        let mut tx = self.begin_write().await?;
        let Some((saved, changed_at)) = mark_on(&mut tx, checked).await? else {
            return Ok(Promoted::NotFound);
        };
        let mark: Value = serde_json::from_str(&saved).unwrap_or_default();
        if mark["preset"] != "low_trust_review" || mark["disposition"] != "quarantined" {
            return Ok(Promoted::NotHidden);
        }
        if checked.seen.is_some_and(|seen| seen != changed_at) {
            return Ok(Promoted::Changed);
        }
        let stamp = fmt_time(now());
        let promoted = json!({
            "preset": "low_trust_review",
            "disposition": "promoted",
            "sourceIssueId": checked.task,
            // Who made it stays known.
            "sourceRunId": mark["sourceRunId"],
            "sourceAgentId": mark["sourceAgentId"],
            "promotedFrom": {
                "artifactKind": checked.made.name(),
                "artifactId": checked.id,
                "issueId": checked.task,
            },
            "promotedByActorType": "user",
            "promotedByActorId": checked.person,
            "promotedAt": stamp,
        })
        .to_string();
        let sql = format!(
            "UPDATE {} SET source_trust = ?, updated_at = ? WHERE id = ? AND source_trust = ?",
            checked.made.table()
        );
        let changed = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&promoted)
            .bind(&stamp)
            .bind(checked.id.to_string())
            .bind(&saved)
            .execute(&mut *tx)
            .await?;
        if changed.rows_affected() == 0 {
            return Ok(Promoted::NotHidden);
        }
        release_files_on(&mut tx, checked, (&promoted, &stamp)).await?;
        let product = new_id();
        let metadata = json!({
            "promotion": {
                "sourceArtifactKind": checked.made.name(),
                "sourceArtifactId": checked.id,
            },
        });
        sqlx::query(
            "INSERT INTO issue_work_products (id, company_id, issue_id, project_id, type, \
             provider, external_id, title, status, review_state, is_primary, health_status, \
             summary, metadata, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'artifact', 'paperclip', ?, ?, 'approved', 'approved', 0, \
             'unknown', ?, ?, ?, ?, ?)",
        )
        .bind(product.to_string())
        .bind(checked.company.to_string())
        .bind(checked.task.to_string())
        .bind(checked.project.map(|id| id.to_string()))
        .bind(checked.id.to_string())
        .bind(checked.title.to_owned())
        .bind(checked.summary.to_owned())
        .bind(metadata.to_string())
        .bind(&promoted)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Promoted::Yes(product))
    }
}
