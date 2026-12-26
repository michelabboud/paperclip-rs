//! Whether a new chat connection works both ways (P118, plan
//! `docs/plans/parity/p118-chat-setup-test.md`; TS
//! `services/chat-channels/setup-probes.ts`).

use paperclip_domain::now;
use uuid::Uuid;

use super::{ChatEndpointRow, Store, StoreError, StoreResult, fmt_time};

/// How far the test of a connection got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupTest {
    /// Nobody wrote since it began.
    NothingCame,
    /// Nobody wrote again in a thread, without naming the bot.
    NoFollowUp,
    /// The agent did not answer that yet, or the answer did not go out.
    NoAnswer,
    Works,
}

impl Store {
    /// How far the test got that began then.
    pub async fn chat_setup_test(
        &self,
        endpoint: &ChatEndpointRow,
        began: &str,
    ) -> StoreResult<SetupTest> {
        let last = endpoint.last_event_at.as_deref();
        if last.is_none_or(|last| last < began) {
            return Ok(SetupTest::NothingCame);
        }
        // The answer is known by the run that heard the message (P116).
        let answered: Vec<i64> = sqlx::query_scalar(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM chat_publications p \
                 JOIN issue_comments k ON k.id = p.comment_id \
                 JOIN heartbeat_runs r ON r.id = k.created_by_run_id \
                 WHERE p.company_id = d.company_id \
                   AND p.idempotency_key = 'run:' || d.run_id || ':ended:' || d.conversation_id \
                   AND p.state = 'published' AND p.published_at >= d.processed_at \
                   AND k.author_agent_id = e.assigned_agent_id AND r.status = 'succeeded') \
               THEN 1 ELSE 0 END \
             FROM chat_deliveries d \
             JOIN chat_endpoints e ON e.id = d.endpoint_id \
             JOIN chat_conversations c ON c.id = d.conversation_id \
             WHERE d.endpoint_id = ? AND d.state = 'processed' AND d.event_kind = 'message' \
               AND d.created_at >= ? AND d.processed_at >= ? \
               AND d.provider_event_id <> \
                 'slack:' || c.external_conversation_id || ':' || c.external_thread_id",
        )
        .bind(endpoint.id.to_string())
        .bind(began.to_owned())
        .bind(began.to_owned())
        .fetch_all(self.pool())
        .await?;
        Ok(match answered.iter().max() {
            None => SetupTest::NoFollowUp,
            Some(0) => SetupTest::NoAnswer,
            Some(_) => SetupTest::Works,
        })
    }

    /// Has a connection work from now on whose test, which began then, went
    /// well.
    pub async fn finish_chat_setup_test(
        &self,
        endpoint: Uuid,
        began: &str,
    ) -> StoreResult<ChatEndpointRow> {
        let stamp = fmt_time(now());
        let set = sqlx::query(
            "UPDATE chat_endpoints SET status = 'active', setup_step = 'complete', \
               test_started_at = NULL, health_message = 'Connected', \
               activated_at = COALESCE(activated_at, ?), updated_at = ? \
             WHERE id = ? AND status = 'verifying' AND test_started_at = ?",
        )
        .bind(stamp.clone())
        .bind(stamp)
        .bind(endpoint.to_string())
        .bind(began.to_owned())
        .execute(self.pool())
        .await?;
        if set.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "This setup test was superseded by a reconnect".to_owned(),
            ));
        }
        self.get_chat_endpoint(endpoint).await
    }
}
