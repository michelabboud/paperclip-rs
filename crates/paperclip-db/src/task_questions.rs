//! Questions that programs ask on tasks, which then wait for the answer (P60).
//! That one is asked ends a claim, see `ClaimEnd::Ask`.

use paperclip_domain::{IssueStatus, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::board_events::{EventActor, told};
use super::task_claims::{tell_on, tell_ready_on};
use super::{
    NewComment, Store, StoreError, StoreResult, fmt_time, interaction_value, opt_text, parse_uuid,
    text,
};

/// A question or something to say yes or no to.
#[derive(Debug, Clone)]
pub struct NewQuestion {
    pub id: Uuid,
    pub kind: &'static str,
    /// The word for it in the log.
    pub word: &'static str,
    /// Why the task waits, as the log says it.
    pub waits_for: &'static str,
    pub text: String,
    pub title: String,
    pub payload: Value,
    /// What happens once it is answered. Else it depends on whose task it is.
    pub then: Option<&'static str>,
    pub who_answers: &'static str,
    pub for_agent: Option<Uuid>,
    pub key: Option<String>,
    pub by: (Option<Uuid>, Option<String>),
    pub run: Option<Uuid>,
}

/// Who has answered a question, and what.
#[derive(Debug, Clone, Copy)]
pub struct Answered<'a> {
    pub by: &'a EventActor,
    pub is_yes: bool,
    pub note: Option<&'a str>,
    /// The comment that says the same.
    pub comment: Option<Uuid>,
    /// It is not for everybody to read.
    pub is_hidden: bool,
    /// By the addresses for programs, not on the board.
    pub by_program: bool,
}

/// An answer that is to be saved.
#[derive(Debug, Clone)]
pub struct NewAnswer {
    pub question: Uuid,
    pub status: &'static str,
    pub result: Value,
    pub by: (Option<Uuid>, Option<Uuid>, Option<String>),
}

/// What came of an answer.
#[derive(Debug, Clone)]
pub struct Settled {
    pub question: Value,
    pub comment: Option<Uuid>,
    /// The last entry in the log.
    pub seq: i64,
    /// The task waited for nothing else.
    pub goes_on: bool,
}

/// Save a question that the comment `comment` asks, and tell of it. The task is
/// as it was before.
pub(crate) async fn ask_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    by: &EventActor,
    new: &NewQuestion,
    (comment, is_hidden, was_claimed): (Option<Uuid>, bool, bool),
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    sqlx::query(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
           continuation_policy, requested_resolver_policy, effective_resolver_policy, \
           resolver_policy_provenance, effective_resolver_policy_source, idempotency_key, \
           origin_comment_ids, source_comment_id, source_run_id, source_identity_context_id, \
           title, created_by_agent_id, addressee_agent_id, created_by_user_id, payload, \
           created_at, updated_at) \
         SELECT ?, i.company_id, i.id, ?, 'pending', \
           COALESCE(?, CASE WHEN i.assignee_agent_id IS NULL AND (CAST(? AS INTEGER) = 1 \
             OR (i.assignee_user_id IS NULL AND i.status <> 'backlog')) \
             THEN 'requeue_on_resolve' ELSE 'wake_assignee' END), \
           ?, ?, 'inherited', 'requested', ?, ?, ?, ?, \
           (SELECT r.active_identity_context_id FROM heartbeat_runs r \
             WHERE r.id = ? AND r.company_id = i.company_id), \
           ?, ?, ?, ?, ?, ?, ? FROM issues i WHERE i.id = ? AND i.company_id = ?",
    )
    .bind(new.id.to_string())
    .bind(new.kind)
    .bind(new.then)
    .bind(i64::from(was_claimed))
    .bind(new.who_answers)
    .bind(new.who_answers)
    .bind(new.key.clone())
    .bind(json!(comment.as_slice()).to_string())
    .bind(comment.map(|id| id.to_string()))
    .bind(new.run.map(|id| id.to_string()))
    .bind(new.run.map(|id| id.to_string()))
    .bind(new.title.clone())
    .bind(new.by.0.map(|id| id.to_string()))
    .bind(new.for_agent.map(|id| id.to_string()))
    .bind(new.by.1.clone())
    .bind(new.payload.to_string())
    .bind(&stamp)
    .bind(&stamp)
    .bind(task.to_string())
    .bind(company.to_string())
    .execute(&mut *conn)
    .await?;
    let then: String = sqlx::query_scalar(
        "SELECT continuation_policy FROM issue_thread_interactions WHERE id = ?",
    )
    .bind(new.id.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let mut payload = json!({
        "interactionId": new.id,
        "kind": new.kind,
        "resolverPolicy": new.who_answers,
        "continuationPolicy": then,
        "commentId": comment,
    });
    payload[new.word] = json!(told(&new.text));
    if is_hidden {
        payload["quarantined"] = json!(true);
    }
    tell_on(conn, (company, task), by, "interaction.created", payload).await?;
    Ok(())
}

/// Have a task that waited for an answer go on, if it waits for nothing else.
/// Returns the last entry in the log.
async fn go_on_on(
    conn: &mut AnyConnection,
    on: (Uuid, Uuid),
    question: &Value,
    by: &EventActor,
) -> StoreResult<Option<i64>> {
    let can: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM issues i WHERE i.id = ? AND i.company_id = ? \
         AND i.status = 'blocked' AND i.hidden_at IS NULL \
         AND NOT EXISTS (SELECT 1 FROM issue_thread_interactions q \
           WHERE q.company_id = i.company_id AND q.issue_id = i.id AND q.status = 'pending') \
         AND NOT EXISTS (SELECT 1 FROM issue_relations r JOIN issues b ON b.id = r.issue_id \
           WHERE r.company_id = i.company_id AND r.type = 'blocks' \
             AND r.related_issue_id = i.id AND b.status <> 'done')",
    )
    .bind(on.1.to_string())
    .bind(on.0.to_string())
    .fetch_one(&mut *conn)
    .await?;
    if can == 0 {
        return Ok(None);
    }
    let stamp = fmt_time(now());
    Store::write_issue_status(&mut *conn, on.1, IssueStatus::Todo, None, &stamp).await?;
    let payload = json!({ "interactionId": question["id"] });
    let seq = tell_on(conn, on, by, "task.unblocked", payload).await?;
    Ok(Some(tell_ready_on(conn, on, by).await?.unwrap_or(seq)))
}

impl Store {
    /// The question on a task that was asked with this key.
    pub async fn question_asked_with(
        &self,
        (company, task): (Uuid, Uuid),
        key: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT * FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND idempotency_key = ?",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .bind(key.to_owned())
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(interaction_value).transpose()
    }

    /// The question on a task that was asked last of those without an answer.
    pub async fn last_open_question(
        &self,
        (company, task): (Uuid, Uuid),
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT * FROM issue_thread_interactions WHERE company_id = ? AND issue_id = ? \
             AND status = 'pending' ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(interaction_value).transpose()
    }

    /// Tell that a question is answered, which is saved by then, and have its
    /// task go on. The company is locked by then (`begin_tree_write`).
    /// Returns the last entry in the log, and whether it does.
    pub async fn after_answer_on(
        conn: &mut AnyConnection,
        question: &Value,
        how: Answered<'_>,
    ) -> StoreResult<(i64, bool)> {
        let id = |name: &str| parse_uuid(name, question[name].as_str().unwrap_or_default());
        let on = (id("companyId")?, id("issueId")?);
        let task = sqlx::query("SELECT status, assignee_agent_id FROM issues WHERE id = ?")
            .bind(on.1.to_string())
            .fetch_one(&mut *conn)
            .await?;
        // It was open when they looked.
        if ["done", "cancelled"].contains(&text(&task, "status")?.as_str()) {
            return Err(StoreError::Conflict(
                "Cannot resolve an interaction on a closed issue".to_owned(),
            ));
        }
        let has_agent = opt_text(&task, "assignee_agent_id")?.is_some();
        let mut payload = json!({
            "interactionId": question["id"],
            "kind": question["kind"],
            "status": question["status"],
            "decision": if how.is_yes { "approve" } else { "reject" },
        });
        if let Some(note) = how.note {
            payload["note"] = json!(told(note));
        }
        if let Some(comment) = how.comment {
            payload["commentId"] = json!(comment);
        }
        if how.is_hidden {
            payload["quarantined"] = json!(true);
        }
        let seq = tell_on(conn, on, how.by, "interaction.resolved", payload).await?;
        // On the board, nobody would look at it again after a no.
        let goes_on = match question["continuationPolicy"].as_str() {
            Some("requeue_on_resolve") => how.is_yes || !how.by_program,
            Some("wake_assignee") => how.by_program && has_agent,
            Some("wake_assignee_on_accept") => how.by_program && has_agent && how.is_yes,
            _ => false,
        };
        if goes_on && let Some(seq) = go_on_on(conn, on, question, how.by).await? {
            return Ok((seq, true));
        }
        Ok((seq, false))
    }

    /// Save the answer to a question with what is said about it. `None` is that
    /// it has one already.
    pub async fn settle_question(
        &self,
        (company, task): (Uuid, Uuid),
        answer: &NewAnswer,
        comment: Option<&NewComment<'_>>,
        how: Answered<'_>,
    ) -> StoreResult<Option<Settled>> {
        let mut tx = self.begin_tree_write(company).await?;
        let (mut how, mut result) = (how, answer.result.clone());
        if let Some(new) = comment {
            let id = Self::create_comment_on(&mut tx, new).await?;
            result["commentId"] = json!(id);
            how.comment = Some(id);
        }
        let (agent, run, user) = answer.by.clone();
        let saved = Self::claim_interaction_resolution_tx(
            &mut tx,
            company,
            task,
            answer.question,
            answer.status,
            &result.to_string(),
            agent,
            run,
            user,
            &fmt_time(now()),
        )
        .await?;
        let Some(question) = saved else {
            return Ok(None);
        };
        let (seq, goes_on) = Self::after_answer_on(&mut tx, &question, how).await?;
        tx.commit().await?;
        Ok(Some(Settled {
            question,
            comment: how.comment,
            seq,
            goes_on,
        }))
    }
}
