//! Which kinds of adapters are switched off for new agents (P108, plan
//! `docs/plans/parity/p108-adapters.md`; TS `services/adapter-settings.ts`).

use std::collections::BTreeSet;

use paperclip_domain::now;
use serde_json::json;
use sqlx::AnyConnection;

use super::{Store, StoreError, StoreResult, fmt_time, parse_uuid};

const ADAPTERS: &str =
    "SELECT disabled_adapters FROM instance_settings WHERE singleton_key = 'default'";

pub(super) async fn disabled_on(conn: &mut AnyConnection) -> StoreResult<BTreeSet<String>> {
    let kept: Option<String> = sqlx::query_scalar(ADAPTERS).fetch_optional(conn).await?;
    let Some(kept) = kept else {
        return Ok(BTreeSet::new());
    };
    serde_json::from_str(&kept)
        .map_err(|err| StoreError::InvalidData("disabled_adapters".to_owned(), err.to_string()))
}

impl Store {
    pub async fn disabled_adapters(&self) -> StoreResult<BTreeSet<String>> {
        let mut conn = self.pool().acquire().await?;
        disabled_on(&mut conn).await
    }

    /// Switch one off or on, and tell every company. False when it was so
    /// already.
    pub async fn switch_adapter(
        &self,
        adapter: &str,
        is_disabled: bool,
        person: &str,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let mut disabled = disabled_on(&mut tx).await?;
        let is_new = match is_disabled {
            true => disabled.insert(adapter.to_owned()),
            false => disabled.remove(adapter),
        };
        if !is_new {
            return Ok(false);
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO instance_settings (id, singleton_key, default_environment_id, \
               general_json, experimental_json, disabled_adapters, created_at, updated_at) \
             VALUES (1, 'default', NULL, '{}', '{}', ?, ?, ?) \
             ON CONFLICT (singleton_key) DO UPDATE SET \
               disabled_adapters = excluded.disabled_adapters, updated_at = excluded.updated_at",
        )
        .bind(json!(disabled).to_string())
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        let companies: Vec<String> = sqlx::query_scalar("SELECT id FROM companies ORDER BY id")
            .fetch_all(&mut *tx)
            .await?;
        for company in companies {
            self.log_activity_on(
                &mut tx,
                parse_uuid("id", &company)?,
                "user",
                person,
                "instance.adapter.updated",
                "instance_settings",
                "adapter-settings:v1",
                None,
                None,
                &json!({ "adapterType": adapter, "disabled": is_disabled }),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}
