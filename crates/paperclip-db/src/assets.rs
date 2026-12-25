//! Uploaded files, and the logo of a company, which is one of them (W2-06,
//! P27; TS `services/assets.ts`, `services/companies.ts`). What is in them is
//! kept elsewhere, under their key.

use std::collections::HashMap;

use paperclip_domain::{new_id, now};
use serde::Serialize;
use serde_json::Value;
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, int, opt_text, parse_uuid, text};

const COLUMNS: &str = "id, company_id, provider, object_key, content_type, byte_size, sha256, \
                       original_filename, created_by_agent_id, created_by_user_id, created_at, \
                       updated_at";

/// Where logos are kept, below their company.
pub const LOGOS: &str = "assets/companies";
pub const NO_LOGO: &str = "A company logo is a picture of its own; upload a logo asset";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    #[serde(rename = "assetId")]
    pub id: Uuid,
    pub company_id: Uuid,
    pub provider: String,
    pub object_key: String,
    pub content_type: String,
    pub byte_size: i64,
    pub sha256: String,
    pub original_filename: Option<String>,
    pub created_by_agent_id: Option<String>,
    pub created_by_user_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Who does something, for the activity log.
#[derive(Debug, Clone)]
pub struct Doer {
    pub kind: &'static str,
    pub id: String,
    pub agent: Option<Uuid>,
    pub run: Option<Uuid>,
}

/// What is to change of how a company shows itself.
#[derive(Debug, Clone, Default)]
pub struct Branding {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub logo: Option<Option<Uuid>>,
}

pub(super) fn asset_from(row: &AnyRow) -> StoreResult<Asset> {
    Ok(Asset {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        provider: text(row, "provider")?,
        object_key: text(row, "object_key")?,
        content_type: text(row, "content_type")?,
        byte_size: int(row, "byte_size")?,
        sha256: text(row, "sha256")?,
        original_filename: opt_text(row, "original_filename")?,
        created_by_agent_id: opt_text(row, "created_by_agent_id")?,
        created_by_user_id: opt_text(row, "created_by_user_id")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

pub(super) async fn insert_asset_on(conn: &mut AnyConnection, asset: &Asset) -> StoreResult<()> {
    let sql = format!("INSERT INTO assets ({COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(asset.id.to_string())
        .bind(asset.company_id.to_string())
        .bind(asset.provider.clone())
        .bind(asset.object_key.clone())
        .bind(asset.content_type.clone())
        .bind(asset.byte_size)
        .bind(asset.sha256.clone())
        .bind(asset.original_filename.clone())
        .bind(asset.created_by_agent_id.clone())
        .bind(asset.created_by_user_id.clone())
        .bind(asset.created_at.clone())
        .bind(asset.updated_at.clone())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn asset_on(conn: &mut AnyConnection, id: &str) -> StoreResult<Option<Asset>> {
    let sql = format!("SELECT {COLUMNS} FROM assets WHERE id = ?");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id.to_owned())
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(asset_from).transpose()
}

async fn is_attached_on(conn: &mut AnyConnection, id: &str) -> StoreResult<bool> {
    let found = sqlx::query(
        "SELECT id FROM issue_attachments WHERE asset_id = ? \
         UNION ALL SELECT id FROM case_attachments WHERE asset_id = ?",
    )
    .bind(id.to_owned())
    .bind(id.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// Whatever took long, a run that was cancelled meanwhile writes nothing more.
pub(super) async fn require_open_run_on(
    conn: &mut AnyConnection,
    company: Uuid,
    by: &Doer,
    is_sqlite: bool,
) -> StoreResult<()> {
    let Some(run) = by.run else {
        return Ok(());
    };
    let lock = if is_sqlite { "" } else { " FOR SHARE" };
    let sql = format!(
        "SELECT status FROM heartbeat_runs WHERE id = ? AND company_id = ? AND agent_id = ?{lock}"
    );
    let status: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(run.to_string())
        .bind(company.to_string())
        .bind(by.agent.map(|agent| agent.to_string()))
        .fetch_optional(&mut *conn)
        .await?;
    if status.is_none_or(|status| status == "cancelled") {
        return Err(StoreError::Conflict("This run was cancelled".to_owned()));
    }
    Ok(())
}

impl Asset {
    /// Whether it was uploaded as a logo. All may see one, and it is deleted
    /// with the next, so no other file can be one.
    pub fn is_logo(&self) -> bool {
        let begin = format!("{}/{LOGOS}/", self.company_id);
        self.content_type.starts_with("image/") && self.object_key.starts_with(&begin)
    }
}

impl Store {
    /// Note a file that was kept, with a word on it in the activity log.
    pub async fn create_asset(&self, asset: &Asset, by: &Doer, details: &Value) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        insert_asset_on(&mut tx, asset).await?;
        self.log_activity_on(
            &mut tx,
            asset.company_id,
            by.kind,
            &by.id,
            "asset.created",
            "asset",
            &asset.id.to_string(),
            by.agent,
            by.run,
            details,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn asset(&self, id: Uuid) -> StoreResult<Option<Asset>> {
        let mut conn = self.pool.acquire().await?;
        asset_on(&mut conn, &id.to_string()).await
    }

    /// The files that are the logos of companies.
    pub async fn company_logos(&self) -> StoreResult<HashMap<Uuid, Uuid>> {
        let rows = sqlx::query("SELECT company_id, asset_id FROM company_logos")
            .fetch_all(self.pool())
            .await?;
        let pair = |row: &AnyRow| {
            Ok((
                parse_uuid("company_id", &text(row, "company_id")?)?,
                parse_uuid("asset_id", &text(row, "asset_id")?)?,
            ))
        };
        rows.iter().map(pair).collect()
    }

    pub async fn company_logo(&self, company: Uuid) -> StoreResult<Option<Asset>> {
        let columns = COLUMNS.replace(", ", ", a.");
        let sql = format!(
            "SELECT a.{columns} FROM company_logos l JOIN assets a \
             ON a.id = l.asset_id AND a.company_id = l.company_id WHERE l.company_id = ?"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(asset_from).transpose()
    }

    /// Change how a company shows itself. The logo it had before is gone then,
    /// and returned, as its file is to be removed too.
    pub async fn rebrand_company(
        &self,
        company: Uuid,
        change: &Branding,
        by: &Doer,
        details: &Value,
    ) -> StoreResult<Option<Asset>> {
        let id = company.to_string();
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let changed = sqlx::query(
            "UPDATE companies SET name = COALESCE(?, name), \
               description = CASE WHEN ? = 1 THEN ? ELSE description END, updated_at = ? \
             WHERE id = ?",
        )
        .bind(change.name.clone())
        .bind(i64::from(change.description.is_some()))
        .bind(change.description.clone().flatten())
        .bind(stamp.clone())
        .bind(id.clone())
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("company {company}")));
        }
        let mut gone = None;
        if let Some(logo) = change.logo {
            let logo = logo.map(|logo| logo.to_string());
            let before: Option<String> =
                sqlx::query_scalar("SELECT asset_id FROM company_logos WHERE company_id = ?")
                    .bind(id.clone())
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(logo) = &logo {
                let asset = asset_on(&mut tx, logo).await?;
                let asset = asset.filter(|asset| asset.company_id == company);
                let asset = asset.ok_or_else(|| StoreError::NotFound(format!("asset {logo}")))?;
                if !asset.is_logo() || is_attached_on(&mut tx, logo).await? {
                    return Err(StoreError::Conflict(NO_LOGO.to_owned()));
                }
            }
            if before != logo {
                sqlx::query("DELETE FROM company_logos WHERE company_id = ?")
                    .bind(id.clone())
                    .execute(&mut *tx)
                    .await?;
                if let Some(logo) = logo {
                    sqlx::query(
                        "INSERT INTO company_logos (id, company_id, asset_id, created_at, \
                         updated_at) VALUES (?, ?, ?, ?, ?)",
                    )
                    .bind(new_id().to_string())
                    .bind(id.clone())
                    .bind(logo)
                    .bind(stamp.clone())
                    .bind(stamp)
                    .execute(&mut *tx)
                    .await?;
                }
                if let Some(before) = before
                    && !is_attached_on(&mut tx, &before).await?
                {
                    gone = asset_on(&mut tx, &before).await?;
                    gone = gone.filter(Asset::is_logo);
                    if gone.is_some() {
                        sqlx::query("DELETE FROM assets WHERE id = ?")
                            .bind(before)
                            .execute(&mut *tx)
                            .await?;
                    }
                }
            }
        }
        self.log_activity_on(
            &mut tx,
            company,
            by.kind,
            &by.id,
            "company.branding_updated",
            "company",
            &id,
            by.agent,
            by.run,
            details,
        )
        .await?;
        tx.commit().await?;
        Ok(gone)
    }
}
