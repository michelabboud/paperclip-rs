//! Sending messages to the chats of others (P115, plan
//! `docs/plans/parity/p115-slack-sending.md`; TS
//! `services/chat-channels/publications/`). A message is claimed before it is
//! sent. When nobody can say whether it went out, it waits for a person, so
//! that nothing is said twice.

use paperclip_domain::{new_id, now};
use serde_json::json;
use sqlx::AnyConnection;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    CHAT_PUBLICATION_DISPATCH_DEFERRED, ChatEndpointRow, Store, StoreError, StoreResult, fmt_time,
    int, json_text, parse_uuid, text,
};

/// How often one is tried when it could not be sent.
const MOST_TRIES: i64 = 5;
const NOT_CONNECTED_THEN: &str =
    "It was written before Slack was connected. Send it again if it is still wanted.";
const GONE: &str = "The chat or its connection is gone.";
const LOST: &str = "The server stopped while it was sent. Look in the chat whether it is there.";

/// A message whose turn it is, and where it goes.
#[derive(Debug, Clone)]
pub struct ToSend {
    pub id: Uuid,
    pub company: Uuid,
    pub endpoint: Uuid,
    pub text: String,
    pub tries: i64,
    pub bot_token: Uuid,
    pub channel: String,
    pub thread: String,
}

/// Why a message is not there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotSent {
    /// It was not taken, and can be in a while. Slack can ask for that without
    /// that it counts as a try.
    Later {
        after: Duration,
        is_asked: bool,
    },
    /// It may be there or not.
    Unknown,
    /// The connection does not work any more.
    SignInFailed,
    /// This chat is not there any more.
    NoPlace,
    Refused,
}

/// What a person says about a message that may have gone out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    IsThere,
    SendAgain,
    GiveUp,
}

/// Slack, as its token tells of it.
#[derive(Debug, Clone)]
pub struct SlackBot {
    pub token: Uuid,
    pub signing_secret: Option<Uuid>,
    pub team: String,
    pub user: String,
    pub name: Option<String>,
}

fn to_send(row: &sqlx::any::AnyRow) -> StoreResult<ToSend> {
    let payload = json_text(row, "payload")?;
    Ok(ToSend {
        id: parse_uuid("id", &text(row, "id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        endpoint: parse_uuid("endpoint_id", &text(row, "endpoint_id")?)?,
        text: payload["text"].as_str().unwrap_or_default().to_owned(),
        tries: int(row, "attempts")?,
        bot_token: parse_uuid("bot_token_secret_id", &text(row, "bot_token_secret_id")?)?,
        channel: text(row, "external_conversation_id")?,
        thread: text(row, "external_thread_id")?,
    })
}

impl Store {
    /// The oldest message of each chat that can go to Slack now. The ones after
    /// it wait, also when it is not known whether it went out.
    pub async fn slack_messages_to_send(&self, most: i64) -> StoreResult<Vec<ToSend>> {
        let rows = sqlx::query(
            "SELECT p.id, p.company_id, p.endpoint_id, p.payload, p.attempts, \
               e.bot_token_secret_id, c.external_conversation_id, c.external_thread_id \
             FROM chat_publications p \
             JOIN chat_endpoints e ON e.id = p.endpoint_id \
             JOIN chat_conversations c ON c.id = p.conversation_id \
             WHERE p.state IN ('pending', 'retry') \
               AND (p.next_attempt_at IS NULL OR p.next_attempt_at <= ?) \
               AND e.provider = 'slack' AND e.status IN ('active', 'verifying') \
               AND e.bot_token_secret_id IS NOT NULL \
               AND c.state NOT IN ('unavailable', 'endpoint_removed') \
               AND NOT EXISTS (SELECT 1 FROM chat_publications q \
                 WHERE q.conversation_id = p.conversation_id \
                   AND q.state IN ('pending', 'retry', 'streaming', 'delivery_unknown') \
                   AND (q.created_at < p.created_at OR (q.created_at = p.created_at \
                     AND (q.part < p.part OR (q.part = p.part AND q.id < p.id))))) \
             ORDER BY p.created_at, p.part, p.id LIMIT ?",
        )
        .bind(fmt_time(now()))
        .bind(most)
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(to_send).collect()
    }

    /// Has a text that is too long go out as several messages. False when it is
    /// not as it was any more.
    pub async fn split_message(&self, one: &ToSend, parts: &[String]) -> StoreResult<bool> {
        let Some((first, rest)) = parts.split_first() else {
            return Ok(false);
        };
        let mut tx = self.begin_write().await?;
        let set = sqlx::query(
            "UPDATE chat_publications SET payload = ?, updated_at = ? \
             WHERE id = ? AND state IN ('pending', 'retry') AND attempts = ?",
        )
        .bind(json!({ "text": first }).to_string())
        .bind(fmt_time(now()))
        .bind(one.id.to_string())
        .bind(one.tries)
        .execute(&mut *tx)
        .await?;
        if set.rows_affected() == 0 {
            return Ok(false);
        }
        for (part, words) in (1_i64..).zip(rest) {
            sqlx::query(
                "INSERT INTO chat_publications (id, company_id, endpoint_id, conversation_id, \
                   issue_id, comment_id, idempotency_key, payload, part, created_at, updated_at) \
                 SELECT ?, company_id, endpoint_id, conversation_id, issue_id, comment_id, \
                   idempotency_key || ?, ?, part + ?, created_at, updated_at \
                 FROM chat_publications WHERE id = ?",
            )
            .bind(new_id().to_string())
            .bind(format!(":part:{part}"))
            .bind(json!({ "text": words }).to_string())
            .bind(part)
            .bind(one.id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Takes a message to send it. False when somebody else did, or when it is
    /// not to go out like that any more.
    pub async fn claim_message(
        &self,
        one: &ToSend,
        claim: Uuid,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        let set = sqlx::query(
            "UPDATE chat_publications SET state = 'streaming', attempts = attempts + 1, \
               claim = ?, claimed_until = ?, updated_at = ? \
             WHERE id = ? AND state IN ('pending', 'retry') AND attempts = ? \
               AND EXISTS (SELECT 1 FROM chat_endpoints e WHERE e.id = endpoint_id \
                 AND e.status IN ('active', 'verifying') AND e.bot_token_secret_id = ?)",
        )
        .bind(claim.to_string())
        .bind(fmt_time(until))
        .bind(fmt_time(now()))
        .bind(one.id.to_string())
        .bind(one.tries)
        .bind(one.bot_token.to_string())
        .execute(self.pool())
        .await?;
        Ok(set.rows_affected() == 1)
    }

    /// The message is there, known by `message`.
    pub async fn message_sent(
        &self,
        one: &ToSend,
        claim: Uuid,
        message: &str,
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let set = sqlx::query(
            "UPDATE chat_publications SET state = 'published', provider_message_id = ?, \
               published_at = ?, next_attempt_at = NULL, redacted_error = NULL, claim = NULL, \
               claimed_until = NULL, updated_at = ? \
             WHERE id = ? AND claim = ? AND state = 'streaming'",
        )
        .bind(message.to_owned())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(one.id.to_string())
        .bind(claim.to_string())
        .execute(&mut *tx)
        .await?;
        if set.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO chat_message_links (id, company_id, endpoint_id, conversation_id, \
               comment_id, provider_message_id, direction, created_at) \
             SELECT ?, company_id, endpoint_id, conversation_id, comment_id, ?, 'outbound', ? \
             FROM chat_publications WHERE id = ? ON CONFLICT DO NOTHING",
        )
        .bind(new_id().to_string())
        .bind(message.to_owned())
        .bind(stamp.clone())
        .bind(one.id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE chat_endpoints SET last_publication_at = ?, last_error = NULL WHERE id = ?",
        )
        .bind(stamp)
        .bind(one.endpoint.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The message is not there, or nobody knows. `why` is for people. What
    /// began at `began` says nothing about a token that came after that.
    pub async fn message_not_sent(
        &self,
        one: &ToSend,
        claim: Uuid,
        (outcome, why): (&NotSent, &str),
        began: OffsetDateTime,
    ) -> StoreResult<bool> {
        let tries = one.tries + 1;
        let (state, after) = match outcome {
            NotSent::Later { after, is_asked } if *is_asked || tries < MOST_TRIES => {
                ("retry", Some(*after))
            }
            NotSent::Unknown => ("delivery_unknown", None),
            NotSent::NoPlace => ("cancelled", None),
            NotSent::Later { .. } | NotSent::SignInFailed | NotSent::Refused => ("failed", None),
        };
        // Slack said when, which is no try of ours.
        let is_asked = matches!(outcome, NotSent::Later { is_asked: true, .. });
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let set = sqlx::query(
            "UPDATE chat_publications SET state = ?, attempts = attempts - ?, \
               next_attempt_at = ?, redacted_error = ?, claim = NULL, claimed_until = NULL, \
               updated_at = ? \
             WHERE id = ? AND claim = ? AND state = 'streaming'",
        )
        .bind(state)
        .bind(i64::from(is_asked))
        .bind(after.map(|after| fmt_time(now() + after)))
        .bind(why.to_owned())
        .bind(stamp.clone())
        .bind(one.id.to_string())
        .bind(claim.to_string())
        .execute(&mut *tx)
        .await?;
        if set.rows_affected() == 0 {
            return Ok(false);
        }
        if *outcome == NotSent::SignInFailed {
            sqlx::query(
                "UPDATE chat_endpoints SET status = 'attention', last_error = ?, \
                   health_message = 'Provider credentials or permissions need attention', \
                   updated_at = ? \
                 WHERE id = ? AND status IN ('active', 'verifying') AND bot_token_secret_id = ? \
                   AND NOT EXISTS (SELECT 1 FROM company_secrets s \
                     WHERE s.id = bot_token_secret_id AND s.updated_at > ?)",
            )
            .bind(why.to_owned())
            .bind(stamp.clone())
            .bind(one.endpoint.to_string())
            .bind(one.bot_token.to_string())
            .bind(fmt_time(began))
            .execute(&mut *tx)
            .await?;
        }
        if *outcome == NotSent::NoPlace {
            sqlx::query(
                "UPDATE chat_conversations SET state = 'unavailable', updated_at = ? \
                 WHERE id = (SELECT conversation_id FROM chat_publications WHERE id = ?)",
            )
            .bind(stamp)
            .bind(one.id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Settles what nobody sends any more: what was being sent when a server
    /// stopped, and what has no place to go to.
    pub async fn settle_lost_messages(&self) -> StoreResult<()> {
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE chat_publications SET state = 'delivery_unknown', redacted_error = ?, \
               claim = NULL, claimed_until = NULL, updated_at = ? \
             WHERE state = 'streaming' AND claimed_until < ?",
        )
        .bind(LOST)
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(self.pool())
        .await?;
        sqlx::query(
            "UPDATE chat_publications SET state = 'cancelled', next_attempt_at = NULL, \
               redacted_error = ?, updated_at = ? \
             WHERE state IN ('pending', 'retry') AND (EXISTS (SELECT 1 FROM chat_endpoints e \
                 WHERE e.id = endpoint_id AND e.status IN ('revoked', 'archived')) \
               OR EXISTS (SELECT 1 FROM chat_conversations c WHERE c.id = conversation_id \
                 AND c.state IN ('unavailable', 'endpoint_removed')))",
        )
        .bind(GONE)
        .bind(stamp)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Tries a message once more that was refused.
    pub async fn replay_message(&self, company: Uuid, message: Uuid) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        can_send(&mut tx, company, message).await?;
        let stamp = fmt_time(now());
        let set = sqlx::query(
            "UPDATE chat_publications SET state = 'retry', next_attempt_at = ?, \
               redacted_error = NULL, updated_at = ? \
             WHERE company_id = ? AND id = ? AND state = 'failed'",
        )
        .bind(stamp.clone())
        .bind(stamp)
        .bind(company.to_string())
        .bind(message.to_string())
        .execute(&mut *tx)
        .await?;
        if set.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "This publication is already being replayed".to_owned(),
            ));
        }
        Ok(tx.commit().await?)
    }

    /// Does what a person says about a message that may have gone out.
    pub async fn settle_message(
        &self,
        company: Uuid,
        message: Uuid,
        settled: Settled,
        by: &str,
    ) -> StoreResult<()> {
        let (state, action, why) = match settled {
            Settled::IsThere => ("published", "chat.publication_mark_delivered", None),
            Settled::SendAgain => ("retry", "chat.publication_retry_anyway", None),
            Settled::GiveUp => (
                "cancelled",
                "chat.publication_cancel",
                Some("Cancelled by an operator after an unconfirmed provider delivery"),
            ),
        };
        let mut tx = self.begin_write().await?;
        if settled == Settled::SendAgain {
            can_send(&mut tx, company, message).await?;
        }
        let stamp = fmt_time(now());
        let is_there = (settled == Settled::IsThere).then(|| stamp.clone());
        let row = sqlx::query(
            "UPDATE chat_publications SET state = ?, redacted_error = ?, next_attempt_at = NULL, \
               published_at = COALESCE(?, published_at), updated_at = ? \
             WHERE company_id = ? AND id = ? AND state = 'delivery_unknown' \
             RETURNING endpoint_id, conversation_id",
        )
        .bind(state)
        .bind(why)
        .bind(is_there.clone())
        .bind(stamp)
        .bind(company.to_string())
        .bind(message.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(StoreError::Conflict(
                "Only an unconfirmed publication needs an operator resolution".to_owned(),
            ));
        };
        let endpoint = text(&row, "endpoint_id")?;
        if is_there.is_some() {
            sqlx::query("UPDATE chat_endpoints SET last_publication_at = ? WHERE id = ?")
                .bind(is_there)
                .bind(endpoint.clone())
                .execute(&mut *tx)
                .await?;
        }
        let details = json!({
            "endpointId": endpoint,
            "conversationId": text(&row, "conversation_id")?,
            "previousState": "delivery_unknown",
            "nextState": state,
            "duplicateRiskAccepted": settled == Settled::SendAgain,
        });
        let entity = message.to_string();
        let what = ("user", by, action, "chat_publication", entity.as_str());
        let (kind, who, action, entity, id) = what;
        self.log_activity_on(
            &mut tx, company, kind, who, action, entity, id, None, None, &details,
        )
        .await?;
        Ok(tx.commit().await?)
    }

    /// Slack signs in with this token from now on. What was written while there
    /// was none is not sent.
    pub async fn connect_slack(
        &self,
        endpoint: Uuid,
        bot: &SlackBot,
    ) -> StoreResult<ChatEndpointRow> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let set = sqlx::query(
            "UPDATE chat_endpoints SET bot_token_secret_id = ?, \
               signing_secret_id = COALESCE(?, signing_secret_id), provider_account_id = ?, \
               bot_external_id = ?, bot_username = ?, bot_display_name = ?, last_error = NULL, \
               health_message = NULL, test_started_at = ?, updated_at = ?, \
               status = CASE WHEN status = 'draft' THEN 'verifying' \
                 WHEN status = 'attention' AND webhook_verified_at IS NULL THEN 'verifying' \
                 WHEN status = 'attention' THEN 'active' ELSE status END \
             WHERE id = ? AND provider = 'slack' AND status NOT IN ('revoked', 'archived') \
               AND (provider_account_id IS NULL OR provider_account_id = ?)",
        )
        .bind(bot.token.to_string())
        .bind(bot.signing_secret.map(|id| id.to_string()))
        .bind(bot.team.clone())
        .bind(bot.user.clone())
        .bind(bot.name.clone())
        .bind(bot.name.clone())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(endpoint.to_string())
        .bind(bot.team.clone())
        .execute(&mut *tx)
        .await?;
        if set.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "This connection is for another Slack workspace, or was removed. Make a new one."
                    .to_owned(),
            ));
        }
        sqlx::query(
            "UPDATE chat_publications SET state = 'cancelled', redacted_error = ?, updated_at = ? \
             WHERE endpoint_id = ? AND state = 'pending' AND redacted_error = ?",
        )
        .bind(NOT_CONNECTED_THEN)
        .bind(stamp)
        .bind(endpoint.to_string())
        .bind(CHAT_PUBLICATION_DISPATCH_DEFERRED)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_chat_endpoint(endpoint).await
    }
}

/// Refuses when the chat of a message is one that nothing can be sent to.
async fn can_send(conn: &mut AnyConnection, company: Uuid, message: Uuid) -> StoreResult<()> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT CASE WHEN e.provider = 'slack' AND e.bot_token_secret_id IS NOT NULL \
           AND e.status NOT IN ('revoked', 'archived') \
           AND c.state NOT IN ('unavailable', 'endpoint_removed') THEN 1 ELSE 0 END \
         FROM chat_publications p JOIN chat_endpoints e ON e.id = p.endpoint_id \
         JOIN chat_conversations c ON c.id = p.conversation_id \
         WHERE p.company_id = ? AND p.id = ?",
    )
    .bind(company.to_string())
    .bind(message.to_string())
    .fetch_optional(conn)
    .await?;
    match found {
        Some(1) => Ok(()),
        Some(_) => Err(StoreError::Conflict(
            "Nothing can be sent to this chat. Connect it again first.".to_owned(),
        )),
        None => Err(StoreError::NotFound(format!("publication {message}"))),
    }
}
