//! The picture an agent shows instead of its character (P31; TS
//! `services/agent-profile-avatar.ts`).

use paperclip_domain::appearance::Appearance;
use paperclip_domain::{AgentStatus, CompanyStatus, now};
use serde_json::json;
use uuid::Uuid;

use super::agent_settings::{SettingsChange, settings_on};
use super::assets::{Asset, Doer, insert_asset_on, require_open_run_on};
use super::{Store, StoreError, StoreResult, fmt_time, opt_text, text};

/// Where they are kept, below their company and before the id of the agent.
pub const AVATARS: &str = "agent-avatars";
const NOT_NOW: &str = "Agent avatar cannot be updated in its current state";

/// Whether an agent that is so can get another picture.
pub fn require_changeable(status: &str) -> StoreResult<()> {
    let kept = [AgentStatus::Terminated, AgentStatus::PendingApproval];
    match kept.iter().any(|kept| kept.as_str() == status) {
        true => Err(StoreError::Conflict(NOT_NOW.to_owned())),
        false => Ok(()),
    }
}

impl Asset {
    /// Whether it was uploaded as the picture of this agent.
    pub fn is_avatar_of(&self, agent: Uuid) -> bool {
        let begin = format!("{}/{AVATARS}/{agent}/", self.company_id);
        self.content_type == "image/png" && self.object_key.starts_with(&begin)
    }
}

impl Store {
    /// Give an agent this picture, or its character back. Returns how it looks
    /// then, and whether that is new: the picture it has already is not noted
    /// again. Earlier ones are kept, as its settings can go back to them.
    pub async fn set_agent_avatar(
        &self,
        (company, agent): (Uuid, Uuid),
        picture: Option<&Asset>,
        by: &Doer,
        change: &SettingsChange,
    ) -> StoreResult<(Appearance, bool)> {
        let mut tx = self.begin_write().await?;
        let lock = if self.sqlite { "" } else { " FOR UPDATE" };
        let sql =
            format!("SELECT status, appearance FROM agents WHERE id = ? AND company_id = ?{lock}");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(agent.to_string())
            .bind(company.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("agent {agent}")))?;
        require_changeable(&text(&row, "status")?)?;
        let status: String = sqlx::query_scalar("SELECT status FROM companies WHERE id = ?")
            .bind(company.to_string())
            .fetch_one(&mut *tx)
            .await?;
        if status != CompanyStatus::Active.as_str() {
            return Err(StoreError::Conflict(NOT_NOW.to_owned()));
        }
        require_open_run_on(&mut tx, company, by, self.sqlite).await?;
        let has = Appearance::of(opt_text(&row, "appearance")?.as_deref(), agent);
        let shown: Option<String> = match has.custom_avatar_asset_id {
            None => None,
            Some(id) => {
                sqlx::query_scalar("SELECT sha256 FROM assets WHERE id = ? AND company_id = ?")
                    .bind(id.to_string())
                    .bind(company.to_string())
                    .fetch_optional(&mut *tx)
                    .await?
            }
        };
        let is_same = match picture {
            Some(picture) => shown.as_ref() == Some(&picture.sha256),
            None => has.custom_avatar_asset_id.is_none(),
        };
        if is_same {
            return Ok((has, false));
        }
        let before = settings_on(&mut tx, agent).await?;
        if let Some(picture) = picture {
            insert_asset_on(&mut tx, picture).await?;
        }
        let next = has.with_picture(picture.map(|picture| picture.id));
        sqlx::query("UPDATE agents SET appearance = ?, updated_at = ? WHERE id = ?")
            .bind(json!(next).to_string())
            .bind(fmt_time(now()))
            .bind(agent.to_string())
            .execute(&mut *tx)
            .await?;
        self.note_settings_on(&mut tx, &before, change).await?;
        self.log_activity_on(
            &mut tx,
            company,
            by.kind,
            &by.id,
            "agent.avatar_updated",
            "agent",
            &agent.to_string(),
            by.agent,
            by.run,
            &json!({
                "assetId": next.custom_avatar_asset_id,
                "byteSize": picture.map_or(0, |picture| picture.byte_size),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok((next, true))
    }
}
