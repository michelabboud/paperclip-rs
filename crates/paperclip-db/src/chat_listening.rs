//! What is said to agents in the chats of others, and what comes of it (P116,
//! plan `docs/plans/parity/p116-slack-listening.md`; TS
//! `services/chat-channels/inbound/` and `chat-run-publications.ts`).
//!
//! A message is taken in whole or not at all, so that Slack can bring it again.
//! Only what a linked person says sets the agent to work, and that person's
//! rights are looked at again right before it.

use paperclip_domain::{IssuePriority, IssueStatus, new_id, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use time::Duration;
use uuid::Uuid;

use super::{
    IssueCreator, NewComment, NewIssue, Store, StoreResult, fmt_time, identity_stampable, int,
    opt_text, parse_uuid, text,
};

/// How often an agent is tried to be woken for a message.
const MOST_TRIES: i64 = 8;
/// What came of a run before that is old news.
const NEWS: Duration = Duration::hours(24);
/// Rows of `m` who may act, and do not only look.
const TAKES_PART: &str = "m.principal_type = 'user' AND m.status = 'active' \
     AND COALESCE(m.membership_role, '') <> 'viewer'";

/// Whether who wrote a message may have the agent work on it now: rows of `d`,
/// a message, `e`, its connection, `c`, its chat, `i`, the task and `k`, the
/// comment.
pub(crate) const MAY_ASK: &str = "e.status IN ('active', 'verifying') \
                 AND c.state IN ('active', 'waiting') \
                 AND i.assignee_agent_id = e.assigned_agent_id AND i.hidden_at IS NULL \
                 AND i.status NOT IN ('backlog', 'done', 'cancelled') \
                 AND k.deleted_at IS NULL AND k.author_user_id = d.person_id \
                 AND EXISTS (SELECT 1 FROM chat_identity_links s \
                   JOIN company_memberships m ON m.company_id = s.company_id \
                     AND m.principal_id = s.paperclip_user_id AND m.principal_type = 'user' \
                     AND m.status = 'active' AND COALESCE(m.membership_role, '') <> 'viewer' \
                   WHERE s.endpoint_id = e.id AND s.principal_id = d.principal_id \
                     AND s.status = 'linked' AND s.paperclip_user_id = d.person_id) \
                 AND CASE WHEN c.is_direct_message = 1 THEN e.allow_direct_messages = 1 \
                   ELSE EXISTS (SELECT 1 FROM chat_endpoint_resources r \
                     WHERE r.endpoint_id = e.id AND r.type = 'channel' \
                       AND r.provider_resource_id = c.external_conversation_id \
                       AND r.enabled = 1 AND r.availability = 'available') END";

/// A message in Slack.
#[derive(Debug, Clone)]
pub struct SlackMessage {
    pub channel: String,
    /// The first message of its thread, which can be itself.
    pub thread: String,
    pub ts: String,
    /// Who wrote it, as Slack knows them.
    pub writer: String,
    pub text: String,
    /// What a task is called that begins with it.
    pub title: String,
    pub names_bot: bool,
}

impl SlackMessage {
    fn is_direct(&self) -> bool {
        self.channel.starts_with('D')
    }

    fn key(&self) -> String {
        format!("slack:{}:{}", self.channel, self.ts)
    }

    fn event(&self, is_whole: bool) -> Value {
        json!({
            "providerEventId": self.key(),
            "externalUserId": self.writer,
            "text": is_whole.then_some(&self.text),
            "externalConversationId": self.channel,
            "externalThreadId": self.thread,
            "providerMessageId": self.ts,
        })
    }
}

/// What became of a message.
#[derive(Debug, Clone)]
pub enum Taken {
    /// It was here before, as this delivery.
    Before(Uuid),
    LeftOut(&'static str),
    In(TakenIn),
}

#[derive(Debug, Clone)]
pub struct TakenIn {
    pub delivery: Uuid,
    pub conversation: Uuid,
    pub task: Uuid,
    pub comment: Uuid,
    /// Who said it, if they are linked. Others are guests.
    pub person: Option<String>,
    /// The task was closed until then.
    pub taken_up_from: Option<IssueStatus>,
}

/// A chat that begins, and the task that it is about.
#[derive(Debug, Clone)]
pub struct NewChat<'a> {
    pub company: Uuid,
    pub endpoint: Uuid,
    pub agent: Uuid,
    /// Such as `Slack`.
    pub provider: &'a str,
    pub title: &'a str,
    pub channel: &'a str,
    pub thread: &'a str,
    pub generation: i64,
    pub url: Option<&'a str>,
    pub is_direct: bool,
    /// Whom the task belongs to.
    pub person: Option<&'a str>,
}

/// A message for which its agent is to be woken.
#[derive(Debug, Clone)]
pub struct ToWakeFor {
    pub delivery: Uuid,
    pub company: Uuid,
    pub agent: Uuid,
    pub task: Uuid,
    pub comment: Uuid,
    pub person: String,
    /// Whether they may still have the agent work on that.
    pub may: bool,
}

/// How a run went, for the chat that waits for it.
#[derive(Debug, Clone)]
pub struct ToTell {
    pub run: Uuid,
    pub conversation: Uuid,
    pub company: Uuid,
    pub endpoint: Uuid,
    pub task: Uuid,
    pub agent_name: String,
    pub has_worked: bool,
    /// It waits for an answer to a card.
    pub asks: bool,
    /// The last that the agent said on the task.
    pub comment: Option<(Uuid, String)>,
    /// Whether the chat still takes that.
    pub is_open: bool,
}

/// What a run of a task has to know of its chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatOfTask {
    pub is_direct: bool,
    /// How its owner wants the agent to write there.
    pub wishes: String,
}

/// The connection as it is now.
struct Endpoint {
    id: Uuid,
    company: Uuid,
    agent: Uuid,
    sponsor: Option<String>,
    account: Option<String>,
    takes_direct: bool,
    takes_guests: bool,
    wants_mention: bool,
    speaks: bool,
}

impl Store {
    /// Takes in a message from Slack: who said it, the task it is about, and
    /// the comment there.
    pub async fn take_slack_message(
        &self,
        company: Uuid,
        endpoint: Uuid,
        said: &SlackMessage,
    ) -> StoreResult<Taken> {
        let mut tx = self.begin_tree_write(company).await?;
        if said.names_bot {
            // Slack tells of a mention twice. Before its bot is known, only the
            // second one says that it was named.
            sqlx::query(
                "DELETE FROM chat_deliveries WHERE endpoint_id = ? AND provider_event_id = ? \
                   AND state = 'filtered'",
            )
            .bind(endpoint.to_string())
            .bind(said.key())
            .execute(&mut *tx)
            .await?;
        }
        let known: Option<String> = sqlx::query_scalar(
            "SELECT id FROM chat_deliveries WHERE endpoint_id = ? AND provider_event_id = ?",
        )
        .bind(endpoint.to_string())
        .bind(said.key())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(known) = known {
            return Ok(Taken::Before(parse_uuid("id", &known)?));
        }
        let Some(to) = open_endpoint(&mut tx, company, endpoint).await? else {
            return Ok(Taken::LeftOut("Connection is not active"));
        };
        let place = place_of(&mut tx, &to, said).await?;
        let latest = match place {
            Ok(latest) => latest,
            Err(why) => return leave_out(tx, &to, said, why).await,
        };
        let (writer, person) = who_wrote(&mut tx, &to, said).await?;
        let person = match person {
            Ok(person) => person,
            Err(why) => return leave_out(tx, &to, said, why).await,
        };

        let delivery = new_id();
        let stamp = fmt_time(now());
        // Of a guest nothing is to follow. For the others an agent is woken next.
        let state = if person.is_some() {
            "processing"
        } else {
            "processed"
        };
        let done = person.is_none().then(|| stamp.clone());
        sqlx::query(
            "INSERT INTO chat_deliveries (id, company_id, endpoint_id, provider_event_id, \
               deduplication_key, event_kind, normalized_event, state, principal_id, person_id, \
               received_at, processed_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(delivery.to_string())
        .bind(company.to_string())
        .bind(endpoint.to_string())
        .bind(said.key())
        .bind(said.key())
        .bind(if said.names_bot { "mention" } else { "message" })
        .bind(said.event(true).to_string())
        .bind(state)
        .bind(writer.to_string())
        .bind(person.clone())
        .bind(stamp.clone())
        .bind(done)
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;

        let (conversation, task) = match latest {
            Latest::Open(conversation, task) => (conversation, task),
            Latest::Over(generation) => {
                let sponsor = to.sponsor.as_deref();
                let place = format!("Chat {}", said.channel);
                let title = match person {
                    Some(_) => said.title.as_str(),
                    // Words of a guest stay in the comment, which is marked.
                    None => place.as_str(),
                };
                let new = NewChat {
                    company,
                    endpoint,
                    agent: to.agent,
                    provider: "Slack",
                    title,
                    channel: &said.channel,
                    thread: &said.thread,
                    generation: generation + 1,
                    url: None,
                    is_direct: said.is_direct(),
                    person: person.as_deref().or(sponsor),
                };
                begin_chat_on(&mut tx, &new).await?
            }
        };
        let taken_up_from = match person {
            Some(_) => take_up_on(&mut tx, company, task).await?,
            None => None,
        };
        let guest = format!("chat:slack:{}", said.writer);
        let mark = json!({
            "preset": "low_trust_review",
            "disposition": "quarantined",
            "sourceIssueId": task,
            "sourceRunId": null,
            "sourceAgentId": to.agent,
        });
        let key = said.key();
        let comment = NewComment {
            company,
            issue: task,
            agent: None,
            user: Some(person.as_deref().unwrap_or(&guest)),
            run: None,
            body: &said.text,
            client_request_id: Some(&key),
            source_trust: person.is_none().then_some(&mark),
            on_behalf_of: None,
            files: &[],
            program: None,
        };
        let comment = Self::create_comment_on(&mut tx, &comment).await?;
        sqlx::query(
            "INSERT INTO chat_message_links (id, company_id, endpoint_id, conversation_id, \
               delivery_id, comment_id, provider_message_id, direction, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, 'inbound', ?)",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(endpoint.to_string())
        .bind(conversation.to_string())
        .bind(delivery.to_string())
        .bind(comment.to_string())
        .bind(said.ts.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE chat_deliveries SET conversation_id = ? WHERE id = ?")
            .bind(conversation.to_string())
            .bind(delivery.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE chat_conversations SET state = 'active', last_activity_at = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(conversation.to_string())
        .execute(&mut *tx)
        .await?;
        heard(&mut tx, &to, &stamp).await?;
        if person.is_none() && to.speaks {
            tell_guest(&mut tx, &to, (conversation, task), &stamp).await?;
        }
        tx.commit().await?;
        Ok(Taken::In(TakenIn {
            delivery,
            conversation,
            task,
            comment,
            person,
            taken_up_from,
        }))
    }

    /// Begins a chat with a task of its own.
    pub async fn begin_chat(&self, new: &NewChat<'_>) -> StoreResult<(Uuid, Uuid)> {
        let mut tx = self.begin_tree_write(new.company).await?;
        let begun = begin_chat_on(&mut tx, new).await?;
        tx.commit().await?;
        Ok(begun)
    }

    /// The messages for which an agent is to be woken now, the oldest first.
    pub async fn messages_to_wake_for(&self, most: i64) -> StoreResult<Vec<ToWakeFor>> {
        let sql = format!(
            "SELECT d.id, d.company_id, d.person_id, c.issue_id, e.assigned_agent_id, \
               l.comment_id, \
               CASE WHEN {MAY_ASK} THEN 1 ELSE 0 END AS may \
             FROM chat_deliveries d \
             JOIN chat_endpoints e ON e.id = d.endpoint_id \
             JOIN chat_conversations c ON c.id = d.conversation_id \
             JOIN issues i ON i.id = c.issue_id \
             JOIN chat_message_links l ON l.delivery_id = d.id AND l.direction = 'inbound' \
             JOIN issue_comments k ON k.id = l.comment_id \
             WHERE d.state = 'processing' AND d.person_id IS NOT NULL \
               AND (d.next_attempt_at IS NULL OR d.next_attempt_at <= ?) \
             ORDER BY d.received_at, d.id LIMIT ?"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(fmt_time(now()))
            .bind(most)
            .fetch_all(self.pool())
            .await?;
        let found = |row: &sqlx::any::AnyRow| -> StoreResult<ToWakeFor> {
            let id = |column: &str| parse_uuid(column, &text(row, column)?);
            Ok(ToWakeFor {
                delivery: id("id")?,
                company: id("company_id")?,
                agent: id("assigned_agent_id")?,
                task: id("issue_id")?,
                comment: id("comment_id")?,
                person: text(row, "person_id")?,
                may: int(row, "may")? == 1,
            })
        };
        rows.iter().map(found).collect()
    }

    /// Has the run hear a message that waits for another one of the same
    /// person in that chat. It is told all that was said until it begins.
    pub async fn joins_waiting_run(&self, message: &ToWakeFor) -> StoreResult<bool> {
        const WAITING: &str = "SELECT r.id FROM chat_deliveries o \
             JOIN heartbeat_runs r ON r.id = o.run_id \
             WHERE o.conversation_id = chat_deliveries.conversation_id \
               AND o.person_id = chat_deliveries.person_id AND o.answered_at IS NULL \
               AND r.status = 'queued' AND r.agent_id = ? AND r.issue_id = ?";
        let sql = format!(
            "UPDATE chat_deliveries SET state = 'processed', redacted_error = NULL, \
               run_id = ({WAITING} ORDER BY r.created_at, r.id LIMIT 1), \
               next_attempt_at = NULL, processed_at = ?, updated_at = ? \
             WHERE id = ? AND state = 'processing' AND EXISTS ({WAITING})"
        );
        let (agent, task) = (message.agent.to_string(), message.task.to_string());
        let stamp = fmt_time(now());
        let set = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(agent.clone())
            .bind(task.clone())
            .bind(stamp.clone())
            .bind(stamp)
            .bind(message.delivery.to_string())
            .bind(agent)
            .bind(task)
            .execute(self.pool())
            .await?;
        Ok(set.rows_affected() > 0)
    }

    /// The agent works on a message in that run, or does not, which `why` says.
    pub async fn message_dealt_with(
        &self,
        delivery: Uuid,
        done: Result<Uuid, &str>,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE chat_deliveries SET state = 'processed', run_id = ?, redacted_error = ?, \
               next_attempt_at = NULL, processed_at = ?, updated_at = ? \
             WHERE id = ? AND state = 'processing'",
        )
        .bind(done.ok().map(|run| run.to_string()))
        .bind(done.err().map(str::to_owned))
        .bind(stamp.clone())
        .bind(stamp)
        .bind(delivery.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The agent could not be woken for a message. It is tried again for a while.
    pub async fn message_not_dealt_with(&self, delivery: Uuid) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let tries: Option<i64> = sqlx::query_scalar(
            "UPDATE chat_deliveries SET attempts = attempts + 1 \
             WHERE id = ? AND state = 'processing' RETURNING attempts",
        )
        .bind(delivery.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(tries) = tries else {
            return Ok(());
        };
        let is_over = tries >= MOST_TRIES;
        let wait = Duration::seconds(1 << tries.clamp(1, 8));
        sqlx::query(
            "UPDATE chat_deliveries SET state = ?, next_attempt_at = ?, redacted_error = ?, \
               updated_at = ? WHERE id = ?",
        )
        .bind(if is_over { "failed" } else { "processing" })
        .bind((!is_over).then(|| fmt_time(now() + wait)))
        .bind("The message is saved. Its agent could not be woken.")
        .bind(fmt_time(now()))
        .bind(delivery.to_string())
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
    }

    /// The runs that are over and that a chat waits for. One that is tried
    /// again is not over. For one that did not work, the next one of its chat
    /// tells, if there is one.
    pub async fn runs_to_tell(&self, most: i64) -> StoreResult<Vec<ToTell>> {
        let rows = sqlx::query(
            "WITH RECURSIVE line(first, id) AS ( \
               SELECT DISTINCT run_id, run_id FROM chat_deliveries \
                 WHERE run_id IS NOT NULL AND answered_at IS NULL \
               UNION SELECT line.first, r.id FROM line \
                 JOIN heartbeat_runs r ON r.retry_of_run_id = line.id), \
             waits AS (SELECT DISTINCT run_id, conversation_id FROM chat_deliveries \
               WHERE run_id IS NOT NULL AND answered_at IS NULL AND conversation_id IS NOT NULL), \
             ends AS (SELECT waits.run_id, waits.conversation_id, \
               (SELECT r.id FROM line JOIN heartbeat_runs r ON r.id = line.id \
                 WHERE line.first = waits.run_id \
                   AND COALESCE(r.error_code, '') <> 'superseded_by_run' \
                 ORDER BY r.created_at DESC, r.id DESC LIMIT 1) AS last_id FROM waits) \
             SELECT w.run_id, w.conversation_id, c.company_id, c.endpoint_id, c.issue_id, a.name, \
               z.status AS ended, \
               (SELECT n.id FROM chat_deliveries o JOIN heartbeat_runs n ON n.id = o.run_id \
                 WHERE o.conversation_id = w.conversation_id AND o.answered_at IS NULL \
                   AND n.created_at > f.created_at \
                 ORDER BY n.created_at DESC, n.id DESC LIMIT 1) AS next_id, \
               (SELECT k.id FROM issue_comments k WHERE k.issue_id = c.issue_id \
                 AND k.author_agent_id = f.agent_id AND k.deleted_at IS NULL \
                 AND k.source_trust IS NULL AND COALESCE(k.origin, '') <> 'fast_response' \
                 AND k.body NOT LIKE '## Workspace Ready%' \
                 AND NOT EXISTS (SELECT 1 FROM case_handoffs h WHERE h.comment_id = k.id) \
                 AND k.created_by_run_id IN (SELECT id FROM line WHERE first = w.run_id) \
                 ORDER BY k.created_at DESC, k.id DESC LIMIT 1) AS comment_id, \
               EXISTS (SELECT 1 FROM issue_thread_interactions q \
                 WHERE q.company_id = c.company_id AND q.issue_id = c.issue_id \
                 AND q.status = 'pending' \
                 AND q.source_run_id IN (SELECT id FROM line WHERE first = w.run_id)) AS asks, \
               CASE WHEN e.status NOT IN ('draft', 'revoked', 'archived') \
                 AND e.publication_mode = 'automatic' \
                 AND e.assigned_agent_id = f.agent_id AND c.state IN ('active', 'waiting') \
                 AND f.issue_id = c.issue_id AND COALESCE(z.finished_at, z.updated_at) > ? \
               THEN 1 ELSE 0 END AS is_open \
             FROM ends w JOIN heartbeat_runs f ON f.id = w.run_id \
             JOIN heartbeat_runs z ON z.id = COALESCE(w.last_id, w.run_id) \
             JOIN agents a ON a.id = f.agent_id \
             JOIN chat_conversations c ON c.id = w.conversation_id \
             JOIN chat_endpoints e ON e.id = c.endpoint_id \
             WHERE NOT EXISTS (SELECT 1 FROM line JOIN heartbeat_runs r ON r.id = line.id \
               WHERE line.first = w.run_id \
                 AND r.status IN ('queued', 'running', 'scheduled_retry')) \
             ORDER BY f.created_at, w.conversation_id LIMIT ?",
        )
        .bind(fmt_time(now() - NEWS))
        .bind(most)
        .fetch_all(self.pool())
        .await?;
        let mut found = Vec::with_capacity(rows.len());
        for row in &rows {
            let id = |column: &str| parse_uuid(column, &text(row, column)?);
            let has_worked = opt_text(row, "ended")?.as_deref() == Some("succeeded");
            let asks = int(row, "asks")? != 0;
            if let Some(next) = opt_text(row, "next_id")?.filter(|_| !has_worked && !asks) {
                sqlx::query(
                    "UPDATE chat_deliveries SET run_id = ? \
                     WHERE run_id = ? AND conversation_id = ? AND answered_at IS NULL",
                )
                .bind(next)
                .bind(text(row, "run_id")?)
                .bind(text(row, "conversation_id")?)
                .execute(self.pool())
                .await?;
                continue;
            }
            let comment = match opt_text(row, "comment_id")? {
                Some(comment) => {
                    let body: String =
                        sqlx::query_scalar("SELECT body FROM issue_comments WHERE id = ?")
                            .bind(comment.clone())
                            .fetch_one(self.pool())
                            .await?;
                    Some((parse_uuid("comment_id", &comment)?, body))
                }
                None => None,
            };
            found.push(ToTell {
                run: id("run_id")?,
                conversation: id("conversation_id")?,
                company: id("company_id")?,
                endpoint: id("endpoint_id")?,
                task: id("issue_id")?,
                agent_name: text(row, "name")?,
                has_worked,
                asks,
                comment,
                is_open: int(row, "is_open")? == 1,
            });
        }
        Ok(found)
    }

    /// Has a chat told what came of a run, once. `words` is none when there is
    /// nothing to say.
    pub async fn tell_chat(&self, of: &ToTell, words: Option<&str>) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let stamp = fmt_time(now());
        let set = sqlx::query(
            "UPDATE chat_deliveries SET answered_at = ?, updated_at = ? \
             WHERE run_id = ? AND conversation_id = ? AND answered_at IS NULL",
        )
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(of.run.to_string())
        .bind(of.conversation.to_string())
        .execute(&mut *tx)
        .await?;
        if let Some(words) = words.filter(|_| set.rows_affected() > 0) {
            let chat = (of.company, of.endpoint, of.conversation, of.task);
            let comment = of.comment.as_ref().map(|(id, _)| *id);
            let key = format!("run:{}:ended:{}", of.run, of.conversation);
            write_on(&mut tx, chat, comment, &key, words, &stamp).await?;
        }
        Ok(tx.commit().await?)
    }

    /// What was said in chats for which a run was woken, or the one before it
    /// that is tried again. The oldest comes first.
    pub async fn said_for_run(&self, run: Uuid) -> StoreResult<Vec<Uuid>> {
        let found: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE line(id, before) AS ( \
               SELECT id, retry_of_run_id FROM heartbeat_runs WHERE id = ? \
               UNION SELECT r.id, r.retry_of_run_id FROM line \
                 JOIN heartbeat_runs r ON r.id = line.before) \
             SELECT k.id FROM chat_deliveries d \
             JOIN chat_message_links l ON l.delivery_id = d.id AND l.direction = 'inbound' \
             JOIN issue_comments k ON k.id = l.comment_id AND k.deleted_at IS NULL \
             WHERE d.run_id IS NOT NULL AND d.answered_at IS NULL \
               AND d.run_id IN (SELECT id FROM line) \
             ORDER BY k.created_at, k.id",
        )
        .bind(run.to_string())
        .fetch_all(self.pool())
        .await?;
        found.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// The chat in Slack that a task is about, while it goes on.
    pub async fn slack_chat_of(&self, task: Uuid) -> StoreResult<Option<ChatOfTask>> {
        let row = sqlx::query(
            "SELECT c.is_direct_message, e.communication_instructions FROM chat_conversations c \
             JOIN chat_endpoints e ON e.id = c.endpoint_id \
             WHERE c.issue_id = ? AND c.state IN ('active', 'waiting') AND e.provider = 'slack' \
               AND e.status IN ('active', 'verifying') AND e.bot_token_secret_id IS NOT NULL \
             ORDER BY c.created_at DESC LIMIT 1",
        )
        .bind(task.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(ChatOfTask {
            is_direct: int(&row, "is_direct_message")? != 0,
            wishes: text(&row, "communication_instructions")?,
        }))
    }
}

async fn open_endpoint(
    conn: &mut AnyConnection,
    company: Uuid,
    id: Uuid,
) -> StoreResult<Option<Endpoint>> {
    let row = sqlx::query(
        "SELECT assigned_agent_id, sponsor_user_id, provider_account_id, allow_direct_messages, \
           allow_unlinked_people, require_at_mention, \
           CASE WHEN bot_token_secret_id IS NOT NULL AND publication_mode = 'automatic' \
             THEN 1 ELSE 0 END AS speaks \
         FROM chat_endpoints WHERE id = ? AND company_id = ? AND provider = 'slack' \
           AND status IN ('active', 'verifying')",
    )
    .bind(id.to_string())
    .bind(company.to_string())
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let is = |column: &str| -> StoreResult<bool> { Ok(int(&row, column)? != 0) };
    Ok(Some(Endpoint {
        id,
        company,
        agent: parse_uuid("assigned_agent_id", &text(&row, "assigned_agent_id")?)?,
        sponsor: opt_text(&row, "sponsor_user_id")?.filter(|person| identity_stampable(person)),
        account: opt_text(&row, "provider_account_id")?,
        takes_direct: is("allow_direct_messages")?,
        takes_guests: is("allow_unlinked_people")?,
        wants_mention: is("require_at_mention")?,
        speaks: is("speaks")?,
    }))
}

/// The last chat in a thread.
enum Latest {
    /// It goes on, about this task.
    Open(Uuid, Uuid),
    /// There were as many before, and none goes on.
    Over(i64),
}

/// Where a message belongs, or why it does not count there.
async fn place_of(
    conn: &mut AnyConnection,
    to: &Endpoint,
    said: &SlackMessage,
) -> StoreResult<Result<Latest, &'static str>> {
    if said.is_direct() {
        if !to.takes_direct {
            return Ok(Err("Destination is not enabled in Paperclip"));
        }
    } else {
        let stamp = fmt_time(now());
        // A channel is on once the bot is asked there, as in TS, and stays off
        // when somebody turned it off.
        if said.names_bot {
            sqlx::query(
                "INSERT INTO chat_endpoint_resources (id, company_id, endpoint_id, type, \
                   provider_resource_id, label, availability, enabled, created_at, updated_at) \
                 VALUES (?, ?, ?, 'channel', ?, ?, 'available', 1, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(new_id().to_string())
            .bind(to.company.to_string())
            .bind(to.id.to_string())
            .bind(said.channel.clone())
            .bind(said.channel.clone())
            .bind(stamp.clone())
            .bind(stamp)
            .execute(&mut *conn)
            .await?;
        }
        let is_on: Option<i64> = sqlx::query_scalar(
            "SELECT CASE WHEN enabled = 1 AND availability = 'available' THEN 1 ELSE 0 END \
             FROM chat_endpoint_resources \
             WHERE endpoint_id = ? AND type = 'channel' AND provider_resource_id = ?",
        )
        .bind(to.id.to_string())
        .bind(said.channel.clone())
        .fetch_optional(&mut *conn)
        .await?;
        if is_on != Some(1) {
            return Ok(Err("Destination is not enabled in Paperclip"));
        }
    }
    let is_first = said.thread == said.ts;
    if to.wants_mention && is_first && !said.is_direct() && !said.names_bot {
        return Ok(Err("Message did not @mention the bot"));
    }
    let row = sqlx::query(
        "SELECT id, issue_id, state, session_generation FROM chat_conversations \
         WHERE endpoint_id = ? AND external_conversation_id = ? AND external_thread_id = ? \
         ORDER BY session_generation DESC LIMIT 1",
    )
    .bind(to.id.to_string())
    .bind(said.channel.clone())
    .bind(said.thread.clone())
    .fetch_optional(conn)
    .await?;
    let latest = match row {
        None => Latest::Over(0),
        Some(row) if matches!(text(&row, "state")?.as_str(), "active" | "waiting") => {
            let (id, task) = (text(&row, "id")?, text(&row, "issue_id")?);
            Latest::Open(parse_uuid("id", &id)?, parse_uuid("issue_id", &task)?)
        }
        Some(row) => Latest::Over(int(&row, "session_generation")?),
    };
    let is_addressed = said.is_direct() || said.names_bot;
    if !is_addressed && matches!(latest, Latest::Over(_)) {
        return Ok(Err(
            "Message did not address the agent or an active task thread",
        ));
    }
    Ok(Ok(latest))
}

/// Who wrote a message: how Slack knows them, and which person that is, none
/// for a guest. Or why they may not write.
async fn who_wrote(
    conn: &mut AnyConnection,
    to: &Endpoint,
    said: &SlackMessage,
) -> StoreResult<(Uuid, Result<Option<String>, &'static str>)> {
    let stamp = fmt_time(now());
    let writer: String = sqlx::query_scalar(
        "INSERT INTO chat_external_principals (id, company_id, provider, provider_account_id, \
           external_id, kind, is_bot, last_seen_at, created_at, updated_at) \
         VALUES (?, ?, 'slack', ?, ?, 'user', 0, ?, ?, ?) \
         ON CONFLICT (company_id, provider, provider_account_id, external_id) \
         DO UPDATE SET last_seen_at = excluded.last_seen_at, updated_at = excluded.updated_at \
         RETURNING id",
    )
    .bind(new_id().to_string())
    .bind(to.company.to_string())
    .bind(to.account.clone().unwrap_or_else(|| "unknown".to_owned()))
    .bind(said.writer.clone())
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(stamp)
    .fetch_one(&mut *conn)
    .await?;
    let sql = format!(
        "SELECT l.paperclip_user_id, (SELECT COUNT(*) FROM company_memberships m \
           WHERE m.company_id = l.company_id AND m.principal_id = l.paperclip_user_id \
             AND {TAKES_PART}) AS may \
         FROM chat_identity_links l \
         WHERE l.endpoint_id = ? AND l.principal_id = ? AND l.status = 'linked'"
    );
    let link = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(to.id.to_string())
        .bind(writer.clone())
        .fetch_optional(&mut *conn)
        .await?;
    let person = if let Some(link) = link {
        match opt_text(&link, "paperclip_user_id")? {
            Some(person) if int(&link, "may")? > 0 => Ok(Some(person)),
            _ => Err("Linked Paperclip account is not currently permitted"),
        }
    } else if !to.takes_guests {
        Err("External identity must be linked to a Paperclip account")
    } else if !vouches(conn, to).await? {
        Err("Endpoint sponsor can no longer authorize external guests")
    } else {
        Ok(None)
    };
    Ok((parse_uuid("id", &writer)?, person))
}

/// Whether who made the connection still answers for its guests. Without a
/// name it was the local operator.
async fn vouches(conn: &mut AnyConnection, to: &Endpoint) -> StoreResult<bool> {
    let Some(sponsor) = &to.sponsor else {
        return Ok(true);
    };
    let sql = format!(
        "SELECT COUNT(*) FROM company_memberships m \
         WHERE m.company_id = ? AND m.principal_id = ? AND {TAKES_PART}"
    );
    let there: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(to.company.to_string())
        .bind(sponsor.clone())
        .fetch_one(conn)
        .await?;
    Ok(there > 0)
}

/// Notes that there was a message, without what it said.
async fn leave_out(
    mut tx: sqlx::Transaction<'_, sqlx::Any>,
    to: &Endpoint,
    said: &SlackMessage,
    why: &'static str,
) -> StoreResult<Taken> {
    let stamp = fmt_time(now());
    sqlx::query(
        "INSERT INTO chat_deliveries (id, company_id, endpoint_id, provider_event_id, \
           deduplication_key, event_kind, normalized_event, state, redacted_error, received_at, \
           processed_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'message', ?, 'filtered', ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(to.company.to_string())
    .bind(to.id.to_string())
    .bind(said.key())
    .bind(said.key())
    .bind(said.event(false).to_string())
    .bind(why)
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(stamp.clone())
    .execute(&mut *tx)
    .await?;
    heard(&mut tx, to, &stamp).await?;
    tx.commit().await?;
    Ok(Taken::LeftOut(why))
}

async fn heard(conn: &mut AnyConnection, to: &Endpoint, stamp: &str) -> StoreResult<()> {
    sqlx::query("UPDATE chat_endpoints SET last_event_at = ? WHERE id = ?")
        .bind(stamp.to_owned())
        .bind(to.id.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

async fn begin_chat_on(conn: &mut AnyConnection, new: &NewChat<'_>) -> StoreResult<(Uuid, Uuid)> {
    let task = new_id();
    let issue = NewIssue {
        project_id: None,
        goal_id: None,
        parent_id: None,
        title: new.title.to_owned(),
        description: Some(format!("Started from {}: {}", new.provider, new.channel)),
        priority: IssuePriority::Medium,
        assignee_agent_id: Some(new.agent),
        assignee_user_id: None,
        blocked_by_issue_ids: vec![],
    };
    let person = new.person.filter(|person| identity_stampable(person));
    let person = person.map(str::to_owned);
    let creator = IssueCreator {
        is_operator: person.is_none(),
        responsible_user_id: person.clone(),
        user_id: person,
        ..IssueCreator::default()
    };
    Store::create_issue_in_tx(&mut *conn, new.company, task, &issue, &creator, None).await?;
    // Nobody but its chat begins work on it by itself.
    sqlx::query("UPDATE issues SET origin_kind = 'chat_channel', origin_id = ? WHERE id = ?")
        .bind(format!(
            "{}:{}:{}:{}",
            new.endpoint, new.channel, new.thread, new.generation
        ))
        .bind(task.to_string())
        .execute(&mut *conn)
        .await?;
    let id = new_id();
    let stamp = fmt_time(now());
    sqlx::query(
        "INSERT INTO chat_conversations (id, company_id, endpoint_id, issue_id, \
           external_conversation_id, external_thread_id, session_generation, external_label, \
           provider_url, is_direct_message, last_activity_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(new.company.to_string())
    .bind(new.endpoint.to_string())
    .bind(task.to_string())
    .bind(new.channel.to_owned())
    .bind(new.thread.to_owned())
    .bind(new.generation)
    .bind(new.channel.to_owned())
    .bind(new.url.map(str::to_owned))
    .bind(i64::from(new.is_direct))
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(stamp)
    .execute(conn)
    .await?;
    Ok((id, task))
}

/// Opens a closed task again. Returns what it was.
async fn take_up_on(
    conn: &mut AnyConnection,
    company: Uuid,
    task: Uuid,
) -> StoreResult<Option<IssueStatus>> {
    let from = Store::get_issue_on(&mut *conn, task).await?.status;
    if !from.is_terminal() {
        return Ok(None);
    }
    sqlx::query(
        "UPDATE issues SET status = 'todo', completed_at = NULL, cancelled_at = NULL, \
         updated_at = ? WHERE company_id = ? AND id = ?",
    )
    .bind(fmt_time(now()))
    .bind(company.to_string())
    .bind(task.to_string())
    .execute(conn)
    .await?;
    Ok(Some(from))
}

/// Tells a chat once that its agent does not work for guests.
async fn tell_guest(
    conn: &mut AnyConnection,
    to: &Endpoint,
    (conversation, task): (Uuid, Uuid),
    stamp: &str,
) -> StoreResult<()> {
    let name: String = sqlx::query_scalar("SELECT name FROM agents WHERE id = ?")
        .bind(to.agent.to_string())
        .fetch_one(&mut *conn)
        .await?;
    let words = format!(
        "{name} got the message, but starts work only for people whose Slack account is linked \
         to Paperclip. Ask a Paperclip admin for a private identity link, then write again."
    );
    let chat = (to.company, to.id, conversation, task);
    let key = format!("guest:{conversation}");
    write_on(conn, chat, None, &key, &words, stamp).await
}

/// Keeps a message for a chat, unless there is one with that key.
async fn write_on(
    conn: &mut AnyConnection,
    (company, endpoint, conversation, task): (Uuid, Uuid, Uuid, Uuid),
    comment: Option<Uuid>,
    key: &str,
    words: &str,
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO chat_publications (id, company_id, endpoint_id, conversation_id, issue_id, \
           comment_id, idempotency_key, payload, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(endpoint.to_string())
    .bind(conversation.to_string())
    .bind(task.to_string())
    .bind(comment.map(|id| id.to_string()))
    .bind(key.to_owned())
    .bind(json!({ "text": words }).to_string())
    .bind(stamp.to_owned())
    .bind(stamp.to_owned())
    .execute(conn)
    .await?;
    Ok(())
}
