//! The key pair with which an agent can show that it is itself (P102; TS
//! `services/agent-identity.ts`). It has one for as long as it is there.

use paperclip_domain::now;
use serde_json::json;
use uuid::Uuid;

use super::{Store, StoreResult, fmt_time, text};

/// The only kind there is.
pub const ALGORITHM: &str = "Ed25519";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentIdentity {
    pub algorithm: String,
    pub key_id: String,
    pub public_key_pem: String,
    pub created_at: String,
}

/// With the private key, sealed.
#[derive(Clone)]
pub struct SealedIdentity {
    pub identity: AgentIdentity,
    pub private_key: String,
}

#[derive(Clone)]
pub struct NewIdentity<'a> {
    pub agent: Uuid,
    pub company: Uuid,
    pub key_id: &'a str,
    pub public_key_pem: &'a str,
    /// Sealed.
    pub private_key: &'a str,
}

impl Store {
    pub async fn agent_identity(&self, agent: Uuid) -> StoreResult<Option<SealedIdentity>> {
        let row = sqlx::query(
            "SELECT algorithm, key_id, public_key_pem, private_key, created_at \
             FROM agent_identity_keys WHERE agent_id = ?",
        )
        .bind(agent.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(SealedIdentity {
            identity: AgentIdentity {
                algorithm: text(&row, "algorithm")?,
                key_id: text(&row, "key_id")?,
                public_key_pem: text(&row, "public_key_pem")?,
                created_at: text(&row, "created_at")?,
            },
            private_key: text(&row, "private_key")?,
        }))
    }

    /// Give the agent this one, unless it has one or is gone. Whoever calls
    /// reads what it has then.
    pub async fn add_agent_identity(&self, new: &NewIdentity<'_>) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let added = sqlx::query(
            "INSERT INTO agent_identity_keys (agent_id, company_id, algorithm, key_id, \
             public_key_pem, private_key, created_at) \
             SELECT id, company_id, ?, ?, ?, ?, ? FROM agents WHERE id = ? AND company_id = ? \
             ON CONFLICT (agent_id) DO NOTHING",
        )
        .bind(ALGORITHM)
        .bind(new.key_id)
        .bind(new.public_key_pem)
        .bind(new.private_key)
        .bind(fmt_time(now()))
        .bind(new.agent.to_string())
        .bind(new.company.to_string())
        .execute(&mut *tx)
        .await?;
        if added.rows_affected() == 0 {
            return Ok(());
        }
        let details = json!({ "algorithm": ALGORITHM, "keyId": new.key_id });
        let agent = new.agent.to_string();
        self.log_activity_on(
            &mut tx,
            new.company,
            "system",
            "system",
            "agent.identity.created",
            "agent",
            &agent,
            None,
            None,
            &details,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
