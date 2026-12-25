//! What happens to the whole server, told in each company (P69).

use serde_json::Value;

use super::{Store, StoreResult, parse_uuid};

impl Store {
    /// File it in the feed of every company, or of none.
    pub async fn log_in_all_companies(
        &self,
        user: &str,
        action: &str,
        details: &Value,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let companies: Vec<String> = sqlx::query_scalar("SELECT id FROM companies ORDER BY id")
            .fetch_all(&mut *tx)
            .await?;
        for company in companies {
            self.log_activity_on(
                &mut tx,
                parse_uuid("id", &company)?,
                "user",
                user,
                action,
                "instance_settings",
                "default",
                None,
                None,
                details,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
