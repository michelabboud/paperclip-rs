//! What people think of something an agent wrote: a thumb up or down (P52; TS
//! `saveIssueVote` in `services/feedback.ts`).
//!
//! Nothing of it leaves this server. What is kept of the text is where it
//! stands and how it begins.

use paperclip_domain::redaction::redact_text;
use paperclip_domain::{Issue, new_id, now};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;

use super::{Store, StoreError, StoreResult, feedback_vote_value, fmt_time, opt_text, text};

const SCHEMA: &str = "paperclip-feedback-envelope-v2";
const BUNDLE: &str = "paperclip-feedback-bundle-v2";
const PAYLOAD: &str = "paperclip-feedback-v1";
/// Of a text, to recognize it by.
const LONGEST_BEGINNING: usize = 200;

/// What a vote is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoteTarget {
    Comment,
    DocumentRevision,
}

impl VoteTarget {
    pub fn name(self) -> &'static str {
        match self {
            Self::Comment => "issue_comment",
            Self::DocumentRevision => "issue_document_revision",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NewVote<'a> {
    pub about: VoteTarget,
    pub id: &'a str,
    pub is_up: bool,
    /// Only of a vote against it.
    pub reason: Option<&'a str>,
    pub by: &'a str,
}

/// Whether a vote was saved.
#[derive(Debug, Clone, PartialEq)]
pub enum Voted {
    Saved(Value),
    /// People wrote it.
    NotByAgent,
}

struct Target {
    /// In the words of the record that is kept.
    shown: Value,
    summary: Value,
}

async fn row_on(
    conn: &mut AnyConnection,
    sql: &'static str,
    issue: &Issue,
    id: &str,
) -> StoreResult<AnyRow> {
    sqlx::query(sql)
        .bind(id.to_owned())
        .bind(issue.id.to_string())
        .bind(issue.company_id.to_string())
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| StoreError::NotFound("Feedback target not found".to_owned()))
}

/// Keep nothing of what a deleted comment said.
pub(super) async fn forget_comment_on(
    conn: &mut AnyConnection,
    company: &str,
    comment: &str,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE feedback_exports SET target_summary = json_set(target_summary, '$.excerpt', NULL) \
         WHERE company_id = ? AND target_type = 'issue_comment' AND target_id = ?",
    )
    .bind(company.to_owned())
    .bind(comment.to_owned())
    .execute(conn)
    .await?;
    Ok(())
}

/// How a text begins, in one line and without secrets.
fn beginning(body: &str) -> Option<String> {
    let line = redact_text(body);
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= LONGEST_BEGINNING {
        return Some(line);
    }
    let cut: String = line.chars().take(LONGEST_BEGINNING - 1).collect();
    Some(format!("{cut}..."))
}

/// What the vote is about, on this task. None when no agent wrote it.
async fn target_on(
    conn: &mut AnyConnection,
    issue: &Issue,
    (about, id): (VoteTarget, &str),
) -> StoreResult<Option<Target>> {
    let sql = match about {
        VoteTarget::Comment => {
            "SELECT body, created_at, author_agent_id AS agent, author_user_id AS person, \
             created_by_run_id AS run, NULL AS document_id, NULL AS key, NULL AS title, \
             NULL AS number FROM issue_comments \
             WHERE id = ? AND issue_id = ? AND company_id = ? AND deleted_at IS NULL"
        }
        VoteTarget::DocumentRevision => {
            "SELECT r.body, r.created_at, r.created_by_agent_id AS agent, \
             r.created_by_user_id AS person, r.created_by_run_id AS run, r.document_id, l.key, \
             d.title, CAST(r.revision_number AS TEXT) AS number FROM document_revisions r \
             JOIN documents d ON d.id = r.document_id \
             JOIN issue_documents l ON l.document_id = r.document_id \
             WHERE r.id = ? AND l.issue_id = ? AND r.company_id = ?"
        }
    };
    let row = row_on(conn, sql, issue, id).await?;
    let Some(agent) = opt_text(&row, "agent")? else {
        return Ok(None);
    };
    let (key, title) = (opt_text(&row, "key")?, opt_text(&row, "title")?);
    let number = opt_text(&row, "number")?.and_then(|number| number.parse::<i64>().ok());
    let (person, at) = (opt_text(&row, "person")?, text(&row, "created_at")?);
    let place = issue.identifier.as_deref().and_then(|name| {
        let (prefix, _) = name.split_once('-')?;
        Some(format!("/{prefix}/issues/{name}"))
    });
    let spot = match &key {
        Some(key) => format!("#document-{key}"),
        None => format!("#comment-{id}"),
    };
    let mut shown = json!({
        "type": about.name(),
        "id": id,
        "createdAt": at,
        "authorAgentId": agent,
        "authorUserId": person,
        "createdByRunId": opt_text(&row, "run")?,
        "issuePath": place,
        "targetPath": place.as_ref().map(|place| format!("{place}{spot}")),
    });
    if let Some(key) = &key {
        shown["documentId"] = json!(opt_text(&row, "document_id")?);
        shown["documentKey"] = json!(key);
        shown["documentTitle"] = json!(title);
        shown["revisionNumber"] = json!(number);
    }
    let label = match (&key, number) {
        (Some(key), Some(number)) => format!("{key} rev {number}"),
        _ => "Comment".to_owned(),
    };
    Ok(Some(Target {
        shown,
        summary: json!({
            "label": label,
            "excerpt": beginning(&text(&row, "body")?),
            "authorAgentId": agent,
            "authorUserId": person,
            "createdAt": at,
            "documentKey": key,
            "documentTitle": title,
            "revisionNumber": number,
        }),
    }))
}

impl Store {
    /// Save what somebody thinks of what an agent wrote on a task, in the place
    /// of what they thought before.
    pub async fn save_feedback_vote(&self, issue: &Issue, new: &NewVote<'_>) -> StoreResult<Voted> {
        let mut tx = self.begin_write().await?;
        let Some(target) = target_on(&mut tx, issue, (new.about, new.id)).await? else {
            return Ok(Voted::NotByAgent);
        };
        let stamp = fmt_time(now());
        let vote = if new.is_up { "up" } else { "down" };
        let kept = json!({
            "strategy": "deterministic_feedback_v2",
            "redactedFields": [],
            "truncatedFields": [],
            "omittedFields": [],
            "notes": ["local_only_trace_stores_metadata_only"],
            "counts": {},
        });
        let row = sqlx::query(
            "INSERT INTO feedback_votes (id, company_id, issue_id, target_type, target_id, \
             author_user_id, vote, reason, shared_with_labs, redaction_summary, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?) \
             ON CONFLICT (company_id, target_type, target_id, author_user_id) DO UPDATE SET \
             vote = excluded.vote, reason = excluded.reason, shared_with_labs = 0, \
             shared_at = NULL, consent_version = NULL, \
             redaction_summary = excluded.redaction_summary, updated_at = excluded.updated_at \
             RETURNING id, company_id, issue_id, target_type, target_id, author_user_id, vote, \
             reason, shared_with_labs, shared_at, consent_version, redaction_summary, \
             created_at, updated_at",
        )
        .bind(new_id().to_string())
        .bind(issue.company_id.to_string())
        .bind(issue.id.to_string())
        .bind(new.about.name())
        .bind(new.id.to_owned())
        .bind(new.by.to_owned())
        .bind(vote)
        .bind(new.reason.map(str::to_owned))
        .bind(kept.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .fetch_one(&mut *tx)
        .await?;
        let saved = feedback_vote_value(&row)?;
        let record = json!({
            "schemaVersion": SCHEMA,
            "bundleVersion": BUNDLE,
            "sourceApp": "paperclip",
            "capturedAt": stamp,
            "consentVersion": null,
            "vote": {
                "id": saved["id"],
                "value": vote,
                "reason": saved["reason"],
                "authorUserId": new.by,
                "sharedWithLabs": false,
                "sharedAt": null,
            },
            "target": target.shown,
            "exportId": null,
            "exportEligible": false,
            "bundle": null,
            "redactionSummary": kept,
        });
        let digest = Sha256::digest(record.to_string().as_bytes());
        let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        sqlx::query(
            "INSERT INTO feedback_exports (id, company_id, feedback_vote_id, issue_id, \
             project_id, author_user_id, target_type, target_id, vote, status, schema_version, \
             bundle_version, payload_version, payload_digest, payload_snapshot, target_summary, \
             redaction_summary, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'local_only', ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (feedback_vote_id) DO UPDATE SET project_id = excluded.project_id, \
             vote = excluded.vote, status = excluded.status, destination = NULL, \
             export_id = NULL, consent_version = NULL, payload_digest = excluded.payload_digest, \
             payload_snapshot = excluded.payload_snapshot, \
             target_summary = excluded.target_summary, \
             redaction_summary = excluded.redaction_summary, failure_reason = NULL, \
             updated_at = excluded.updated_at",
        )
        .bind(new_id().to_string())
        .bind(issue.company_id.to_string())
        .bind(text(&row, "id")?)
        .bind(issue.id.to_string())
        .bind(issue.project_id.map(|id| id.to_string()))
        .bind(new.by.to_owned())
        .bind(new.about.name())
        .bind(new.id.to_owned())
        .bind(vote)
        .bind(SCHEMA)
        .bind(BUNDLE)
        .bind(PAYLOAD)
        .bind(digest)
        .bind(record.to_string())
        .bind(target.summary.to_string())
        .bind(kept.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Voted::Saved(saved))
    }
}

#[cfg(test)]
mod tests {
    use super::beginning;

    #[test]
    fn a_long_text_is_cut() {
        assert_eq!(beginning(" a\n  b ").as_deref(), Some("a b"));
        assert_eq!(beginning(" \n"), None);
        let long = beginning(&"\u{e9}".repeat(300)).unwrap();
        assert_eq!(long.chars().count(), 202);
    }
}
