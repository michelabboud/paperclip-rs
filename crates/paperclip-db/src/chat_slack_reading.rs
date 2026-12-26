//! With whose rights a run reads Slack (P121, plan
//! `docs/plans/parity/p121-slack-reading.md`; TS
//! `chat-channels/slack/task-authority.ts`).

use std::collections::BTreeSet;

use paperclip_domain::now;
use uuid::Uuid;

use super::chat_listening::MAY_ASK;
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
        // Its words go where everybody reads them, so it only gets to know what
        // everybody may.
        if self.rules_of_run(of.run).await?.reads_open_only {
            return Ok(Err(NoSlack::Refused(
                "This run reads only what is open to all",
            )));
        }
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
            None if !self.has_asked_here(of, &person).await? => {
                return Ok(Err(NoSlack::Refused(
                    "Whoever this run works for was not the last to ask for something here. They \
                     can comment on the task to let its next run use their Slack.",
                )));
            }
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
        self.rights_at(of, endpoint, account).await
    }

    /// With whose rights something is done in Slack that a person approved. The
    /// run that asked for it is over by then. All else has to be as it was: whom
    /// it worked for, their account, the connection and who does the task.
    pub async fn slack_rights_again(
        &self,
        of: RunOnTask,
        endpoint: Uuid,
        account: &str,
    ) -> StoreResult<Result<SlackRights, NoSlack>> {
        const CHANGED: NoSlack = NoSlack::Refused(
            "Whoever this was asked for, their Slack account or the agent of the task changed since",
        );
        let person: Option<String> = sqlx::query_scalar(
            "SELECT r.responsible_user_id FROM heartbeat_runs r \
             JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
               AND i.assignee_agent_id = r.agent_id AND i.hidden_at IS NULL \
             JOIN company_memberships m ON m.company_id = r.company_id \
               AND m.principal_type = 'user' AND m.principal_id = r.responsible_user_id \
               AND m.status = 'active' AND COALESCE(m.membership_role, '') <> 'viewer' \
             JOIN chat_identity_links k ON k.endpoint_id = ? AND k.status = 'linked' \
               AND k.paperclip_user_id = r.responsible_user_id \
             JOIN chat_external_principals p ON p.id = k.principal_id \
               AND p.provider = 'slack' AND p.external_id = ? AND p.is_bot = 0 \
             WHERE r.id = ? AND r.company_id = ? AND r.agent_id = ? AND r.issue_id = ? LIMIT 1",
        )
        .bind(endpoint.to_string())
        .bind(account.to_owned())
        .bind(of.run.to_string())
        .bind(of.company.to_string())
        .bind(of.agent.to_string())
        .bind(of.task.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(person) = person else {
            return Ok(Err(CHANGED));
        };
        let may = self.agent_may_work_for(of.company, of.agent, &person, of.task);
        if !may.await? {
            return Ok(Err(CHANGED));
        }
        self.rights_at(of, endpoint, account.to_owned()).await
    }

    async fn rights_at(
        &self,
        of: RunOnTask,
        endpoint: Uuid,
        account: String,
    ) -> StoreResult<Result<SlackRights, NoSlack>> {
        let endpoint = self.get_chat_endpoint(endpoint).await?;
        let is_open = matches!(endpoint.status.as_str(), "active" | "verifying");
        let workspace = endpoint.provider_account_id.clone();
        let is_theirs = endpoint.assigned_agent_id == of.agent
            && endpoint.provider == "slack"
            && endpoint.company_id == of.company;
        let (true, true, Some(workspace)) = (is_open, is_theirs, workspace) else {
            return Ok(Err(NoSlack::Refused(
                "The Slack connection of this agent is not active",
            )));
        };
        let chat = match self.place_of_task(of).await? {
            Ok(chat) => chat,
            Err(why) => return Ok(Err(why)),
        };
        Ok(Ok(SlackRights {
            endpoint,
            workspace,
            account,
            chat,
        }))
    }

    /// The place in Slack that a task is about, or the task that it is a part
    /// of. What it finds out goes back there.
    async fn place_of_task(
        &self,
        of: RunOnTask,
    ) -> StoreResult<Result<Option<(String, bool)>, NoSlack>> {
        let chats = sqlx::query(
            "WITH RECURSIVE up(id) AS ( \
               SELECT id FROM issues WHERE id = ? AND company_id = ? \
               UNION SELECT i.parent_id FROM up JOIN issues i ON i.id = up.id \
                 WHERE i.parent_id IS NOT NULL) \
             SELECT DISTINCT c.external_conversation_id, c.is_direct_message \
             FROM chat_conversations c JOIN chat_endpoints e ON e.id = c.endpoint_id \
             WHERE c.company_id = ? AND e.provider = 'slack' \
               AND c.issue_id IN (SELECT id FROM up)",
        )
        .bind(of.task.to_string())
        .bind(of.company.to_string())
        .bind(of.company.to_string())
        .fetch_all(self.pool())
        .await?;
        Ok(match chats.as_slice() {
            [] => Ok(None),
            [chat] => Ok(Some((
                text(chat, "external_conversation_id")?,
                int(chat, "is_direct_message")? != 0,
            ))),
            _ => Err(NoSlack::Refused(
                "This task is about more than one place in Slack",
            )),
        })
    }

    /// Whether somebody themself asked for what a run does. They made the task or
    /// its routine, or wrote on it, and since then nobody else wrote on it,
    /// changed its texts or answered a question there. They or the server
    /// started the run. Otherwise others could have it look with their eyes.
    async fn has_asked_here(&self, of: RunOnTask, person: &str) -> StoreResult<bool> {
        let asked: Option<i64> = sqlx::query_scalar(
            "WITH RECURSIVE line(id, before, wake) AS ( \
               SELECT id, retry_of_run_id, wakeup_request_id FROM heartbeat_runs WHERE id = ? \
               UNION SELECT r.id, r.retry_of_run_id, r.wakeup_request_id FROM line \
                 JOIN heartbeat_runs r ON r.id = line.before), \
             asks(at) AS ( \
               SELECT i.created_at FROM issues i WHERE i.id = ? \
                 AND ((i.created_by_user_id = ? AND i.created_by_agent_id IS NULL) \
                   OR EXISTS (SELECT 1 FROM routine_runs x JOIN routines o ON o.id = x.routine_id \
                     WHERE x.linked_issue_id = i.id AND o.created_by_user_id = ? \
                       AND o.updated_by_agent_id IS NULL \
                       AND COALESCE(o.updated_by_user_id, o.created_by_user_id) \
                         = o.created_by_user_id \
                       AND COALESCE(i.created_by_user_id, o.created_by_user_id) \
                         = o.created_by_user_id)) \
               UNION ALL SELECT k.created_at FROM issue_comments k WHERE k.issue_id = ? \
                 AND k.author_user_id = ? AND k.created_by_run_id IS NULL \
                 AND k.deleted_at IS NULL), \
             others(at) AS ( \
               SELECT k.created_at FROM issue_comments k WHERE k.issue_id = ? \
                 AND COALESCE(k.author_agent_id, k.author_user_id) NOT IN (?, ?) \
               UNION ALL SELECT a.created_at FROM activity_log a WHERE a.company_id = ? \
                 AND a.entity_type = 'issue' AND a.entity_id = ? \
                 AND a.actor_type <> 'system' AND a.actor_id NOT IN (?, ?) \
                 AND (a.action LIKE 'issue.document%' OR a.action LIKE 'issue.thread_interaction%' \
                   OR (a.action = 'issue.updated' \
                     AND json_extract(a.details, '$.changedTexts') <> '[]'))) \
             SELECT 1 FROM asks \
             WHERE NOT EXISTS (SELECT 1 FROM others WHERE others.at >= asks.at) \
               AND NOT EXISTS (SELECT 1 FROM line JOIN agent_wakeup_requests w \
                 ON w.id IN (SELECT line.wake UNION ALL SELECT x.id FROM agent_wakeup_requests x \
                   WHERE x.company_id = ? AND x.run_id = line.id) \
                 WHERE COALESCE(w.requested_by_actor_type, '') <> 'system' \
                   AND NOT (COALESCE(w.requested_by_actor_type, '') IN ('user', 'board') \
                     AND COALESCE(w.requested_by_actor_id, '') = ?)) \
             LIMIT 1",
        )
        .bind(of.run.to_string())
        .bind(of.task.to_string())
        .bind(person.to_owned())
        .bind(person.to_owned())
        .bind(of.task.to_string())
        .bind(person.to_owned())
        .bind(of.task.to_string())
        .bind(of.agent.to_string())
        .bind(person.to_owned())
        .bind(of.company.to_string())
        .bind(of.task.to_string())
        .bind(of.agent.to_string())
        .bind(person.to_owned())
        .bind(of.company.to_string())
        .bind(person.to_owned())
        .fetch_optional(self.pool())
        .await?;
        Ok(asked.is_some())
    }

    /// Where the messages came from that a run was woken for. None when it was
    /// woken for something else.
    async fn asked_in_slack(
        &self,
        of: RunOnTask,
        person: &str,
    ) -> StoreResult<Option<Result<Origin, NoSlack>>> {
        let sql = format!(
            "WITH RECURSIVE line(id, before) AS ( \
               SELECT id, retry_of_run_id FROM heartbeat_runs WHERE id = ? \
               UNION SELECT r.id, r.retry_of_run_id FROM line \
                 JOIN heartbeat_runs r ON r.id = line.before) \
             SELECT d.endpoint_id, d.person_id, p.external_id, \
               CASE WHEN {MAY_ASK} THEN 1 ELSE 0 END AS may \
             FROM chat_deliveries d \
             JOIN chat_endpoints e ON e.id = d.endpoint_id \
             JOIN chat_conversations c ON c.id = d.conversation_id \
             JOIN issues i ON i.id = c.issue_id \
             JOIN chat_message_links l ON l.delivery_id = d.id AND l.direction = 'inbound' \
             JOIN issue_comments k ON k.id = l.comment_id \
             LEFT JOIN chat_external_principals p ON p.id = d.principal_id AND p.is_bot = 0 \
             WHERE d.run_id IS NOT NULL AND d.answered_at IS NULL \
               AND d.run_id IN (SELECT id FROM line)"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(of.run.to_string())
            .fetch_all(self.pool())
            .await?;
        let mut origins = BTreeSet::new();
        for row in &rows {
            let account = opt_text(row, "external_id")?;
            let is_them = opt_text(row, "person_id")?.as_deref() == Some(person);
            let (true, true, Some(account)) = (is_them, int(row, "may")? == 1, account) else {
                return Ok(Some(Err(NoSlack::Refused(
                    "Who asked in Slack may not have this agent work on it now",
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
