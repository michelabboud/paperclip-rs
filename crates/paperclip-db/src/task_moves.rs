//! What people do about a task that stands still (P49): they decide on a
//! review nobody looks at (TS `decideStalledReview`), or have its agent try
//! again (TS `requestTaskRetry`).

use paperclip_domain::{HeartbeatRunStatus, Issue, IssueStatus, now};
use serde_json::json;
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, WakeAdmission, WakeupInput, fmt_time, opt_text, parse_uuid,
    text,
};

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retried {
    /// Something else happened since they looked. The last run now.
    TooLate(Option<Uuid>),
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

impl Store {
    /// Those that somebody mends, whoever it is, and those that an agent looks
    /// at again when their time comes.
    pub async fn tasks_looked_after(&self, company: Uuid) -> StoreResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT source_issue_id FROM issue_recovery_actions \
             WHERE company_id = ? AND status IN ('active', 'escalated') \
             UNION SELECT issue_id FROM task_monitors \
             WHERE company_id = ? AND next_check_at IS NOT NULL",
        )
        .bind(company.to_string())
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?)
    }

    /// End the review of a task, unless somebody did so or took it meanwhile.
    pub async fn end_review(
        &self,
        company: Uuid,
        task: Uuid,
        to: IssueStatus,
    ) -> StoreResult<Option<Issue>> {
        let mut tx = self.begin_tree_write(company).await?;
        let now_is = Self::get_issue_on(&mut *tx, task).await?;
        if now_is.company_id != company
            || now_is.status != IssueStatus::InReview
            || now_is.assignee_user_id.is_some()
        {
            return Ok(None);
        }
        let at = now();
        let ended = to.is_terminal().then_some(at);
        Self::write_issue_status(&mut *tx, task, to, ended, &fmt_time(at)).await?;
        let after = Self::get_issue_on(&mut *tx, task).await?;
        tx.commit().await?;
        Ok(Some(after))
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
             json_extract(payload, '$.sourceRunId') AS last FROM agent_wakeup_requests \
             WHERE company_id = ? AND idempotency_key = ?",
        )
        .bind(&company)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(before) = before {
            let is_same = opt_text(&before, "task")? == Some(wanted.task.to_string())
                && opt_text(&before, "requested_by_actor_id")?.as_deref() == Some(wanted.person);
            if !is_same {
                return Err(StoreError::Conflict(
                    "This retry request belongs to a different task or user.".to_owned(),
                ));
            }
            return Ok(Retried::Asked {
                request: parse_uuid("id", &text(&before, "id")?)?,
                last: parse_uuid("sourceRunId", &text(&before, "last")?)?,
                joined: false,
                again: true,
            });
        }
        let last: Option<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, agent_id, status, wakeup_request_id FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id = ? ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&company)
        .bind(wanted.task.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id, agent, status, request)) = last else {
            return Ok(Retried::TooLate(None));
        };
        let (last, agent) = (parse_uuid("id", &id)?, parse_uuid("agent_id", &agent)?);
        if task.status.is_terminal()
            || task.assignee_agent_id != Some(agent)
            || wanted.seen != Some(last)
        {
            return Ok(Retried::TooLate(Some(last)));
        }
        let is_live = [HeartbeatRunStatus::Queued, HeartbeatRunStatus::Running]
            .iter()
            .any(|live| live.as_str() == status);
        if is_live {
            let request = request.map(|id| parse_uuid("wakeup_request_id", &id));
            return Ok(Retried::Asked {
                request: request.transpose()?.unwrap_or(last),
                last,
                joined: true,
                again: false,
            });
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
