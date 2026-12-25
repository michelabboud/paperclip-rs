//! The agents that Paperclip brings along, and what was delivered with them
//! (W4-19). Mirrors TS `lib/built-in-agent-metadata.ts` and the queries of
//! `services/built-in-agents.ts`.

use std::collections::HashSet;

use paperclip_domain::{Agent, AgentStatus, Approval, ApprovalType};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::resource_visibility::{ReadScope, issue_read_condition};
use super::routine_changes::{NewRoutine, default_person_on, insert_routine_on};
use super::{
    IssueCreator, Store, StoreError, StoreResult, agent_from, agent_settings::normal_permissions,
    approval_from, fmt_time, json_text, new_id, now, opt_json, opt_text, parse_uuid, text,
};

/// Where the metadata of an agent says which built-in one it is. No request
/// can set it.
pub const MARKER: &str = "paperclipBuiltInAgent";

/// Which routine belongs to a built-in agent, when no delivery says it.
pub const ROUTINE_ORIGIN: &str = "built_in_agent_bundle";

/// A built-in agent as a company has it.
#[derive(Debug, Clone)]
pub struct BuiltInAgent {
    pub agent: Agent,
    pub metadata: Value,
    pub permissions: Value,
    pub icon: Option<String>,
    pub pause_reason: Option<String>,
    pub paused_at: Option<String>,
}

/// What makes a new agent a built-in one.
#[derive(Debug, Clone)]
pub struct NewBuiltIn {
    pub key: String,
    /// With the marker in it.
    pub metadata: Value,
    pub icon: Option<String>,
    pub permissions: Value,
    pub runtime_config: Value,
    /// Why it does not work yet, unless it waits for an approval.
    pub paused_for: Option<String>,
}

/// A company has one of each.
pub(super) async fn require_none_on(
    conn: &mut AnyConnection,
    company: Uuid,
    new: &NewBuiltIn,
) -> StoreResult<()> {
    let there: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM agents WHERE company_id = ? AND status <> 'terminated' \
         AND json_extract(metadata, '$.{MARKER}.key') = ? LIMIT 1"
    )))
    .bind(company.to_string())
    .bind(new.key.clone())
    .fetch_optional(&mut *conn)
    .await?;
    match there {
        None => Ok(()),
        Some(_) => Err(StoreError::Conflict(format!(
            "The company already has the built-in agent {}",
            new.key
        ))),
    }
}

pub(super) async fn mark_on(
    conn: &mut AnyConnection,
    id: Uuid,
    new: &NewBuiltIn,
    by: Option<&str>,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    sqlx::query(
        "UPDATE agents SET metadata = ?, icon = ?, permissions = ?, runtime_config = ?, \
         created_by_user_id = ? WHERE id = ?",
    )
    .bind(new.metadata.to_string())
    .bind(new.icon.clone())
    .bind(new.permissions.to_string())
    .bind(new.runtime_config.to_string())
    .bind(by.map(str::to_owned))
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    if let Some(why) = &new.paused_for {
        sqlx::query(
            "UPDATE agents SET status = ?, pause_reason = ?, paused_at = ? \
             WHERE id = ? AND status <> ?",
        )
        .bind(AgentStatus::Paused.as_str())
        .bind(why.clone())
        .bind(stamp)
        .bind(id.to_string())
        .bind(AgentStatus::PendingApproval.as_str())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// What was delivered: the instructions, the skill or the routine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub kind: String,
    pub key: String,
    /// The agent, skill or routine that got it.
    pub resource_id: Uuid,
    pub version: String,
    pub hash: String,
}

/// A question of an agent that waits for an answer, and the task it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenQuestion {
    pub id: String,
    pub issue_id: String,
    pub issue_identifier: Option<String>,
}

impl Store {
    /// The agent of this kind that has not left the company.
    pub async fn built_in_agent(
        &self,
        company: Uuid,
        key: &str,
    ) -> StoreResult<Option<BuiltInAgent>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT id, company_id, name, role, title, icon, status, reports_to, capabilities, \
             appearance, adapter_type, adapter_config, runtime_config, default_environment_id, \
             budget_monthly_cents, spent_sub_cents, pause_reason, paused_at, permissions, \
             last_heartbeat_at, metadata, created_at, updated_at FROM agents \
             WHERE company_id = ? AND json_extract(metadata, '$.{MARKER}.key') = ? \
             AND status <> 'terminated' ORDER BY created_at, id LIMIT 1"
        )))
        .bind(company.to_string())
        .bind(key.to_owned())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else { return Ok(None) };
        let agent = agent_from(&row)?;
        let permissions = json_text(&row, "permissions")?;
        Ok(Some(BuiltInAgent {
            permissions: normal_permissions(&permissions, agent.role.as_str()),
            metadata: opt_json(&row, "metadata")?.unwrap_or_else(|| json!({})),
            icon: opt_text(&row, "icon")?,
            pause_reason: opt_text(&row, "pause_reason")?,
            paused_at: opt_text(&row, "paused_at")?,
            agent,
        }))
    }

    /// Everything that was delivered with a built-in agent of a company.
    pub async fn built_in_deliveries(
        &self,
        company: Uuid,
        agent_key: &str,
    ) -> StoreResult<Vec<Delivery>> {
        let rows = sqlx::query(
            "SELECT resource_kind, resource_key, resource_id, stock_version, stock_hash \
             FROM built_in_managed_resources WHERE company_id = ? AND bundle_key = ?",
        )
        .bind(company.to_string())
        .bind(agent_key.to_owned())
        .fetch_all(self.pool())
        .await?;
        let read = |row: &sqlx::any::AnyRow| {
            Ok(Delivery {
                kind: text(row, "resource_kind")?,
                key: text(row, "resource_key")?,
                resource_id: parse_uuid("resource_id", &text(row, "resource_id")?)?,
                version: text(row, "stock_version")?,
                hash: text(row, "stock_hash")?,
            })
        };
        rows.iter().map(read).collect()
    }

    /// Note a delivery, in place of the one before it.
    pub async fn note_built_in_delivery(
        &self,
        company: Uuid,
        agent_key: &str,
        new: &Delivery,
        defaults: &Value,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO built_in_managed_resources (id, company_id, bundle_key, resource_kind, \
             resource_key, resource_id, stock_version, stock_hash, defaults_json, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, bundle_key, resource_kind, resource_key) DO UPDATE SET \
             resource_id = excluded.resource_id, stock_version = excluded.stock_version, \
             stock_hash = excluded.stock_hash, defaults_json = excluded.defaults_json, \
             updated_at = excluded.updated_at",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(agent_key.to_owned())
        .bind(new.kind.clone())
        .bind(new.key.clone())
        .bind(new.resource_id.to_string())
        .bind(new.version.clone())
        .bind(new.hash.clone())
        .bind(defaults.to_string())
        .bind(stamp.clone())
        .bind(stamp)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The routine of a built-in agent: the one that was delivered, or one
    /// made for it.
    pub async fn built_in_routine(
        &self,
        company: Uuid,
        origin: &str,
        delivered: Option<Uuid>,
    ) -> StoreResult<Option<Value>> {
        let id: Option<String> = match delivered {
            Some(id) => {
                sqlx::query_scalar("SELECT id FROM routines WHERE company_id = ? AND id = ?")
                    .bind(company.to_string())
                    .bind(id.to_string())
                    .fetch_optional(self.pool())
                    .await?
            }
            None => {
                sqlx::query_scalar(
                    "SELECT id FROM routines WHERE company_id = ? AND origin_kind = ? \
                     AND origin_id = ? ORDER BY created_at, id LIMIT 1",
                )
                .bind(company.to_string())
                .bind(ROUTINE_ORIGIN)
                .bind(origin.to_owned())
                .fetch_optional(self.pool())
                .await?
            }
        };
        match id {
            Some(id) => Ok(Some(self.get_routine(parse_uuid("id", &id)?).await?)),
            None => Ok(None),
        }
    }

    /// Make the routine of a built-in agent.
    pub async fn add_built_in_routine(
        &self,
        new: &NewRoutine<'_>,
        origin: &str,
        by: &IssueCreator,
    ) -> StoreResult<Uuid> {
        let mut tx = self.begin_write().await?;
        let person = default_person_on(&mut tx, new.company_id, None, by).await?;
        let id = insert_routine_on(&mut tx, new, person, by).await?;
        sqlx::query("UPDATE routines SET origin_kind = ?, origin_id = ? WHERE id = ?")
            .bind(ROUTINE_ORIGIN)
            .bind(origin.to_owned())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Which built-in one an agent is, if any.
    pub async fn built_in_key(&self, agent: Uuid) -> StoreResult<Option<String>> {
        let key: Option<Option<String>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT json_extract(metadata, '$.{MARKER}.key') FROM agents WHERE id = ?"
        )))
        .bind(agent.to_string())
        .fetch_optional(self.pool())
        .await?;
        Ok(key.flatten())
    }

    /// Every agent of a company that is a built-in one, or was.
    pub async fn built_in_agent_ids(&self, company: Uuid) -> StoreResult<HashSet<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM agents WHERE company_id = ? \
             AND json_extract(metadata, '$.{MARKER}.key') IS NOT NULL"
        )))
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// The one agent at the top of a company, when there is only one, not
    /// counting built-in ones (TS `findSingleRootManager`).
    pub async fn single_root_agent(&self, company: Uuid) -> StoreResult<Option<Uuid>> {
        let roots: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id FROM agents WHERE company_id = ? AND status <> 'terminated' \
             AND reports_to IS NULL AND json_extract(metadata, '$.{MARKER}.key') IS NULL LIMIT 2"
        )))
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        match roots.as_slice() {
            [only] => Ok(Some(parse_uuid("id", only)?)),
            _ => Ok(None),
        }
    }

    /// The approval that an agent waits for.
    pub async fn open_hire_approval(
        &self,
        company: Uuid,
        agent: Uuid,
    ) -> StoreResult<Option<Approval>> {
        let row = sqlx::query(
            "SELECT id, company_id, type, requested_by_agent_id, requested_by_user_id, status, \
             payload, decision_note, decided_by_user_id, decided_at, created_at, updated_at \
             FROM approvals WHERE company_id = ? AND type = ? \
             AND status IN ('pending', 'revision_requested') \
             AND json_extract(payload, '$.agentId') = ? ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(company.to_string())
        .bind(ApprovalType::HireAgent.as_str())
        .bind(agent.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(approval_from).transpose()
    }

    /// The newest question of an agent that waits for a yes or no, among
    /// those in tasks that `scope` may read.
    pub async fn open_question_of(
        &self,
        company: Uuid,
        agent: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Option<OpenQuestion>> {
        let readable = issue_read_condition("issues", scope);
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT asked.id AS question, issues.id AS issue, issues.identifier AS identifier \
             FROM issue_thread_interactions asked JOIN issues ON issues.id = asked.issue_id \
             WHERE asked.company_id = ? AND asked.created_by_agent_id = ? \
             AND asked.kind = 'request_confirmation' AND asked.status = 'pending' AND {} \
             ORDER BY asked.created_at DESC, asked.id DESC LIMIT 1",
            readable.sql
        )))
        .bind(company.to_string())
        .bind(agent.to_string());
        for value in readable.binds {
            query = query.bind(value);
        }
        let Some(row) = query.fetch_optional(self.pool()).await? else {
            return Ok(None);
        };
        Ok(Some(OpenQuestion {
            id: text(&row, "question")?,
            issue_id: text(&row, "issue")?,
            issue_identifier: opt_text(&row, "identifier")?,
        }))
    }
}
