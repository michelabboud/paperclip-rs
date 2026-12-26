//! A message that somebody sends to themself in Slack to try a connection
//! (P120, plan `docs/plans/parity/p120-slack-test-message.md`; TS
//! `connectors/slack/test-message.ts`).

use paperclip_domain::{new_id, now};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::chat_slack_app::TAKEN;
use super::{ChatEndpointRow, Store, StoreResult, fmt_time, opt_text, parse_uuid, text};

/// So many in that time for a connection, whoever asks.
const MOST: i64 = 5;
const WITHIN: Duration = Duration::minutes(1);

/// What a message is for: whose request, by whom.
#[derive(Debug, Clone, Copy)]
pub struct SlackTestOf<'a> {
    pub endpoint: &'a ChatEndpointRow,
    pub person: &'a str,
    pub request: Uuid,
    /// An invitation to link the account, else the message itself.
    pub is_invitation: bool,
}

impl SlackTestOf<'_> {
    fn kind(self) -> &'static str {
        match self.is_invitation {
            true => "invitation",
            false => "message",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SlackTest {
    pub id: Uuid,
    pub account: String,
    pub is_sent: bool,
    pub chat: Option<String>,
    pub until: Option<String>,
}

/// Whether a message may be sent now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackTestTurn {
    Yours(Uuid),
    TooMany,
    /// Somebody is at it, or was.
    Taken,
}

impl Store {
    pub async fn slack_test(&self, of: SlackTestOf<'_>) -> StoreResult<Option<SlackTest>> {
        let row = sqlx::query(
            "SELECT id, account_id, status, chat, until FROM chat_slack_tests \
             WHERE endpoint_id = ? AND person = ? AND request_id = ? AND kind = ?",
        )
        .bind(of.endpoint.id.to_string())
        .bind(of.person.to_owned())
        .bind(of.request.to_string())
        .bind(of.kind())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(SlackTest {
            id: parse_uuid("id", &text(&row, "id")?)?,
            account: text(&row, "account_id")?,
            is_sent: text(&row, "status")? == "sent",
            chat: opt_text(&row, "chat")?,
            until: opt_text(&row, "until")?,
        }))
    }

    /// Takes the turn to send this one, before it goes out. Nobody else gets
    /// it, also when nothing is heard of it any more.
    pub async fn begin_slack_test(
        &self,
        of: SlackTestOf<'_>,
        account: &str,
    ) -> StoreResult<SlackTestTurn> {
        let (at, endpoint) = (now(), of.endpoint.id.to_string());
        let mut tx = self.begin_write().await?;
        // One after the other for a connection, also on Postgres.
        sqlx::query("UPDATE chat_endpoints SET updated_at = updated_at WHERE id = ?")
            .bind(endpoint.clone())
            .execute(&mut *tx)
            .await?;
        let lately: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_slack_tests WHERE endpoint_id = ? AND created_at >= ?",
        )
        .bind(endpoint.clone())
        .bind(fmt_time(at - WITHIN))
        .fetch_one(&mut *tx)
        .await?;
        let id = new_id();
        let made = match lately < MOST {
            false => 0,
            true => sqlx::query(
                "INSERT INTO chat_slack_tests (id, company_id, endpoint_id, person, request_id, \
                   kind, account_id, status, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'sending', ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(id.to_string())
            .bind(of.endpoint.company_id.to_string())
            .bind(endpoint)
            .bind(of.person.to_owned())
            .bind(of.request.to_string())
            .bind(of.kind())
            .bind(account.to_owned())
            .bind(fmt_time(at))
            .bind(fmt_time(at))
            .execute(&mut *tx)
            .await?
            .rows_affected(),
        };
        tx.commit().await?;
        Ok(match (made, lately < MOST) {
            (0, false) => SlackTestTurn::TooMany,
            (0, true) => SlackTestTurn::Taken,
            _ => SlackTestTurn::Yours(id),
        })
    }

    /// Notes that it went out, or without `sent` that nobody knows.
    pub async fn end_slack_test(
        &self,
        id: Uuid,
        sent: Option<(&str, Option<OffsetDateTime>)>,
    ) -> StoreResult<()> {
        let until = sent.and_then(|(_, until)| until);
        sqlx::query(
            "UPDATE chat_slack_tests SET status = ?, chat = ?, until = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(match sent {
            Some(_) => "sent",
            None => "uncertain",
        })
        .bind(sent.map(|(chat, _)| chat.to_owned()))
        .bind(until.map(fmt_time))
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The accounts in the workspace of a connection that are known to be this
    /// person's: the ones linked there, or else in another connection.
    pub async fn slack_accounts_of(
        &self,
        endpoint: &ChatEndpointRow,
        person: &str,
    ) -> StoreResult<Vec<String>> {
        let found: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT l.endpoint_id, p.external_id FROM chat_identity_links l \
             JOIN chat_external_principals p ON p.id = l.principal_id \
               AND p.company_id = l.company_id \
             WHERE l.company_id = ? AND l.paperclip_user_id = ? AND l.status = 'linked' \
               AND p.provider = 'slack' AND p.provider_account_id = ? AND p.is_bot = 0 \
             ORDER BY p.external_id",
        )
        .bind(endpoint.company_id.to_string())
        .bind(person.to_owned())
        .bind(endpoint.provider_account_id.clone())
        .fetch_all(self.pool())
        .await?;
        let here = endpoint.id.to_string();
        let is_known_here = found.iter().any(|(of, _)| *of == here);
        let mut accounts = Vec::new();
        for (of, account) in found {
            if (of == here || !is_known_here) && !accounts.contains(&account) {
                accounts.push(account);
            }
        }
        Ok(accounts)
    }

    /// Lets whose account it is link it until then, by the link with that
    /// `hash`. False when it is somebody else's, or was taken off meanwhile.
    pub async fn invite_slack_account(
        &self,
        endpoint: &ChatEndpointRow,
        (principal, person): (Uuid, &str),
        (hash, until): (&str, OffsetDateTime),
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let (company, id) = (endpoint.company_id.to_string(), endpoint.id.to_string());
        let mut tx = self.begin_write().await?;
        let taken: Option<i64> = sqlx::query_scalar(TAKEN)
            .bind(company.clone())
            .bind(principal.to_string())
            .bind(person.to_owned())
            .bind(id.clone())
            .fetch_optional(&mut *tx)
            .await?;
        if taken.is_some() {
            return Ok(false);
        }
        let set = sqlx::query(
            "INSERT INTO chat_identity_links (id, company_id, endpoint_id, principal_id, status, \
               confirmation_token_hash, expires_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'pending', ?, ?, ?, ?) \
             ON CONFLICT (endpoint_id, principal_id) DO UPDATE SET status = 'pending', \
               paperclip_user_id = NULL, confirmed_at = NULL, \
               confirmation_token_hash = excluded.confirmation_token_hash, \
               expires_at = excluded.expires_at, updated_at = excluded.updated_at \
             WHERE chat_identity_links.status IN ('pending', 'expired')",
        )
        .bind(new_id().to_string())
        .bind(company)
        .bind(id)
        .bind(principal.to_string())
        .bind(hash.to_owned())
        .bind(fmt_time(until))
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(set.rows_affected() > 0)
    }

    /// Whether an account is somebody else's, or was taken off the connection.
    pub async fn is_slack_account_taken(
        &self,
        endpoint: &ChatEndpointRow,
        principal: Uuid,
        person: &str,
    ) -> StoreResult<bool> {
        let taken: Option<i64> = sqlx::query_scalar(TAKEN)
            .bind(endpoint.company_id.to_string())
            .bind(principal.to_string())
            .bind(person.to_owned())
            .bind(endpoint.id.to_string())
            .fetch_optional(self.pool())
            .await?;
        Ok(taken.is_some())
    }
}
