//! Which agents a person lets tidy their inbox (W4-37, W4-02). Mirrors TS
//! `services/inbox-agent-policy.ts`.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, json_text, new_id, now, text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxMode {
    Open,
    Allowlist,
    Disabled,
}

impl InboxMode {
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "open" => Some(Self::Open),
            "allowlist" => Some(Self::Allowlist),
            "disabled" => Some(Self::Disabled),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Allowlist => "allowlist",
            Self::Disabled => "disabled",
        }
    }
}

/// What a person saved. There is none until they do.
#[derive(Debug, Clone)]
pub struct InboxPolicy {
    pub mode: InboxMode,
    pub agents: BTreeSet<Uuid>,
    pub shown: Value,
}

impl InboxPolicy {
    /// Whether it lets this agent in.
    pub fn allows(&self, agent: Uuid) -> bool {
        match self.mode {
            InboxMode::Open => true,
            InboxMode::Allowlist => self.agents.contains(&agent),
            InboxMode::Disabled => false,
        }
    }
}

/// Who puts a task away in an inbox: the person, or an agent for them.
#[derive(Debug, Clone, Default)]
pub struct InboxKeeper {
    pub agent: Option<Uuid>,
    pub run: Option<Uuid>,
    /// Why the agent may, for the history.
    pub allowed_by: Option<String>,
}

/// Who changes a policy.
#[derive(Debug, Clone)]
pub struct PolicyWriter {
    /// `user` or `agent`, and which.
    pub kind: &'static str,
    pub id: String,
    pub agent: Option<Uuid>,
    pub run: Option<Uuid>,
}

fn policy_from(row: &AnyRow) -> StoreResult<InboxPolicy> {
    let mode = text(row, "mode")?;
    let mode =
        InboxMode::parse(&mode).ok_or_else(|| StoreError::InvalidData("mode".into(), mode))?;
    let ids = json_text(row, "allowed_agent_ids")?;
    let agents = serde_json::from_value(ids.clone());
    let agents: BTreeSet<Uuid> = agents
        .map_err(|err| StoreError::InvalidData("allowed_agent_ids".into(), err.to_string()))?;
    let shown = json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "userId": text(row, "user_id")?,
        "mode": mode.as_str(),
        "allowedAgentIds": ids,
        "materialized": true,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    });
    Ok(InboxPolicy {
        mode,
        agents,
        shown,
    })
}

impl Store {
    /// Note in the history that a task was put away or brought back.
    pub(super) async fn log_inbox_on(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        user: &str,
        by: &InboxKeeper,
        action: &str,
        issue: Uuid,
    ) -> StoreResult<()> {
        let mut details = json!({ "userId": user });
        if let Some(allowed_by) = &by.allowed_by {
            details["policyMode"] = json!(allowed_by);
        }
        let (kind, actor) = match by.agent {
            Some(agent) => ("agent", agent.to_string()),
            None => ("user", user.to_owned()),
        };
        self.log_activity_on(
            conn,
            company,
            kind,
            &actor,
            action,
            "issue",
            &issue.to_string(),
            by.agent,
            by.run,
            &details,
        )
        .await
    }

    pub async fn inbox_policy(
        &self,
        company: Uuid,
        user: &str,
    ) -> StoreResult<Option<InboxPolicy>> {
        let row = sqlx::query(
            "SELECT * FROM user_inbox_agent_policies WHERE company_id = ? AND user_id = ?",
        )
        .bind(company.to_string())
        .bind(user)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(policy_from).transpose()
    }

    /// Save what a person allows. `Err` names the agents that are not of the
    /// company, and nothing is saved.
    pub async fn save_inbox_policy(
        &self,
        company: Uuid,
        user: &str,
        mode: InboxMode,
        agents: &[Uuid],
        by: &PolicyWriter,
    ) -> StoreResult<Result<InboxPolicy, Vec<Uuid>>> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let mut unknown = Vec::new();
        for agent in agents {
            let found: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM agents WHERE id = ? AND company_id = ?")
                    .bind(agent.to_string())
                    .bind(company.to_string())
                    .fetch_optional(&mut *tx)
                    .await?;
            if found.is_none() {
                unknown.push(*agent);
            }
        }
        if !unknown.is_empty() {
            return Ok(Err(unknown));
        }
        let before: Option<String> = sqlx::query_scalar(
            "SELECT mode FROM user_inbox_agent_policies WHERE company_id = ? AND user_id = ?",
        )
        .bind(company.to_string())
        .bind(user)
        .fetch_optional(&mut *tx)
        .await?;
        let row = sqlx::query(
            "INSERT INTO user_inbox_agent_policies \
             (id, company_id, user_id, mode, allowed_agent_ids, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, user_id) DO UPDATE SET mode = excluded.mode, \
             allowed_agent_ids = excluded.allowed_agent_ids, updated_at = excluded.updated_at \
             RETURNING *",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(user)
        .bind(mode.as_str())
        .bind(json!(agents).to_string())
        .bind(stamp.clone())
        .bind(stamp)
        .fetch_one(&mut *tx)
        .await?;
        let saved = policy_from(&row)?;
        self.log_activity_on(
            &mut tx,
            company,
            by.kind,
            &by.id,
            "inbox.agent_policy_updated",
            "user_inbox_agent_policy",
            user,
            by.agent,
            by.run,
            &json!({
                "userId": user,
                "previousMode": before.as_deref().unwrap_or("open"),
                "mode": mode.as_str(),
                "allowedAgentIds": agents,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(Ok(saved))
    }
}
