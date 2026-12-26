//! With whose rights a run reads Slack (P121, plan
//! `docs/plans/parity/p121-slack-reading.md`; TS
//! `chat-channels/slack/task-authority.ts`).

use std::collections::BTreeSet;

use paperclip_domain::now;
use uuid::Uuid;

use super::{ChatEndpointRow, Store, StoreResult, fmt_time, int, opt_text, parse_uuid, text};

/// The run of an agent on a task.
#[derive(Debug, Clone, Copy)]
pub struct RunOnTask {
    pub company: Uuid,
    pub run: Uuid,
    pub agent: Uuid,
    pub task: Uuid,
}

/// The connection that a run uses, and for whom.
#[derive(Debug, Clone)]
pub struct SlackRights {
    pub endpoint: ChatEndpointRow,
    pub workspace: String,
    /// Whoever the run works for, as Slack knows them.
    pub account: String,
    /// The channel that the task is about, and whether it is a direct chat.
    pub chat: Option<(String, bool)>,
}

/// Why a run uses no Slack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoSlack {
    Refused(&'static str),
    /// It has to say which of these connections.
    Which(Vec<Uuid>),
}

/// A connection, and the account there of whoever a run works for.
type Origin = (Uuid, String);

impl Store {
    /// With whose rights a run uses Slack, or why it has none. Who asked in
    /// Slack counts for what they asked, else whoever the run works for.
    pub async fn slack_rights(
        &self,
        of: RunOnTask,
        wanted: Option<Uuid>,
    ) -> StoreResult<Result<SlackRights, NoSlack>> {
        let person: Option<Option<String>> = sqlx::query_scalar(
            "SELECT r.responsible_user_id FROM heartbeat_runs r \
             WHERE r.id = ? AND r.company_id = ? AND r.agent_id = ? AND r.issue_id = ? \
               AND r.status = 'running'",
        )
        .bind(of.run.to_string())
        .bind(of.company.to_string())
        .bind(of.agent.to_string())
        .bind(of.task.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(person) = person.flatten() else {
            return Ok(Err(NoSlack::Refused(
                "Slack tools need a run on a task that works for a person",
            )));
        };
        let member: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM company_memberships WHERE company_id = ? AND principal_type = 'user' \
               AND principal_id = ? AND status = 'active' \
               AND COALESCE(membership_role, '') <> 'viewer'",
        )
        .bind(of.company.to_string())
        .bind(person.clone())
        .fetch_optional(self.pool())
        .await?;
        if member.is_none() {
            return Ok(Err(NoSlack::Refused(
                "Whoever this run works for is not active in the company",
            )));
        }
        let origin = match self.asked_in_slack(of, &person).await? {
            Some(Err(why)) => return Ok(Err(why)),
            Some(Ok(origin)) => Ok(origin),
            None => self.slack_of_agent(of, &person, wanted).await?,
        };
        let (endpoint, account) = match origin {
            Ok(origin) => origin,
            Err(why) => return Ok(Err(why)),
        };
        if wanted.is_some_and(|wanted| wanted != endpoint) {
            return Ok(Err(NoSlack::Refused(
                "This task uses another Slack connection",
            )));
        }
        let endpoint = self.get_chat_endpoint(endpoint).await?;
        let is_open = matches!(endpoint.status.as_str(), "active" | "verifying");
        let workspace = endpoint.provider_account_id.clone();
        let is_theirs = endpoint.assigned_agent_id == of.agent && endpoint.provider == "slack";
        let (true, true, Some(workspace)) = (is_open, is_theirs, workspace) else {
            return Ok(Err(NoSlack::Refused(
                "The Slack connection of this agent is not active",
            )));
        };
        let chats = sqlx::query(
            "SELECT DISTINCT external_conversation_id, is_direct_message \
             FROM chat_conversations WHERE company_id = ? AND issue_id = ? AND endpoint_id = ?",
        )
        .bind(of.company.to_string())
        .bind(of.task.to_string())
        .bind(endpoint.id.to_string())
        .fetch_all(self.pool())
        .await?;
        let chat = match chats.as_slice() {
            [] => None,
            [chat] => Some((
                text(chat, "external_conversation_id")?,
                int(chat, "is_direct_message")? != 0,
            )),
            _ => {
                return Ok(Err(NoSlack::Refused(
                    "This task is about more than one place in Slack",
                )));
            }
        };
        Ok(Ok(SlackRights {
            endpoint,
            workspace,
            account,
            chat,
        }))
    }

    /// Where the messages came from that a run was woken for. None when it was
    /// woken for something else.
    async fn asked_in_slack(
        &self,
        of: RunOnTask,
        person: &str,
    ) -> StoreResult<Option<Result<Origin, NoSlack>>> {
        let rows = sqlx::query(
            "WITH RECURSIVE line(id, before) AS ( \
               SELECT id, retry_of_run_id FROM heartbeat_runs WHERE id = ? \
               UNION SELECT r.id, r.retry_of_run_id FROM line \
                 JOIN heartbeat_runs r ON r.id = line.before) \
             SELECT DISTINCT d.endpoint_id, d.person_id, p.external_id, \
               (SELECT COUNT(*) FROM chat_identity_links k \
                WHERE k.endpoint_id = d.endpoint_id AND k.principal_id = d.principal_id \
                  AND k.status = 'linked' AND k.paperclip_user_id = d.person_id) AS links \
             FROM chat_deliveries d \
             LEFT JOIN chat_external_principals p ON p.id = d.principal_id AND p.is_bot = 0 \
             WHERE d.run_id IS NOT NULL AND d.answered_at IS NULL \
               AND d.run_id IN (SELECT id FROM line)",
        )
        .bind(of.run.to_string())
        .fetch_all(self.pool())
        .await?;
        let mut origins = BTreeSet::new();
        for row in &rows {
            let account = opt_text(row, "external_id")?;
            let is_them = opt_text(row, "person_id")?.as_deref() == Some(person);
            let (true, true, Some(account)) = (is_them, int(row, "links")? > 0, account) else {
                return Ok(Some(Err(NoSlack::Refused(
                    "Who asked in Slack is not linked to whom this run works for",
                ))));
            };
            origins.insert((parse_uuid("id", &text(row, "endpoint_id")?)?, account));
        }
        let mut origins = origins.into_iter();
        Ok(match (origins.next(), origins.next()) {
            (None, _) => None,
            (Some(origin), None) => Some(Ok(origin)),
            _ => Some(Err(NoSlack::Refused(
                "This run was asked from more than one Slack account",
            ))),
        })
    }

    /// The connection of an agent, and the account there of whoever it works
    /// for.
    async fn slack_of_agent(
        &self,
        of: RunOnTask,
        person: &str,
        wanted: Option<Uuid>,
    ) -> StoreResult<Result<Origin, NoSlack>> {
        let found: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT e.id, p.external_id FROM chat_endpoints e \
             JOIN issues i ON i.id = ? AND i.company_id = e.company_id \
               AND i.assignee_agent_id = e.assigned_agent_id \
             LEFT JOIN chat_identity_links k ON k.endpoint_id = e.id AND k.status = 'linked' \
               AND k.paperclip_user_id = ? \
             LEFT JOIN chat_external_principals p ON p.id = k.principal_id \
               AND p.provider = 'slack' AND p.provider_account_id = e.provider_account_id \
               AND p.is_bot = 0 \
             WHERE e.company_id = ? AND e.assigned_agent_id = ? AND e.provider = 'slack' \
               AND e.status = 'active' AND e.bot_token_secret_id IS NOT NULL",
        )
        .bind(of.task.to_string())
        .bind(person.to_owned())
        .bind(of.company.to_string())
        .bind(of.agent.to_string())
        .fetch_all(self.pool())
        .await?;
        let wanted = wanted.map(|id| id.to_string());
        let found = found.into_iter();
        let found: Vec<_> = found
            .filter(|(id, _)| wanted.as_ref().is_none_or(|wanted| wanted == id))
            .collect();
        let places: BTreeSet<_> = found.iter().map(|(id, _)| id).collect();
        match places.len() {
            0 => {
                return Ok(Err(NoSlack::Refused(
                    "This agent has no active Slack connection for this task",
                )));
            }
            1 => {}
            _ => {
                let ids = places.into_iter().map(|id| parse_uuid("id", id));
                return Ok(Err(NoSlack::Which(ids.collect::<StoreResult<_>>()?)));
            }
        }
        let mut accounts = found
            .iter()
            .filter_map(|(id, account)| Some((id, account.as_ref()?)));
        match (accounts.next(), accounts.next()) {
            (Some((id, account)), None) => Ok(Ok((parse_uuid("id", id)?, account.clone()))),
            _ => Ok(Err(NoSlack::Refused(
                "Whoever this run works for has to link their Slack account to the connection",
            ))),
        }
    }

    /// Notes that a task reads what not everybody in Slack may see.
    pub async fn note_slack_source(
        &self,
        rights: &SlackRights,
        task: Uuid,
        channel: &str,
    ) -> StoreResult<()> {
        let direct = rights.chat.as_ref().filter(|(_, is_direct)| *is_direct);
        sqlx::query(
            "INSERT INTO chat_slack_sources (company_id, endpoint_id, issue_id, channel, \
               account_id, direct_channel, created_at) VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT DO NOTHING",
        )
        .bind(rights.endpoint.company_id.to_string())
        .bind(rights.endpoint.id.to_string())
        .bind(task.to_string())
        .bind(channel.to_owned())
        .bind(rights.account.clone())
        .bind(direct.map(|(channel, _)| channel.clone()))
        .bind(fmt_time(now()))
        .execute(self.pool())
        .await?;
        Ok(())
    }
}
