//! Which announcements there were, and who closed them (P28; TS
//! `services/announcements.ts`).

use paperclip_domain::now;
use serde_json::json;
use uuid::Uuid;

use super::{Store, StoreResult, fmt_time};

impl Store {
    /// Note that there was this one: only such can be closed.
    pub async fn note_announcement(&self, id: &str) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO announcement_publications (announcement_id) VALUES (?) \
             ON CONFLICT (announcement_id) DO NOTHING",
        )
        .bind(id.to_owned())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn closed_announcement(&self, user: &str, id: &str) -> StoreResult<bool> {
        let found = sqlx::query(
            "SELECT announcement_id FROM announcement_dismissals \
             WHERE user_id = ? AND announcement_id = ?",
        )
        .bind(user.to_owned())
        .bind(id.to_owned())
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    /// Show it to this person no more. False if there never was such a one.
    pub async fn close_announcement(
        &self,
        user: &str,
        id: &str,
        company: Uuid,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let known = sqlx::query(
            "SELECT announcement_id FROM announcement_publications WHERE announcement_id = ?",
        )
        .bind(id.to_owned())
        .fetch_optional(&mut *tx)
        .await?;
        if known.is_none() {
            return Ok(false);
        }
        let closed = sqlx::query(
            "INSERT INTO announcement_dismissals (user_id, announcement_id, dismissed_at) \
             VALUES (?, ?, ?) ON CONFLICT (user_id, announcement_id) DO NOTHING",
        )
        .bind(user.to_owned())
        .bind(id.to_owned())
        .bind(fmt_time(now()))
        .execute(&mut *tx)
        .await?;
        if closed.rows_affected() > 0 {
            let action = "announcement.dismissed";
            let nothing = json!({});
            self.log_activity_on(
                &mut tx,
                company,
                "user",
                user,
                action,
                "announcement",
                id,
                None,
                None,
                &nothing,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}
