//! The chat of a person with an agent (P107, plan
//! `docs/plans/parity/p107-chats.md`): opening it, and what an agent at work on
//! a task writes there (TS `services/agent-chat-messages.ts`).

use std::collections::BTreeSet;

use paperclip_domain::{Issue, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::resource_visibility::{ReadScope, readable_issue_ids_on};
use super::tree_control::active_pause;
use super::{
    NewComment, Store, StoreError, StoreResult, fmt_time, int, kept_with_comment, new_id, opt_text,
    parse_uuid, text,
};

/// A chat to be made. Only its person and its agent read it.
pub(super) struct NewChat<'a> {
    pub company: Uuid,
    pub agent: Uuid,
    pub agent_name: &'a str,
    pub person: &'a str,
    /// The agent opens it, and not the person.
    pub is_by_agent: bool,
    pub description: Option<&'a str>,
    pub origin: &'a str,
}

/// Chats have no number, as they are no work.
pub(super) async fn insert_chat_on(
    conn: &mut AnyConnection,
    new: &NewChat<'_>,
) -> Result<Uuid, sqlx::Error> {
    let (id, stamp) = (new_id(), fmt_time(now()));
    let agent = new.agent.to_string();
    let by_agent = new.is_by_agent.then(|| agent.clone());
    let by_person = (!new.is_by_agent).then(|| new.person.to_owned());
    sqlx::query(
        "INSERT INTO issues \
         (id, company_id, title, description, status, scope, visibility, origin_kind, \
          assignee_agent_id, created_by_user_id, created_by_agent_id, conversation_agent_id, \
          conversation_user_id, conversation_state, conversation_session_generation, \
          created_at, updated_at, privacy_root_issue_id, responsible_user_id) \
         VALUES (?, ?, ?, ?, 'in_review', 'chat', 'private', ?, ?, ?, ?, ?, ?, 'waiting', 0, \
                 ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(new.company.to_string())
    .bind(format!("Chat with {}", new.agent_name))
    .bind(new.description.map(str::to_owned))
    .bind(new.origin.to_owned())
    .bind(agent.clone())
    .bind(by_person)
    .bind(by_agent)
    .bind(agent)
    .bind(new.person.to_owned())
    .bind(stamp.clone())
    .bind(stamp)
    .bind(id.to_string())
    .bind(new.person.to_owned())
    .execute(conn)
    .await?;
    Ok(id)
}

/// The task that a run is at work on, for what it wants to tell its person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Teller {
    pub task: Uuid,
    /// For whom the run works.
    pub person: Option<String>,
    /// The run goes on, and the task is open and still its own.
    pub holds: bool,
    /// It is a chat itself.
    pub is_chat: bool,
    /// It is work, and neither a trial of a skill nor a plan.
    pub is_ordinary: bool,
}

async fn teller_on(
    conn: &mut AnyConnection,
    company: Uuid,
    agent: Uuid,
    run: Uuid,
) -> StoreResult<Option<Teller>> {
    let row = sqlx::query(
        "SELECT i.id, r.responsible_user_id AS person, \
                CASE WHEN r.status = 'running' AND i.assignee_agent_id = r.agent_id \
                  AND i.execution_run_id = r.id \
                  AND COALESCE(i.checkout_run_id, r.id) = r.id \
                  AND i.status NOT IN ('done', 'cancelled') THEN 1 ELSE 0 END AS holds, \
                CASE WHEN i.conversation_agent_id IS NOT NULL THEN 1 ELSE 0 END AS is_chat, \
                CASE WHEN COALESCE(i.work_mode, 'standard') = 'standard' \
                  AND i.harness_kind IS NULL THEN 1 ELSE 0 END AS is_ordinary \
         FROM heartbeat_runs r JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
         WHERE r.id = ? AND r.company_id = ? AND r.agent_id = ?",
    )
    .bind(run.to_string())
    .bind(company.to_string())
    .bind(agent.to_string())
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        Ok(Teller {
            task: parse_uuid("id", &text(&row, "id")?)?,
            person: opt_text(&row, "person")?,
            holds: int(&row, "holds")? != 0,
            is_chat: int(&row, "is_chat")? != 0,
            is_ordinary: int(&row, "is_ordinary")? != 0,
        })
    })
    .transpose()
}

/// What an agent writes to the person it works for.
#[derive(Debug, Clone, Copy)]
pub struct ChatMessage<'a> {
    pub company: Uuid,
    pub agent: Uuid,
    pub agent_name: &'a str,
    pub run: Uuid,
    pub teller: &'a Teller,
    /// Whose chat it is.
    pub person: &'a str,
    pub text: &'a str,
    /// The same for each time this one message is sent.
    pub key: &'a str,
    /// How much the run may do outside its task.
    pub most: i64,
    /// Where it comes from, with a `contentHash`.
    pub metadata: &'a Value,
}

/// What became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// The comment, and the chat in which it is.
    Now(Uuid, Uuid),
    /// It was there already.
    Before(Uuid, Uuid),
    /// The task is not that of the run any more.
    NotItsTask,
    /// Not everybody may read the task it comes from.
    Restricted,
    Paused,
    /// The run did so much outside its task already.
    TooMany(i64),
}

async fn chat_on(
    conn: &mut AnyConnection,
    company: Uuid,
    agent: Uuid,
    person: &str,
) -> StoreResult<Option<Uuid>> {
    let there: Option<String> = sqlx::query_scalar(
        "SELECT id FROM issues WHERE company_id = ? AND conversation_agent_id = ? \
         AND conversation_user_id = ?",
    )
    .bind(company.to_string())
    .bind(agent.to_string())
    .bind(person.to_owned())
    .fetch_optional(conn)
    .await?;
    there.map(|id| parse_uuid("id", &id)).transpose()
}

fn hash_of(metadata: &Value) -> &Value {
    &metadata["chatMessage"]["contentHash"]
}

impl Store {
    /// The chat of this person with this agent, which is made when there is none.
    /// In `by` an agent does so.
    async fn chat_to_write_on(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        (agent, agent_name): (Uuid, &str),
        person: &str,
        by: Option<Uuid>,
    ) -> StoreResult<Uuid> {
        if let Some(chat) = chat_on(conn, company, agent, person).await? {
            return Ok(chat);
        }
        let new = NewChat {
            company,
            agent,
            agent_name,
            person,
            is_by_agent: by.is_some(),
            description: None,
            origin: "manual",
        };
        let id = insert_chat_on(conn, &new).await?;
        let agent_id = agent.to_string();
        let (kind, who) = match by {
            Some(_) => ("agent", agent_id.as_str()),
            None => ("user", person),
        };
        let mut details = json!({ "agentId": agent });
        if by.is_some() {
            details["conversationUserId"] = json!(person);
        }
        self.log_activity_on(
            conn,
            company,
            kind,
            who,
            "issue.conversation_opened",
            "issue",
            &id.to_string(),
            by.map(|_| agent),
            by,
            &details,
        )
        .await?;
        Ok(id)
    }

    /// The chat of this person with this agent, which they open when there is
    /// none.
    pub async fn open_chat(
        &self,
        company: Uuid,
        agent: (Uuid, &str),
        person: &str,
    ) -> StoreResult<Issue> {
        let mut tx = self.begin_write().await?;
        let id = self
            .chat_to_write_on(&mut tx, company, agent, person, None)
            .await?;
        let chat = Self::get_issue_on(&mut *tx, id).await?;
        tx.commit().await?;
        Ok(chat)
    }

    /// What a run is at work on. None without a task.
    pub async fn chat_teller(
        &self,
        company: Uuid,
        agent: Uuid,
        run: Uuid,
    ) -> StoreResult<Option<Teller>> {
        let mut conn = self.pool().acquire().await?;
        teller_on(&mut conn, company, agent, run).await
    }

    /// Save it, once, while the task is still that of the run.
    pub async fn send_to_person(&self, new: &ChatMessage<'_>) -> StoreResult<Sent> {
        let mut tx = self.begin_write().await?;
        let teller = teller_on(&mut tx, new.company, new.agent, new.run).await?;
        if !new.teller.holds || teller.as_ref() != Some(new.teller) {
            return Ok(Sent::NotItsTask);
        }
        let task = BTreeSet::from([new.teller.task]);
        let everybody = ReadScope::User(String::new());
        let open = readable_issue_ids_on(&mut tx, new.company, &everybody, &task).await?;
        if open.is_empty() {
            return Ok(Sent::Restricted);
        }
        let pause = active_pause(&mut tx, new.company, new.teller.task).await?;
        if pause.is_some() {
            return Ok(Sent::Paused);
        }
        if let Some(chat) = chat_on(&mut tx, new.company, new.agent, new.person).await? {
            let before = sqlx::query(
                "SELECT id, metadata FROM issue_comments \
                 WHERE issue_id = ? AND author_agent_id = ? AND client_request_id = ?",
            )
            .bind(chat.to_string())
            .bind(new.agent.to_string())
            .bind(new.key.to_owned())
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(before) = before {
                if hash_of(&kept_with_comment(&before, "metadata")?) != hash_of(new.metadata) {
                    return Err(StoreError::Conflict(
                        "Chat message retry key was already used with different content".to_owned(),
                    ));
                }
                return Ok(Sent::Before(parse_uuid("id", &text(&before, "id")?)?, chat));
            }
        }
        // Counted in the same write, or many at once would all be the last one.
        let reach = Self::reach_on(&mut tx, new.company, new.agent, Some(new.run)).await?;
        if reach.changes >= new.most {
            return Ok(Sent::TooMany(reach.changes));
        }
        let agent = (new.agent, new.agent_name);
        let chat = self
            .chat_to_write_on(&mut tx, new.company, agent, new.person, Some(new.run))
            .await?;
        let comment = NewComment {
            company: new.company,
            issue: chat,
            agent: Some(new.agent),
            run: Some(new.run),
            body: new.text,
            client_request_id: Some(new.key),
            on_behalf_of: new.teller.person.as_deref(),
            ..NewComment::default()
        };
        let id = Self::create_comment_on(&mut tx, &comment).await?;
        sqlx::query("UPDATE issue_comments SET metadata = ? WHERE id = ?")
            .bind(new.metadata.to_string())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        // The list of chats begins with those where something was said last.
        sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(chat.to_string())
            .execute(&mut *tx)
            .await?;
        self.log_activity_on(
            &mut tx,
            new.company,
            "agent",
            &new.agent.to_string(),
            "issue.comment_added",
            "issue",
            &chat.to_string(),
            Some(new.agent),
            Some(new.run),
            &json!({
                "commentId": id,
                "conversationAgentId": new.agent,
                "conversationUserId": new.person,
                "sourceTaskId": new.teller.task,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(Sent::Now(id, chat))
    }
}
