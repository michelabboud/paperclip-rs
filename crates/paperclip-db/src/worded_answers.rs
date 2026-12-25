//! A question on a task that a person answers in a comment. The agent of the
//! task says which comment is the answer (P42).

use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, interaction_value, now, opt_text, text};

/// Where an answer is looked for.
#[derive(Debug, Clone, Copy)]
pub struct AnswerAt {
    pub company: Uuid,
    pub task: Uuid,
    pub agent: Uuid,
    pub run: Uuid,
    pub comment: Uuid,
}

/// What a comment has to be for it to be an answer.
#[derive(Debug, Clone, PartialEq)]
pub struct WordedAnswer {
    /// Who wrote it. None if it is not from a person, or was deleted.
    pub author: Option<String>,
    pub body: String,
    pub created_at: String,
    pub source_trust: Option<Value>,
    /// No person has written on the task since.
    pub is_latest: bool,
}

/// What decides whether a comment answers a question.
#[derive(Debug, Clone, PartialEq)]
pub struct AnswerFacts {
    /// The run is the one that works on the task now, for the agent of the task.
    pub is_run_of_task: bool,
    /// Whom the run works for.
    pub run_person: Option<String>,
    pub run_created_at: String,
    /// Whose talk with an agent the task is, if it is one.
    pub talk_person: Option<String>,
    /// When the talk began anew.
    pub talk_began_at: Option<String>,
    pub answer: Option<WordedAnswer>,
    /// What the company says about who may answer which questions.
    pub governance: Value,
}

impl Store {
    pub async fn answer_facts(&self, at: AnswerAt) -> StoreResult<Option<AnswerFacts>> {
        let mut conn = self.pool.acquire().await?;
        answer_facts_in(&mut conn, at).await
    }

    /// Saves the answer to a question, unless something of what it was judged
    /// by has changed: `facts`, or the question itself, `question`.
    pub async fn settle_in_words(
        &self,
        at: AnswerAt,
        facts: &AnswerFacts,
        question: &Value,
        status: &str,
        result: &Value,
    ) -> StoreResult<bool> {
        let id = question["id"].as_str().unwrap_or_default();
        let id = super::parse_uuid("question", id)?;
        let mut tx = self.begin_write().await?;
        if answer_facts_in(&mut tx, at).await?.as_ref() != Some(facts)
            || question_in(&mut tx, at, id).await?.as_ref() != Some(question)
        {
            return Ok(false);
        }
        let claimed = Self::claim_interaction_resolution_tx(
            &mut tx,
            at.company,
            at.task,
            id,
            status,
            &result.to_string(),
            Some(at.agent),
            Some(at.run),
            None,
            &fmt_time(now()),
        )
        .await?;
        if claimed.is_none() {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }
}

async fn question_in(
    conn: &mut sqlx::AnyConnection,
    at: AnswerAt,
    id: Uuid,
) -> StoreResult<Option<Value>> {
    sqlx::query(
        "SELECT * FROM issue_thread_interactions WHERE company_id = ? AND issue_id = ? AND id = ?",
    )
    .bind(at.company.to_string())
    .bind(at.task.to_string())
    .bind(id.to_string())
    .fetch_optional(conn)
    .await?
    .map(|row| interaction_value(&row))
    .transpose()
}

async fn answer_facts_in(
    conn: &mut sqlx::AnyConnection,
    at: AnswerAt,
) -> StoreResult<Option<AnswerFacts>> {
    let (company, task) = (at.company.to_string(), at.task.to_string());
    let sql = "SELECT i.conversation_user_id, r.responsible_user_id, r.created_at, \
             c.interaction_resolver_governance, i.conversation_boundary_comment_id, \
             b.created_at AS began_at, \
             CASE WHEN r.status = 'running' AND r.issue_id = i.id AND i.execution_run_id = r.id \
                 AND i.assignee_agent_id = r.agent_id THEN 1 ELSE 0 END AS is_run_of_task \
         FROM issues i JOIN companies c ON c.id = i.company_id \
         JOIN heartbeat_runs r ON r.company_id = i.company_id \
         LEFT JOIN issue_comments b ON b.id = i.conversation_boundary_comment_id \
             AND b.issue_id = i.id \
         WHERE i.company_id = ? AND i.id = ? AND r.id = ? AND r.agent_id = ?";
    let Some(row) = sqlx::query(sql)
        .bind(&company)
        .bind(&task)
        .bind(at.run.to_string())
        .bind(at.agent.to_string())
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    let talk_began_at = opt_text(&row, "began_at")?;
    if talk_began_at.is_none() && opt_text(&row, "conversation_boundary_comment_id")?.is_some() {
        return Err(StoreError::Conflict(
            "It cannot be told when this conversation began anew".to_owned(),
        ));
    }
    let answer = sqlx::query(
        "SELECT CASE WHEN author_type = 'user' AND author_agent_id IS NULL \
                 AND created_by_run_id IS NULL AND deleted_at IS NULL \
                 THEN author_user_id END AS author, \
             body, created_at, source_trust, \
             CASE WHEN id = (SELECT l.id FROM issue_comments l \
                 WHERE l.company_id = issue_comments.company_id \
                     AND l.issue_id = issue_comments.issue_id \
                     AND l.author_type = 'user' AND l.deleted_at IS NULL \
                 ORDER BY l.created_at DESC, l.id DESC LIMIT 1) THEN 1 ELSE 0 END AS is_latest \
         FROM issue_comments WHERE company_id = ? AND issue_id = ? AND id = ?",
    )
    .bind(&company)
    .bind(&task)
    .bind(at.comment.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .map(|row| -> StoreResult<_> {
        Ok(WordedAnswer {
            author: opt_text(&row, "author")?,
            body: text(&row, "body")?,
            created_at: text(&row, "created_at")?,
            source_trust: opt_text(&row, "source_trust")?
                .map(|trust| in_json("source_trust", &trust))
                .transpose()?,
            is_latest: row.try_get::<i64, _>("is_latest")? == 1,
        })
    })
    .transpose()?;
    Ok(Some(AnswerFacts {
        is_run_of_task: row.try_get::<i64, _>("is_run_of_task")? == 1,
        run_person: opt_text(&row, "responsible_user_id")?,
        run_created_at: text(&row, "created_at")?,
        talk_person: opt_text(&row, "conversation_user_id")?,
        talk_began_at,
        answer,
        governance: in_json(
            "interaction_resolver_governance",
            &text(&row, "interaction_resolver_governance")?,
        )?,
    }))
}

fn in_json(what: &str, value: &str) -> StoreResult<Value> {
    serde_json::from_str(value)
        .map_err(|_| StoreError::InvalidData(what.to_owned(), "not JSON".to_owned()))
}
