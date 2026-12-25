//! Claude managed agents that a company set up at Anthropic (W4-31, W4-07).
//! Mirrors the database part of TS `services/managed-agent-profiles.ts`.

use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, constraint_conflict, fmt_time, int, json_text, new_id, now,
    opt_text, text,
};

pub const SERVICE: &str = "anthropic_managed_agents";
pub const BETA_VERSION: &str = "managed-agents-2026-04-01";

/// A profile that was checked.
#[derive(Debug, Clone)]
pub struct NewManagedProfile {
    pub profile_key: String,
    pub display_name: String,
    pub anthropic_agent_id: String,
    pub agent_version: String,
    pub environment_id: String,
    pub default_model: String,
    pub max_cost_cents: i64,
    pub api_key_secret: Uuid,
    pub enabled: bool,
    pub retention_acknowledged: bool,
    pub qualification: Value,
    /// Of all that was qualified, when it was.
    pub revision: Option<String>,
}

fn profile_from(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "profileKey": text(row, "profile_key")?,
        "displayName": text(row, "display_name")?,
        "service": text(row, "service")?,
        "anthropicAgentId": text(row, "anthropic_agent_id")?,
        "agentVersion": text(row, "agent_version")?,
        "environmentId": text(row, "environment_id")?,
        "betaVersion": text(row, "beta_version")?,
        "defaultModel": text(row, "default_model")?,
        "defaultMaxListCostCents": int(row, "default_max_list_cost_cents")?,
        "apiKeySecretId": text(row, "api_key_secret_id")?,
        "enabled": int(row, "enabled")? != 0,
        "retentionAcknowledged": int(row, "retention_acknowledged")? != 0,
        "qualification": json_text(row, "qualification")?,
        "qualifiedAt": opt_text(row, "qualified_at")?,
        "qualifiedRevision": opt_text(row, "qualified_revision")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

/// The name of a profile that takes its API key from this secret.
pub(super) async fn profile_with_secret_on(
    conn: &mut AnyConnection,
    company: Uuid,
    secret: &str,
) -> StoreResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT display_name FROM managed_agent_profiles \
         WHERE company_id = ? AND api_key_secret_id = ? ORDER BY display_name, id LIMIT 1",
    )
    .bind(company.to_string())
    .bind(secret)
    .fetch_optional(conn)
    .await?)
}

impl Store {
    pub async fn managed_agent_profiles(&self, company: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT * FROM managed_agent_profiles WHERE company_id = ? ORDER BY display_name, id",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(profile_from).collect()
    }

    /// Save a profile under its key. What was qualified once stays as it is.
    /// `None` when the secret is not a live one of the company.
    pub async fn save_managed_agent_profile(
        &self,
        company: Uuid,
        new: &NewManagedProfile,
        by: &str,
    ) -> StoreResult<Option<Value>> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let before = sqlx::query(
            "SELECT qualified_at, qualified_revision FROM managed_agent_profiles \
             WHERE company_id = ? AND profile_key = ?",
        )
        .bind(company.to_string())
        .bind(new.profile_key.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let qualified = match &before {
            Some(row) => opt_text(row, "qualified_at")?.zip(opt_text(row, "qualified_revision")?),
            None => None,
        };
        let qualified = match (qualified, &new.revision) {
            (Some(before), revision) if revision.as_ref() == Some(&before.1) => Some(before),
            (Some(_), _) => {
                return Err(StoreError::Conflict(
                    "Qualified Managed Agent configuration revision is immutable; create a new \
                     profile key"
                        .to_owned(),
                ));
            }
            (None, Some(revision)) if new.enabled => Some((stamp.clone(), revision.clone())),
            (None, _) => None,
        };
        let secret: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM company_secrets WHERE id = ? AND company_id = ? \
             AND scope = 'company' AND status = 'active' AND deleted_at IS NULL",
        )
        .bind(new.api_key_secret.to_string())
        .bind(company.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if secret.is_none() {
            return Ok(None);
        }
        let (at, revision) = qualified.unzip();
        let row = sqlx::query(
            "INSERT INTO managed_agent_profiles (id, company_id, profile_key, display_name, \
             service, anthropic_agent_id, agent_version, environment_id, beta_version, \
             default_model, default_max_list_cost_cents, api_key_secret_id, enabled, \
             retention_acknowledged, qualification, qualified_at, qualified_revision, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, profile_key) DO UPDATE SET \
             display_name = excluded.display_name, \
             anthropic_agent_id = excluded.anthropic_agent_id, \
             agent_version = excluded.agent_version, \
             environment_id = excluded.environment_id, \
             beta_version = excluded.beta_version, \
             default_model = excluded.default_model, \
             default_max_list_cost_cents = excluded.default_max_list_cost_cents, \
             api_key_secret_id = excluded.api_key_secret_id, \
             enabled = excluded.enabled, \
             retention_acknowledged = excluded.retention_acknowledged, \
             qualification = excluded.qualification, \
             qualified_at = excluded.qualified_at, \
             qualified_revision = excluded.qualified_revision, \
             updated_at = excluded.updated_at \
             RETURNING *",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(new.profile_key.clone())
        .bind(new.display_name.clone())
        .bind(SERVICE)
        .bind(new.anthropic_agent_id.clone())
        .bind(new.agent_version.clone())
        .bind(new.environment_id.clone())
        .bind(BETA_VERSION)
        .bind(new.default_model.clone())
        .bind(new.max_cost_cents)
        .bind(new.api_key_secret.to_string())
        .bind(i64::from(new.enabled))
        .bind(i64::from(new.retention_acknowledged))
        .bind(new.qualification.to_string())
        .bind(at)
        .bind(revision)
        .bind(stamp.clone())
        .bind(stamp)
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| {
            let taken = "Another profile is for the same version and environment of this agent";
            constraint_conflict(err, taken.to_owned())
        })?;
        let saved = profile_from(&row)?;
        let mut details = json!({ "model": saved["defaultModel"] });
        for key in [
            "profileKey",
            "service",
            "agentVersion",
            "environmentId",
            "enabled",
            "retentionAcknowledged",
            "defaultMaxListCostCents",
            "qualifiedRevision",
        ] {
            details[key] = saved[key].clone();
        }
        self.log_activity_on(
            &mut tx,
            company,
            "user",
            by,
            "managed_agent_profile.upserted",
            "managed_agent_profile",
            &text(&row, "id")?,
            None,
            None,
            &details,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(saved))
    }
}
