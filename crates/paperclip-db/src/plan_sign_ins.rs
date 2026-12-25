//! Attempts of people to sign in to a plan of an AI provider (P75; TS
//! `services/local-ai-login.ts`).

use serde_json::Value;
use sqlx::any::AnyRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::ai_connections::{AiSaveOutcome, SaveAiConnection};
use super::{
    Store, StoreError, StoreResult, fmt_time, now, opt_text, parse_time, parse_uuid, text,
};

/// Waits until the person is signed in.
pub const WAITING: &str = "waiting_for_user";
pub const CANCELLED: &str = "cancelled";
pub const TIMED_OUT: &str = "timed_out";
const DONE: &str = "authenticated";

#[derive(Debug, Clone)]
pub struct PlanSignIn {
    pub id: Uuid,
    pub company: Uuid,
    pub person: String,
    pub provider: String,
    pub intent: Value,
    pub environment: Option<String>,
    pub status: String,
    /// The connection and grant that came of it.
    pub saved: Option<(Uuid, Uuid)>,
    pub expires_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
}

impl PlanSignIn {
    fn read(row: &AnyRow) -> StoreResult<Self> {
        let id = |name: &str| -> StoreResult<Option<Uuid>> {
            let id = opt_text(row, name)?;
            id.map(|id| parse_uuid(name, &id)).transpose()
        };
        Ok(Self {
            id: parse_uuid("id", &text(row, "id")?)?,
            company: parse_uuid("company_id", &text(row, "company_id")?)?,
            person: text(row, "user_id")?,
            provider: text(row, "provider")?,
            intent: serde_json::from_str(&text(row, "intent")?)
                .map_err(|err| StoreError::InvalidJson("intent".to_owned(), err.to_string()))?,
            environment: opt_text(row, "environment_id")?,
            status: text(row, "status")?,
            saved: id("connection_id")?.zip(id("grant_id")?),
            expires_at: parse_time("expires_at", &text(row, "expires_at")?)?,
            created_at: parse_time("created_at", &text(row, "created_at")?)?,
        })
    }

    /// Whether somebody can still sign in with it.
    pub fn is_open(&self) -> bool {
        self.status == WAITING && self.expires_at > now()
    }
}

impl Store {
    /// The one that a person has not ended yet, also when its time is up.
    pub async fn waiting_plan_sign_in(
        &self,
        company: Uuid,
        person: &str,
        provider: &str,
    ) -> StoreResult<Option<PlanSignIn>> {
        let row = sqlx::query(
            "SELECT * FROM plan_sign_ins WHERE company_id = ? AND user_id = ? AND provider = ? \
             AND status = 'waiting_for_user'",
        )
        .bind(company.to_string())
        .bind(person)
        .bind(provider)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(PlanSignIn::read).transpose()
    }

    /// Only the person themself finds it.
    pub async fn plan_sign_in(
        &self,
        company: Uuid,
        person: &str,
        id: Uuid,
    ) -> StoreResult<Option<PlanSignIn>> {
        let row = sqlx::query(
            "SELECT * FROM plan_sign_ins WHERE company_id = ? AND user_id = ? AND id = ?",
        )
        .bind(company.to_string())
        .bind(person)
        .bind(id.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(PlanSignIn::read).transpose()
    }

    /// Begin one. None when the person has another one with this provider.
    pub async fn begin_plan_sign_in(
        &self,
        id: Uuid,
        (company, person, provider): (Uuid, &str, &str),
        intent: &Value,
        expires_at: OffsetDateTime,
    ) -> StoreResult<Option<PlanSignIn>> {
        let mut tx = self.begin_write().await?;
        let other: Option<String> = sqlx::query_scalar(
            "SELECT id FROM plan_sign_ins WHERE company_id = ? AND user_id = ? AND provider = ? \
             AND status = 'waiting_for_user'",
        )
        .bind(company.to_string())
        .bind(person)
        .bind(provider)
        .fetch_optional(&mut *tx)
        .await?;
        if other.is_some() {
            return Ok(None);
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO plan_sign_ins (id, company_id, user_id, provider, intent, \
             environment_id, expires_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, (SELECT MIN(id) FROM environments WHERE driver = 'local' \
             AND status = 'active'), ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company.to_string())
        .bind(person)
        .bind(provider)
        .bind(intent.to_string())
        .bind(fmt_time(expires_at))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query("SELECT * FROM plan_sign_ins WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let begun = PlanSignIn::read(&row)?;
        tx.commit().await?;
        Ok(Some(begun))
    }

    /// End one that waits. False when it has ended already.
    pub async fn end_plan_sign_in(&self, id: Uuid, status: &str) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let ended = sqlx::query(
            "UPDATE plan_sign_ins SET status = ?, finished_at = ?, updated_at = ? \
             WHERE id = ? AND status = 'waiting_for_user'",
        )
        .bind(status)
        .bind(&stamp)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ended.rows_affected() > 0)
    }

    /// Some whose time is up.
    pub async fn late_plan_sign_ins(&self, most: i64) -> StoreResult<Vec<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM plan_sign_ins WHERE status = 'waiting_for_user' AND expires_at <= ? \
             ORDER BY expires_at LIMIT ?",
        )
        .bind(fmt_time(now()))
        .bind(most)
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// Whether this one has not ended yet. None when it is not known.
    pub async fn plan_sign_in_waits(&self, id: Uuid) -> StoreResult<Option<bool>> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM plan_sign_ins WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(self.pool())
                .await?;
        Ok(status.map(|status| status == WAITING))
    }

    /// Save the account that somebody signed in to, and end the attempt with
    /// it. One that is saved already tells what came of it. None when it was
    /// ended otherwise, or its time is up.
    pub async fn save_plan_sign_in(
        &self,
        id: Uuid,
        account: &SaveAiConnection,
    ) -> StoreResult<Option<AiSaveOutcome>> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT * FROM plan_sign_ins WHERE company_id = ? AND user_id = ? AND id = ?",
        )
        .bind(account.company_id.to_string())
        .bind(&account.user_id)
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let found = row.as_ref().map(PlanSignIn::read).transpose()?;
        let Some(found) = found else {
            return Ok(None);
        };
        if let Some((connection_id, grant_id)) = found.saved {
            return Ok(Some(AiSaveOutcome::Saved {
                connection_id,
                grant_id,
            }));
        }
        if !found.is_open() {
            return Ok(None);
        }
        let saved = self.save_ai_connection_on(&mut tx, account).await?;
        let (connection_id, grant_id) = match saved {
            Ok(saved) => saved,
            Err(refusal) => {
                tx.rollback().await?;
                return Ok(Some(AiSaveOutcome::Refused(refusal)));
            }
        };
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE plan_sign_ins SET status = ?, connection_id = ?, grant_id = ?, \
             finished_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(DONE)
        .bind(connection_id.to_string())
        .bind(grant_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(AiSaveOutcome::Saved {
            connection_id,
            grant_id,
        }))
    }
}
