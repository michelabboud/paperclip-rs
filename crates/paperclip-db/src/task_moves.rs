//! What people do about a task that stands still (P49): they decide on a
//! review nobody looks at (TS `decideStalledReview`), or have its agent try
//! again (TS `requestTaskRetry`).

use paperclip_domain::{HeartbeatRunStatus, Issue, IssueStatus, now};
use serde_json::json;
use uuid::Uuid;

use super::attention::TASK_SHOWN;
use super::task_wakes::waits_on;
use super::{
    NewComment, Store, StoreError, StoreResult, WakeAdmission, WakeupInput, fmt_time, new_id,
    opt_text, parse_uuid, run_retries, text,
};

/// Whether a run `r` never began because something else took its place. Such a
/// run is not what its task ended with.
pub(super) const TOOK_ITS_PLACE: &str = "(r.status = 'cancelled' AND r.started_at IS NULL \
     AND COALESCE(r.error_code, '') IN ('queued_comment_discarded', 'superseded_by_run'))";

/// Somebody presses Retry on a task.
#[derive(Debug, Clone, Copy)]
pub struct WantedRetry<'a> {
    pub company: Uuid,
    pub task: Uuid,
    pub person: &'a str,
    /// The same for each time this one press is sent.
    pub key: Uuid,
    /// The last run they know of.
    pub seen: Option<Uuid>,
    /// Only what still waits to be done is wanted, not the same work again.
    pub moves_on: bool,
    /// It answers what all people were asked about the task, so it is the same
    /// press whoever sends it, and the task still has to be one to work on.
    pub answers: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retried {
    /// Something else happened since they looked. The last run now.
    TooLate(Option<Uuid>),
    /// The task waits for others.
    Waits,
    /// The last run ended and nothing waits.
    MovedOn(Uuid),
    Asked {
        request: Uuid,
        /// The run that is tried again, or that is still at it.
        last: Uuid,
        /// There was a run already that does so.
        joined: bool,
        /// The same press was sent before.
        again: bool,
    },
}

/// A task `i` in review that nobody has and where nothing goes on that could
/// end that: no run, question, approval, recovery or check that is scheduled,
/// and no chat outside.
fn stalled() -> String {
    format!(
        "i.status = 'in_review' AND i.assignee_user_id IS NULL \
         AND i.conversation_agent_id IS NULL AND {TASK_SHOWN} \
         AND NOT EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.company_id = i.company_id \
           AND r.issue_id = i.id AND r.status IN ('queued', 'running', 'scheduled_retry')) \
         AND NOT EXISTS (SELECT 1 FROM agent_wakeup_requests w \
           WHERE w.company_id = i.company_id AND w.status = 'deferred_issue_execution' \
           AND json_extract(w.payload, '$.issueId') = i.id) \
         AND NOT EXISTS (SELECT 1 FROM issue_thread_interactions q \
           WHERE q.company_id = i.company_id AND q.issue_id = i.id AND q.status = 'pending' \
           AND q.kind NOT IN ('suggest_routine', 'propose_responsibility_bar', \
             'propose_automation', 'propose_dashboard_changes')) \
         AND NOT EXISTS (SELECT 1 FROM issue_approvals l JOIN approvals a \
           ON a.id = l.approval_id AND a.company_id = l.company_id \
           WHERE l.company_id = i.company_id AND l.issue_id = i.id \
           AND a.status IN ('pending', 'revision_requested')) \
         AND NOT EXISTS (SELECT 1 FROM chat_conversations t JOIN chat_endpoints e \
           ON e.id = t.endpoint_id AND e.company_id = t.company_id \
           WHERE t.company_id = i.company_id AND t.issue_id = i.id \
           AND t.state IN ('active', 'waiting') AND e.status IN ('active', 'verifying') \
           AND (e.assigned_agent_id = i.assignee_agent_id \
             OR (t.state = 'waiting' AND e.provider IN ('slack', 'speko')))) \
         AND NOT EXISTS (SELECT 1 FROM issue_recovery_actions m \
           WHERE m.company_id = i.company_id AND m.source_issue_id = i.id \
           AND m.status IN ('active', 'escalated')) \
         AND NOT EXISTS (SELECT 1 FROM task_monitors s \
           WHERE s.issue_id = i.id AND s.next_check_at IS NOT NULL)"
    )
}

impl Store {
    /// The reviews that nobody will end.
    pub async fn stalled_reviews(&self, company: Uuid) -> StoreResult<Vec<String>> {
        let sql = format!(
            "SELECT i.id FROM issues i WHERE i.company_id = ? AND {}",
            stalled()
        );
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .fetch_all(self.pool())
            .await?)
    }

    /// End such a review, with what is said about that. None when it is none,
    /// also when it was one a moment ago.
    pub async fn end_review(
        &self,
        company: Uuid,
        task: Uuid,
        to: IssueStatus,
        note: Option<&NewComment<'_>>,
    ) -> StoreResult<Option<(Issue, Option<Uuid>)>> {
        let mut tx = self.begin_tree_write(company).await?;
        let sql = format!(
            "SELECT i.id FROM issues i WHERE i.company_id = ? AND i.id = ? AND {}",
            stalled()
        );
        let is_stalled: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(task.to_string())
            .fetch_optional(&mut *tx)
            .await?;
        if is_stalled.is_none() {
            return Ok(None);
        }
        let said = match note {
            Some(note) => Some(Self::create_comment_on(&mut tx, note).await?),
            None => None,
        };
        let at = now();
        let ended = to.is_terminal().then_some(at);
        Self::write_issue_status(&mut *tx, task, to, ended, &fmt_time(at)).await?;
        let after = Self::get_issue_on(&mut *tx, task).await?;
        tx.commit().await?;
        Ok(Some((after, said)))
    }

    /// Have the agent of a task go on from its last run. All under one lock, so
    /// that whoever presses twice gets one run.
    pub async fn retry_task(&self, wanted: &WantedRetry<'_>) -> StoreResult<Retried> {
        let company = wanted.company.to_string();
        let key = format!("task-retry:{}", wanted.key);
        let mut tx = self.begin_tree_write(wanted.company).await?;
        let task = Self::get_issue_on(&mut *tx, wanted.task).await?;
        if task.company_id != wanted.company {
            return Err(StoreError::NotFound("issue".to_owned()));
        }
        let before = sqlx::query(
            "SELECT id, requested_by_actor_id, json_extract(payload, '$.issueId') AS task, \
             json_extract(payload, '$.requestId') AS request, \
             json_extract(payload, '$.sourceRunId') AS last FROM agent_wakeup_requests \
             WHERE company_id = ? AND idempotency_key = ?",
        )
        .bind(&company)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(before) = before {
            let is_same = opt_text(&before, "task")? == Some(wanted.task.to_string())
                && (wanted.answers
                    || opt_text(&before, "requested_by_actor_id")?.as_deref()
                        == Some(wanted.person));
            if !is_same {
                return Err(StoreError::Conflict(
                    "This retry request belongs to a different task or user.".to_owned(),
                ));
            }
            let request = match opt_text(&before, "request")? {
                Some(joined) => joined,
                None => text(&before, "id")?,
            };
            return Ok(Retried::Asked {
                request: parse_uuid("id", &request)?,
                last: parse_uuid("sourceRunId", &text(&before, "last")?)?,
                joined: false,
                again: true,
            });
        }
        let last = format!(
            "SELECT r.id FROM heartbeat_runs r WHERE r.company_id = ? AND r.issue_id = ? \
             AND NOT {TOOK_ITS_PLACE} ORDER BY r.created_at DESC, r.id DESC LIMIT 1"
        );
        let last: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(last))
            .bind(&company)
            .bind(wanted.task.to_string())
            .fetch_optional(&mut *tx)
            .await?;
        let Some(last) = last else {
            return Ok(Retried::TooLate(None));
        };
        let mut last = parse_uuid("id", &last)?;
        let Some(agent) = task.assignee_agent_id.filter(|_| match wanted.answers {
            true => matches!(task.status, IssueStatus::Todo | IssueStatus::InProgress),
            false => !task.status.is_terminal(),
        }) else {
            return Ok(Retried::TooLate(Some(last)));
        };
        let live: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, status, wakeup_request_id FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id = ? AND agent_id = ? \
             AND status IN ('running', 'queued', 'scheduled_retry') \
             ORDER BY CASE WHEN status = 'running' THEN 0 ELSE 1 END, created_at, id",
        )
        .bind(&company)
        .bind(wanted.task.to_string())
        .bind(agent.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let seen = wanted.seen.map(|run| run.to_string());
        if let Some((first, ..)) = live.first() {
            let Some((id, status, request)) = live.iter().find(|run| Some(&run.0) == seen.as_ref())
            else {
                return Ok(Retried::TooLate(Some(parse_uuid("id", first)?)));
            };
            last = parse_uuid("id", id)?;
            // One that waits for its time does not have to.
            let waits = HeartbeatRunStatus::ScheduledRetry.as_str();
            let is_there = status != waits
                || run_retries::begin_on(&mut tx, wanted.company, last, true).await?
                    == Some(Ok(()));
            // It was given up, as by another that works on the task.
            let other = live.iter().find(|run| run.0 != *id && run.1 != waits);
            if !is_there && let Some((other, ..)) = other {
                let other = parse_uuid("id", other)?;
                tx.commit().await?;
                return Ok(Retried::TooLate(Some(other)));
            }
            if is_there {
                let request = match request {
                    Some(request) => parse_uuid("wakeup_request_id", request)?,
                    None => last,
                };
                let receipt = json!({
                    "issueId": wanted.task,
                    "sourceRunId": last,
                    "requestId": request,
                });
                let stamp = fmt_time(now());
                sqlx::query(
                    "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, \
                     trigger_detail, reason, payload, status, requested_by_actor_type, \
                     requested_by_actor_id, idempotency_key, requested_at, finished_at, \
                     created_at, updated_at) \
                     VALUES (?, ?, ?, 'on_demand', 'manual', 'task_retry', ?, 'coalesced', \
                     'board', ?, ?, ?, ?, ?, ?)",
                )
                .bind(new_id().to_string())
                .bind(&company)
                .bind(agent.to_string())
                .bind(receipt.to_string())
                .bind(wanted.person.to_owned())
                .bind(&key)
                .bind(&stamp)
                .bind(&stamp)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(Retried::Asked {
                    request,
                    last,
                    joined: true,
                    again: false,
                });
            }
        }
        let by: String = sqlx::query_scalar("SELECT agent_id FROM heartbeat_runs WHERE id = ?")
            .bind(last.to_string())
            .fetch_one(&mut *tx)
            .await?;
        if by != agent.to_string() || wanted.seen != Some(last) {
            return Ok(Retried::TooLate(Some(last)));
        }
        if waits_on(&mut tx, wanted.company, wanted.task).await? {
            return Ok(Retried::Waits);
        }
        if wanted.moves_on {
            return Ok(Retried::MovedOn(last));
        }
        let payload = json!({
            "wakeReason": "task_retry",
            "source": "issue.retry",
            "mutation": "retry",
            "issueId": wanted.task,
            "sourceRunId": last,
            "manualUserWake": true,
        });
        let request = WakeupInput {
            company_id: wanted.company,
            agent_id: agent,
            issue_id: Some(wanted.task),
            source: "on_demand",
            trigger_detail: Some("manual"),
            payload: &payload,
            idempotency_key: None,
            actor_type: Some("board"),
            actor_id: Some(wanted.person),
        };
        let run = self
            .enqueue_wakeup_inner(&mut tx, &request, WakeAdmission::Normal)
            .await;
        let run = match run {
            Ok(run) => run,
            // What it notes about that stays.
            Err(err @ StoreError::IssuePaused(_)) => {
                tx.commit().await?;
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        sqlx::query("UPDATE heartbeat_runs SET retry_of_run_id = ? WHERE id = ?")
            .bind(last.to_string())
            .bind(run.id.to_string())
            .execute(&mut *tx)
            .await?;
        // A wake-up by hand is saved without a key.
        let request: String = sqlx::query_scalar(
            "UPDATE agent_wakeup_requests SET idempotency_key = ? \
             WHERE company_id = ? AND run_id = ? RETURNING id",
        )
        .bind(&key)
        .bind(&company)
        .bind(run.id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Retried::Asked {
            request: parse_uuid("id", &request)?,
            last,
            joined: false,
            again: false,
        })
    }
}
