//! What agents do only once a person approved it, and how they hear what came
//! of it (P124, plan `docs/plans/parity/p124-approved-actions.md`; TS
//! `tool-gateway.ts` and `tool-action-delivery.ts`).

use paperclip_domain::now;
use serde_json::{Value, json};
use time::Duration;
use uuid::Uuid;

use super::chat_slack_reading::RunOnTask;
use super::{
    Store, StoreResult, ToolActionRequestRow, fmt_time, new_id, opt_text, opt_uuid, parse_uuid,
    text,
};

/// Whoever does something is gone after that.
const LONGEST_DOING: Duration = Duration::minutes(10);
/// Something approved that nobody has begun with after that is begun again.
const LONGEST_WAIT: Duration = Duration::minutes(1);
/// What came of something before that is old news.
const NEWS: Duration = Duration::days(3);
const MOST_AT_ONCE: i64 = 200;
/// Nothing more becomes of these.
const OVER: &str = "('executed', 'failed', 'rejected', 'expired', 'cancelled')";

/// Something in Slack that a person is to approve.
#[derive(Debug, Clone)]
pub struct NewSlackRequest<'a> {
    pub request: Uuid,
    pub invocation: Uuid,
    pub card: Uuid,
    pub tool: &'a str,
    /// As the rules for tools know it.
    pub tool_name: &'a str,
    /// Of the connection, the task and the key that the agent chose.
    pub key: &'a str,
    /// Of all that was asked for, without the key.
    pub hash: &'a str,
    pub summary: &'a Value,
    /// Everything it takes to do it, signed.
    pub signed: &'a str,
    pub why: &'a str,
    pub preview: &'a str,
    /// What the card asks.
    pub asks: &'a Value,
}

/// What a person said to something that an agent asked for.
#[derive(Debug, Clone, Copy)]
pub struct Decided<'a> {
    pub is_yes: bool,
    pub person: &'a str,
    pub reason: Option<&'a str>,
    /// Whether the same is allowed from now on.
    pub remembers: bool,
}

/// What came of something that was approved.
#[derive(Debug, Clone, Default)]
pub struct CameOf {
    /// `executed`, `failed` or `expired`.
    pub status: &'static str,
    pub code: Option<String>,
    pub message: Option<String>,
    pub summary: Option<Value>,
    /// It may be done although it failed.
    pub is_uncertain: bool,
}

/// What came of a call that nobody had to approve.
#[derive(Debug, Clone, Default)]
pub struct EndedCall {
    /// `succeeded`, `failed` or `timed_out`.
    pub status: &'static str,
    pub code: Option<String>,
    pub message: Option<String>,
    pub summary: Option<Value>,
    /// It may be done although it failed.
    pub is_uncertain: bool,
}

/// The hash and the size of a result, as its summary has them.
fn measures(summary: Option<&Value>) -> (Option<String>, Option<i64>) {
    let hash = summary.and_then(|it| it["sha256"].as_str());
    let size = summary.and_then(|it| it["sizeBytes"].as_i64());
    (hash.map(str::to_owned), size)
}

/// An outcome that the agent of a task has not heard of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub request: Uuid,
    pub company: Uuid,
    pub task: Uuid,
    pub card: Uuid,
    pub card_kind: String,
    pub card_status: String,
    pub decided_by: Option<String>,
    pub run: Option<Uuid>,
    /// Who is to hear it. Nobody, when the task is closed or somebody else does
    /// it now.
    pub agent: Option<Uuid>,
}

impl Store {
    /// What was asked for with this key, or is still to be approved with the same
    /// words, and what its hash is.
    pub async fn slack_request_before(
        &self,
        of: RunOnTask,
        tool_name: &str,
        (key, hash): (&str, &str),
    ) -> StoreResult<Option<(ToolActionRequestRow, String)>> {
        let found: Option<(String, String)> = sqlx::query_as(
            "SELECT q.id, v.arguments_hash FROM tool_invocations v \
             JOIN tool_action_requests q ON q.invocation_id = v.id \
             WHERE v.company_id = ? AND v.issue_id = ? AND v.agent_id = ? \
               AND v.provider_type = 'slack' \
               AND (v.idempotency_key = ? \
                 OR (v.tool_name = ? AND v.arguments_hash = ? AND q.status = 'pending')) \
             ORDER BY CASE WHEN v.idempotency_key = ? THEN 0 ELSE 1 END, q.created_at LIMIT 1",
        )
        .bind(of.company.to_string())
        .bind(of.task.to_string())
        .bind(of.agent.to_string())
        .bind(key.to_owned())
        .bind(tool_name.to_owned())
        .bind(hash.to_owned())
        .bind(key.to_owned())
        .fetch_optional(self.pool())
        .await?;
        let Some((id, hash)) = found else {
            return Ok(None);
        };
        let request = self
            .get_action_request_in_company(of.company, parse_uuid("id", &id)?)
            .await?;
        Ok(request.map(|request| (request, hash)))
    }

    /// Files what a person is to approve, with the card that asks for it. False
    /// when the key is in use.
    pub async fn file_slack_request(
        &self,
        of: RunOnTask,
        new: NewSlackRequest<'_>,
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let made = sqlx::query(
            "INSERT INTO tool_invocations (id, company_id, idempotency_key, actor_type, actor_id, \
               agent_id, issue_id, run_id, provider_type, application_key, upstream_tool_name, \
               risk_level, tool_name, arguments_hash, arguments_summary, policy_decision, \
               policy_explanation, approval_state, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'agent', ?, ?, ?, ?, 'slack', 'slack', ?, 'write', ?, ?, ?, \
               'require_approval', ?, 'pending', 'awaiting_approval', ?, ?) \
             ON CONFLICT (company_id, idempotency_key) DO NOTHING",
        )
        .bind(new.invocation.to_string())
        .bind(of.company.to_string())
        .bind(new.key.to_owned())
        .bind(of.agent.to_string())
        .bind(of.agent.to_string())
        .bind(of.task.to_string())
        .bind(of.run.to_string())
        .bind(new.tool.to_owned())
        .bind(new.tool_name.to_owned())
        .bind(new.hash.to_owned())
        .bind(new.summary.to_string())
        .bind(json!({ "explanation": new.why }).to_string())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;
        if made.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
               continuation_policy, requested_resolver_policy, effective_resolver_policy, \
               resolver_policy_provenance, effective_resolver_policy_source, idempotency_key, \
               origin_comment_ids, source_run_id, title, summary, created_by_agent_id, payload, \
               created_at, updated_at) \
             VALUES (?, ?, ?, 'request_confirmation', 'pending', 'wake_assignee', 'human_only', \
               'human_only', 'explicit', 'requested', ?, '[]', ?, 'Approve tool action', \
               'This action needs your approval before it runs.', ?, ?, ?, ?)",
        )
        .bind(new.card.to_string())
        .bind(of.company.to_string())
        .bind(of.task.to_string())
        .bind(format!("tool-action:{}", new.request))
        .bind(of.run.to_string())
        .bind(of.agent.to_string())
        .bind(new.asks.to_string())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO tool_action_requests (id, company_id, invocation_id, issue_id, \
               interaction_id, status, canonical_arguments_hash, canonical_arguments_summary, \
               signed_arguments, preview_markdown, requested_by_agent_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new.request.to_string())
        .bind(of.company.to_string())
        .bind(new.invocation.to_string())
        .bind(of.task.to_string())
        .bind(new.card.to_string())
        .bind(new.hash.to_owned())
        .bind(new.summary.to_string())
        .bind(new.signed.to_owned())
        .bind(new.preview.to_owned())
        .bind(of.agent.to_string())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO tool_action_deliveries (action_request_id, company_id, issue_id, \
               interaction_id, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(new.request.to_string())
        .bind(of.company.to_string())
        .bind(of.task.to_string())
        .bind(new.card.to_string())
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Notes what a person decided: on what was asked for, on the call and on the
    /// card, all or nothing. None when somebody was faster.
    pub async fn decide_tool_action(
        &self,
        company: Uuid,
        request: Uuid,
        decided: Decided<'_>,
    ) -> StoreResult<Option<ToolActionRequestRow>> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let found: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "UPDATE tool_action_requests SET status = ?, resolved_by_user_id = ?, \
               decided_by_user_id = ?, decided_at = ?, resolved_at = ?, updated_at = ? \
             WHERE id = ? AND company_id = ? AND status = 'pending' \
             RETURNING invocation_id, issue_id, interaction_id",
        )
        .bind(if decided.is_yes {
            "approved"
        } else {
            "rejected"
        })
        .bind(decided.person.to_owned())
        .bind(decided.person.to_owned())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(request.to_string())
        .bind(company.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((call, task, card)) = found else {
            return Ok(None);
        };
        sqlx::query("UPDATE tool_invocations SET approval_state = ?, updated_at = ? WHERE id = ?")
            .bind(if decided.is_yes {
                "approved"
            } else {
                "rejected"
            })
            .bind(stamp.clone())
            .bind(call.clone())
            .execute(&mut *tx)
            .await?;
        if !decided.is_yes {
            sqlx::query(
                "UPDATE tool_invocations SET status = 'denied', error_code = 'action_declined', \
                   error_message = 'The human declined this action.', completed_at = ? \
                 WHERE id = ?",
            )
            .bind(stamp.clone())
            .bind(call)
            .execute(&mut *tx)
            .await?;
        }
        if let (Some(task), Some(card)) = (task, card) {
            let result = match decided.is_yes {
                true => json!({
                    "version": 1,
                    "outcome": "accepted",
                    "toolAction": {
                        "version": 1,
                        "status": "approved",
                        "rememberedAction": decided.remembers,
                        "updatedAt": stamp,
                    },
                }),
                false => json!({ "version": 1, "outcome": "rejected", "reason": decided.reason }),
            };
            sqlx::query(
                "UPDATE issue_thread_interactions SET status = ?, resolved_by_user_id = ?, \
                   resolved_at = ?, updated_at = ?, result = ? WHERE id = ? AND company_id = ?",
            )
            .bind(if decided.is_yes {
                "accepted"
            } else {
                "rejected"
            })
            .bind(decided.person.to_owned())
            .bind(stamp.clone())
            .bind(stamp.clone())
            .bind(result.to_string())
            .bind(card.clone())
            .bind(company.to_string())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO tool_action_deliveries (action_request_id, company_id, issue_id, \
                   interaction_id, created_at) VALUES (?, ?, ?, ?, ?) \
                 ON CONFLICT (action_request_id) DO NOTHING",
            )
            .bind(request.to_string())
            .bind(company.to_string())
            .bind(task)
            .bind(card)
            .bind(stamp)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.get_action_request_in_company(company, request).await
    }

    /// Takes back something that nobody can approve any more, with its card, on
    /// which nobody can answer then.
    pub async fn cancel_tool_action(&self, company: Uuid, request: Uuid) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let gone = sqlx::query(
            "UPDATE tool_action_requests SET status = 'cancelled', resolved_at = ?, \
               updated_at = ? WHERE id = ? AND company_id = ? AND status = 'pending'",
        )
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(request.to_string())
        .bind(company.to_string())
        .execute(&mut *tx)
        .await?;
        if gone.rows_affected() == 0 {
            return Ok(false);
        }
        let result = json!({
            "version": 1,
            "outcome": "stale_target",
            "toolAction": { "version": 1, "status": "expired", "updatedAt": stamp },
        });
        sqlx::query(
            "UPDATE issue_thread_interactions SET status = 'expired', result = ?, \
               resolved_at = ?, updated_at = ? \
             WHERE status = 'pending' AND company_id = ? AND id = \
               (SELECT interaction_id FROM tool_action_requests WHERE id = ?)",
        )
        .bind(result.to_string())
        .bind(stamp.clone())
        .bind(stamp)
        .bind(company.to_string())
        .bind(request.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Notes what came of something that was being done: on the call, on what was
    /// approved and on its card. False when that is known already.
    pub async fn end_tool_action(
        &self,
        request: &ToolActionRequestRow,
        came: &CameOf,
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let ended = sqlx::query(
            "UPDATE tool_action_requests SET status = ?, resolved_at = ?, updated_at = ? \
             WHERE id = ? AND status = 'executing'",
        )
        .bind(came.status)
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(request.id.to_string())
        .execute(&mut *tx)
        .await?;
        if ended.rows_affected() == 0 {
            return Ok(false);
        }
        let is_done = came.status == "executed";
        let (hash, size) = measures(came.summary.as_ref());
        sqlx::query(
            "UPDATE tool_invocations SET status = ?, error_code = ?, error_message = ?, \
               idempotency_key = CASE WHEN ? = 1 OR provider_type = 'slack' \
                 THEN idempotency_key END, \
               result_summary = COALESCE(?, result_summary), \
               result_hash = COALESCE(?, result_hash), \
               result_size_bytes = COALESCE(?, result_size_bytes), \
               started_at = COALESCE(started_at, ?), completed_at = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(if is_done { "succeeded" } else { "failed" })
        .bind(came.code.clone())
        .bind(came.message.clone())
        // Else the same could never be asked for again. What may be done keeps its
        // key, and for Slack the agent chooses a new one.
        .bind(i64::from(is_done || came.is_uncertain))
        .bind(came.summary.as_ref().map(Value::to_string))
        .bind(hash)
        .bind(size)
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(request.invocation_id.to_string())
        .execute(&mut *tx)
        .await?;
        if let Some(card) = request.interaction_id {
            let before: Option<Option<String>> = sqlx::query_scalar(
                "SELECT result FROM issue_thread_interactions WHERE id = ? AND company_id = ?",
            )
            .bind(card.to_string())
            .bind(request.company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            let before = before.flatten();
            let before = before.and_then(|before| serde_json::from_str::<Value>(&before).ok());
            let mut result = before
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({ "version": 1, "outcome": "accepted" }));
            if !result["toolAction"].is_object() {
                result["toolAction"] = json!({ "version": 1 });
            }
            let on_card = &mut result["toolAction"];
            on_card["status"] = json!(came.status);
            on_card["errorCode"] = json!(came.code);
            on_card["errorMessage"] = json!(came.message);
            on_card["resultSummary"] = match &came.summary {
                Some(summary) => summary["summary"].clone(),
                None => Value::Null,
            };
            on_card["updatedAt"] = json!(stamp);
            sqlx::query(
                "UPDATE issue_thread_interactions SET result = ?, updated_at = ?, \
                   resolved_at = COALESCE(resolved_at, ?), \
                   resolved_by_user_id = COALESCE(resolved_by_user_id, ?), \
                   status = CASE status WHEN 'pending' THEN 'accepted' ELSE status END \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(result.to_string())
            .bind(stamp.clone())
            .bind(stamp)
            .bind(request.decided_by_user_id.clone())
            .bind(card.to_string())
            .bind(request.company_id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Begins with a call. False when somebody else did, or when it may not begin.
    pub async fn begin_tool_call(&self, company: Uuid, call: Uuid) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let begun = sqlx::query(
            "UPDATE tool_invocations SET status = 'executing', execution_run_id = run_id, \
               started_at = ?, updated_at = ?, completed_at = NULL, error_code = NULL, \
               error_message = NULL \
             WHERE id = ? AND company_id = ? AND (status IN ('authorized', 'rate_limited') \
               OR (status = 'denied' AND COALESCE(error_code, '') <> 'action_declined'))",
        )
        .bind(stamp.clone())
        .bind(stamp)
        .bind(call.to_string())
        .bind(company.to_string())
        .execute(self.pool())
        .await?;
        Ok(begun.rows_affected() > 0)
    }

    /// Notes what came of a call. One that surely was not done can be made again.
    pub async fn end_tool_call(
        &self,
        company: Uuid,
        call: Uuid,
        ended: &EndedCall,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let (hash, size) = measures(ended.summary.as_ref());
        let holds = ended.status == "succeeded" || ended.is_uncertain;
        sqlx::query(
            "UPDATE tool_invocations SET status = ?, error_code = ?, error_message = ?, \
               idempotency_key = CASE WHEN ? = 1 THEN idempotency_key END, \
               result_summary = ?, result_hash = ?, result_size_bytes = ?, \
               completed_at = ?, updated_at = ? \
             WHERE id = ? AND company_id = ? AND status = 'executing'",
        )
        .bind(ended.status)
        .bind(ended.code.clone())
        .bind(ended.message.clone())
        .bind(i64::from(holds))
        .bind(ended.summary.as_ref().map(Value::to_string))
        .bind(hash)
        .bind(size)
        .bind(stamp.clone())
        .bind(stamp)
        .bind(call.to_string())
        .bind(company.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Ends the calls that were being done when the server stopped.
    pub async fn end_calls_left(&self, code: &str, why: &str) -> StoreResult<()> {
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE tool_invocations SET status = 'failed', error_code = ?, error_message = ?, \
               completed_at = ?, updated_at = ? \
             WHERE status = 'executing' AND provider_type = 'mcp_remote_http' \
               AND updated_at < ?",
        )
        .bind(code.to_owned())
        .bind(why.to_owned())
        .bind(stamp.clone())
        .bind(stamp)
        .bind(fmt_time(now() - LONGEST_DOING))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// What was approved and then left, as the server stopped.
    pub async fn approved_and_left(&self) -> StoreResult<Vec<ToolActionRequestRow>> {
        self.left_since(
            "q.status = 'approved' AND EXISTS (SELECT 1 FROM tool_invocations v \
             WHERE v.id = q.invocation_id AND v.provider_type IN ('slack', 'mcp_remote_http'))",
            LONGEST_WAIT,
        )
        .await
    }

    /// What was being done when the server stopped. Nobody knows how far it got.
    pub async fn begun_and_left(&self) -> StoreResult<Vec<ToolActionRequestRow>> {
        self.left_since("q.status = 'executing'", LONGEST_DOING)
            .await
    }

    async fn left_since(
        &self,
        which: &'static str,
        since: Duration,
    ) -> StoreResult<Vec<ToolActionRequestRow>> {
        let sql = format!(
            "SELECT q.company_id, q.id FROM tool_action_requests q \
             WHERE {which} AND q.updated_at < ? ORDER BY q.updated_at LIMIT ?"
        );
        let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(fmt_time(now() - since))
            .bind(MOST_AT_ONCE)
            .fetch_all(self.pool())
            .await?;
        let mut found = Vec::new();
        for (company, id) in rows {
            let (company, id) = (parse_uuid("company_id", &company)?, parse_uuid("id", &id)?);
            found.extend(self.get_action_request_in_company(company, id).await?);
        }
        Ok(found)
    }

    /// What came of things, and is still to be told, the oldest first. Not while
    /// the run goes on that asked, nor while its task waits for another answer.
    pub async fn outcomes_to_tell(&self, task: Option<Uuid>) -> StoreResult<Vec<Outcome>> {
        let sql = format!(
            "SELECT q.id, d.company_id, d.issue_id, d.interaction_id, t.kind, t.status, \
               q.decided_by_user_id, v.run_id, \
               CASE WHEN i.assignee_agent_id = q.requested_by_agent_id \
                 AND i.status NOT IN ('done', 'cancelled') THEN i.assignee_agent_id END AS agent \
             FROM tool_action_deliveries d \
             JOIN tool_action_requests q ON q.id = d.action_request_id \
             JOIN tool_invocations v ON v.id = q.invocation_id \
             JOIN issues i ON i.id = d.issue_id \
             JOIN issue_thread_interactions t ON t.id = d.interaction_id \
             WHERE d.delivered_at IS NULL AND q.status IN {OVER} AND q.updated_at > ? \
               AND COALESCE(?, d.issue_id) = d.issue_id \
               AND NOT EXISTS (SELECT 1 FROM heartbeat_runs r \
                 WHERE r.id = v.run_id AND r.status IN ('queued', 'running')) \
               AND NOT EXISTS (SELECT 1 FROM issue_thread_interactions o \
                 WHERE o.issue_id = d.issue_id AND o.status = 'pending') \
               AND NOT EXISTS (SELECT 1 FROM agents a WHERE a.id = i.assignee_agent_id \
                 AND a.status IN ('paused', 'terminated', 'pending_approval')) \
             ORDER BY d.created_at, d.action_request_id LIMIT ?"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(fmt_time(now() - NEWS))
            .bind(task.map(|task| task.to_string()))
            .bind(MOST_AT_ONCE)
            .fetch_all(self.pool())
            .await?;
        let found = |row: &sqlx::any::AnyRow| -> StoreResult<Outcome> {
            let id = |column: &str| parse_uuid(column, &text(row, column)?);
            Ok(Outcome {
                request: id("id")?,
                company: id("company_id")?,
                task: id("issue_id")?,
                card: id("interaction_id")?,
                card_kind: text(row, "kind")?,
                card_status: text(row, "status")?,
                decided_by: opt_text(row, "decided_by_user_id")?,
                run: opt_uuid(row, "run_id")?,
                agent: opt_uuid(row, "agent")?,
            })
        };
        rows.iter().map(found).collect()
    }

    /// Notes that these are told, or not worth it any more.
    pub async fn outcomes_told(&self, requests: &[Uuid]) -> StoreResult<()> {
        let stamp = fmt_time(now());
        for request in requests {
            sqlx::query(
                "UPDATE tool_action_deliveries SET delivered_at = ? \
                 WHERE action_request_id = ? AND delivered_at IS NULL",
            )
            .bind(stamp.clone())
            .bind(request.to_string())
            .execute(self.pool())
            .await?;
        }
        Ok(())
    }

    /// A channel that the bot made for somebody. That it was approved does not
    /// mean that the agent answers there.
    pub async fn keep_new_slack_channel(
        &self,
        (company, endpoint): (Uuid, Uuid),
        channel: &str,
        name: &str,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO chat_endpoint_resources (id, company_id, endpoint_id, type, \
               provider_resource_id, label, availability, enabled, metadata, created_at, \
               updated_at) \
             VALUES (?, ?, ?, 'channel', ?, ?, 'available', 0, ?, ?, ?) \
             ON CONFLICT (endpoint_id, type, provider_resource_id) \
             DO UPDATE SET enabled = 0, updated_at = excluded.updated_at",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(endpoint.to_string())
        .bind(channel.to_owned())
        .bind(format!("#{name}"))
        .bind(json!({ "source": "slack_tool_create_channel" }).to_string())
        .bind(stamp.clone())
        .bind(stamp)
        .execute(self.pool())
        .await?;
        Ok(())
    }
}
