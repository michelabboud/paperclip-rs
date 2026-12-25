//! Agents that work from outside (P53): programs that nobody here starts, and
//! that take up their tasks by themselves with a key.

use paperclip_domain::{AdapterType, AgentRole, AgentStatus, new_id, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, json_text, opt_text, parse_uuid, text};

/// The type of an agent that nobody here can start.
pub const HEADLESS: &str = "headless";

/// What a program is told of a company that it works in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanyCard {
    pub id: Uuid,
    pub name: String,
    pub prefix: String,
    /// None when nobody has chosen one.
    pub policy: Option<String>,
}

fn card(row: &AnyRow) -> StoreResult<CompanyCard> {
    Ok(CompanyCard {
        id: parse_uuid("id", &text(row, "id")?)?,
        name: text(row, "name")?,
        prefix: text(row, "issue_prefix")?,
        policy: opt_text(row, "agent_identity_policy")?,
    })
}

/// An agent that works from outside, before it is there.
#[derive(Debug, Clone)]
pub struct NewOutsider<'a> {
    pub name: &'a str,
    pub role: AgentRole,
    pub created_by: &'a str,
    /// Whether an agent with the first name is meant by the second.
    pub is_name_of: fn(&str, &str) -> bool,
}

/// A key for it, of which only the hash is kept.
#[derive(Debug, Clone)]
pub struct NewAgentKey<'a> {
    pub name: &'a str,
    pub hash: &'a str,
    /// For whom the agent works with it.
    pub person: &'a str,
    pub expires_at: Option<OffsetDateTime>,
}

/// Whether these settings (`runtimeConfig`) let others start an agent, by an
/// assignment, a comment or by hand (TS `isHeartbeatWakeOnDemandEnabled`). Its
/// own clock is another matter.
pub fn is_started_by_others(settings: &Value) -> bool {
    let heartbeat = &settings["heartbeat"];
    let said = [
        "wakeOnDemand",
        "wakeOnAssignment",
        "wakeOnOnDemand",
        "wakeOnAutomation",
    ];
    said.iter()
        .map(|name| &heartbeat[name])
        .find(|value| !value.is_null())
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub(super) async fn starts_on(
    conn: &mut AnyConnection,
    company: Uuid,
    agent: Uuid,
) -> StoreResult<bool> {
    let row = sqlx::query("SELECT runtime_config FROM agents WHERE id = ? AND company_id = ?")
        .bind(agent.to_string())
        .bind(company.to_string())
        .fetch_optional(conn)
        .await?;
    // That there is none is said elsewhere.
    Ok(row.is_none_or(|row| {
        is_started_by_others(&json_text(&row, "runtime_config").unwrap_or_default())
    }))
}

impl Store {
    /// The companies at work, the oldest first.
    pub async fn active_company_cards(&self) -> StoreResult<Vec<CompanyCard>> {
        let rows = sqlx::query(
            "SELECT id, name, issue_prefix, agent_identity_policy FROM companies \
             WHERE status = 'active' ORDER BY created_at, id",
        )
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(card).collect()
    }

    pub async fn company_card(&self, company: Uuid) -> StoreResult<Option<CompanyCard>> {
        let row = sqlx::query(
            "SELECT id, name, issue_prefix, agent_identity_policy FROM companies WHERE id = ?",
        )
        .bind(company.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(card).transpose()
    }

    pub async fn set_agent_identity_policy(&self, company: Uuid, policy: &str) -> StoreResult<()> {
        let done = sqlx::query(
            "UPDATE companies SET agent_identity_policy = ?, updated_at = ? WHERE id = ?",
        )
        .bind(policy.to_owned())
        .bind(fmt_time(now()))
        .bind(company.to_string())
        .execute(self.pool())
        .await?;
        match done.rows_affected() {
            0 => Err(StoreError::NotFound(format!("company {company}"))),
            _ => Ok(()),
        }
    }

    /// Give an agent a key, or make one with it. Its id and that of the key.
    pub async fn connect_agent(
        &self,
        company: Uuid,
        agent: Result<Uuid, NewOutsider<'_>>,
        key: &NewAgentKey<'_>,
    ) -> StoreResult<(Uuid, Uuid)> {
        let mut tx = self.begin_write().await?;
        let agent = match agent {
            Ok(id) => {
                // It could have been let go since it was looked for.
                let status: Option<String> =
                    sqlx::query_scalar("SELECT status FROM agents WHERE id = ? AND company_id = ?")
                        .bind(id.to_string())
                        .bind(company.to_string())
                        .fetch_optional(&mut *tx)
                        .await?;
                let gone = [AgentStatus::Terminated, AgentStatus::PendingApproval];
                if status.is_none_or(|status| gone.iter().any(|gone| gone.as_str() == status)) {
                    return Err(StoreError::Conflict("The agent is gone".to_owned()));
                }
                id
            }
            Err(new) => make_on(&mut tx, company, &new).await?,
        };
        let id = new_id();
        sqlx::query(
            "INSERT INTO agent_api_keys (id, agent_id, company_id, name, key_hash, \
             responsible_user_id, expires_at, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(agent.to_string())
        .bind(company.to_string())
        .bind(key.name.to_owned())
        .bind(key.hash.to_owned())
        .bind(key.person.to_owned())
        .bind(key.expires_at.map(fmt_time))
        .bind(fmt_time(now()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((agent, id))
    }
}

async fn make_on(
    conn: &mut AnyConnection,
    company: Uuid,
    new: &NewOutsider<'_>,
) -> StoreResult<Uuid> {
    let approves: i64 = sqlx::query_scalar(
        "SELECT require_board_approval_for_new_agents FROM companies WHERE id = ?",
    )
    .bind(company.to_string())
    .fetch_one(&mut *conn)
    .await?;
    if approves != 0 {
        return Err(StoreError::Conflict(
            "Direct agent creation requires board approval.".to_owned(),
        ));
    }
    // Two that connect at once by the same name are one agent.
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM agents WHERE company_id = ? AND status <> 'terminated'",
    )
    .bind(company.to_string())
    .fetch_all(&mut *conn)
    .await?;
    if names.iter().any(|name| (new.is_name_of)(name, new.name)) {
        return Err(StoreError::Conflict(format!(
            "An agent {} was made just now. Connect again.",
            new.name
        )));
    }
    let id = new_id();
    let kind = AdapterType::new(HEADLESS).expect("a type that is well formed");
    let nothing = json!({});
    // Whoever made it is said below, as it is nobody's first agent to talk to.
    Store::create_agent_on(
        conn, id, company, new.name, &new.role, &kind, &nothing, None, false,
    )
    .await?;
    let settings = json!({ "heartbeat": {
        "enabled": false,
        "wakeOnAssignment": false,
        "wakeOnOnDemand": false,
        "wakeOnAutomation": false,
    } });
    sqlx::query("UPDATE agents SET runtime_config = ?, created_by_user_id = ? WHERE id = ?")
        .bind(settings.to_string())
        .bind(new.created_by.to_owned())
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_starts_an_agent_is_read_as_before() {
        let is = |heartbeat: Value| is_started_by_others(&json!({ "heartbeat": heartbeat }));
        assert!(is_started_by_others(&json!({})));
        assert!(is(json!({ "enabled": false })));
        assert!(!is(json!({ "wakeOnDemand": false })));
        assert!(!is(json!({ "wakeOnAssignment": false })));
        assert!(is(
            json!({ "wakeOnDemand": true, "wakeOnAssignment": false })
        ));
        assert!(is(json!({ "wakeOnDemand": "no" })));
    }
}
