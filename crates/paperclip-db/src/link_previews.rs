//! What linked pages are about, for each person apart: another one may not
//! see the same repositories (P30; TS `services/link-preview-store.ts`).

use std::collections::HashMap;

use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, int, opt_text, text};

/// More of one person are forgotten, the oldest first.
const MOST_KEPT: i64 = 1000;
const KEPT_MS: i64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq)]
pub struct SavedPreview {
    /// None if nothing could be learned.
    pub preview: Option<Value>,
    pub checked_at: i64,
    pub expires_at: i64,
}

impl Store {
    /// What this person saw of these addresses.
    pub async fn link_previews(
        &self,
        company: Uuid,
        viewer: &str,
        urls: &[String],
    ) -> StoreResult<HashMap<String, SavedPreview>> {
        if urls.is_empty() {
            return Ok(HashMap::new());
        }
        let places = vec!["?"; urls.len()].join(", ");
        let sql = format!(
            "SELECT url, preview, checked_at, expires_at FROM link_previews \
             WHERE company_id = ? AND viewer_id = ? AND url IN ({places})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(viewer.to_owned());
        for url in urls {
            query = query.bind(url.clone());
        }
        let rows = query.fetch_all(&self.pool).await?;
        let saved = rows.iter().map(|row| {
            let preview = opt_text(row, "preview")?;
            let preview = preview.map(|preview| serde_json::from_str(&preview));
            let saved = SavedPreview {
                preview: preview.transpose().map_err(|err| {
                    StoreError::InvalidData("link preview".to_owned(), err.to_string())
                })?,
                checked_at: int(row, "checked_at")?,
                expires_at: int(row, "expires_at")?,
            };
            Ok((text(row, "url")?, saved))
        });
        saved.collect()
    }

    /// Keep what was seen, unless something newer is there.
    pub async fn save_link_preview(
        &self,
        company: Uuid,
        viewer: &str,
        url: &str,
        seen: &SavedPreview,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        if !self.sqlite {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext(?)::bigint)")
                .bind(format!("link_previews:{company}:{viewer}"))
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "INSERT INTO link_previews (company_id, viewer_id, url, preview, checked_at, \
             expires_at) VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, viewer_id, url) DO UPDATE SET \
             preview = excluded.preview, checked_at = excluded.checked_at, \
             expires_at = excluded.expires_at \
             WHERE link_previews.checked_at <= excluded.checked_at",
        )
        .bind(company.to_string())
        .bind(viewer.to_owned())
        .bind(url.to_owned())
        .bind(seen.preview.as_ref().map(Value::to_string))
        .bind(seen.checked_at)
        .bind(seen.expires_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM link_previews WHERE company_id = ? AND viewer_id = ? AND expires_at < ?",
        )
        .bind(company.to_string())
        .bind(viewer.to_owned())
        .bind(seen.checked_at - KEPT_MS)
        .execute(&mut *tx)
        .await?;
        let oldest = sqlx::query(
            "SELECT checked_at FROM link_previews WHERE company_id = ? AND viewer_id = ? \
             ORDER BY checked_at DESC LIMIT 1 OFFSET ?",
        )
        .bind(company.to_string())
        .bind(viewer.to_owned())
        .bind(MOST_KEPT)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(oldest) = oldest {
            sqlx::query(
                "DELETE FROM link_previews WHERE company_id = ? AND viewer_id = ? \
                 AND checked_at <= ? AND url <> ?",
            )
            .bind(company.to_string())
            .bind(viewer.to_owned())
            .bind(oldest.try_get::<i64, _>("checked_at")?)
            .bind(url.to_owned())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_of_each_person_are_kept() {
        sqlx::test_block_on(keep_the_newest());
    }

    async fn keep_the_newest() {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("Links", "LNK").await.unwrap().id;
        let seen = |title: &str, checked_at: i64| SavedPreview {
            preview: Some(serde_json::json!({ "title": title })),
            checked_at,
            expires_at: checked_at + 60_000,
        };
        let now = KEPT_MS * 10;
        let save = async |viewer: &str, url: &str, seen: SavedPreview| {
            let saved = store.save_link_preview(company, viewer, url, &seen);
            saved.await.unwrap();
        };
        let url = "u".to_owned();
        let title = async |viewer: &str| {
            let all = store.link_previews(company, viewer, std::slice::from_ref(&url));
            let all = all.await.unwrap();
            all.get(&url)
                .map(|seen| seen.preview.clone().unwrap()["title"].clone())
        };
        save("ann", &url, seen("new", now)).await;
        save("ann", &url, seen("old", now - 1)).await;
        assert_eq!(title("ann").await, Some("new".into()));
        assert_eq!(title("ben").await, None);
        // Not seen for so long that nobody asks for it any more.
        save("ben", &url, seen("old", now)).await;
        save("ben", "v", seen("new", now + KEPT_MS + 60_001)).await;
        assert_eq!(title("ben").await, None);

        for number in 1..=MOST_KEPT {
            save("ann", &format!("u{number}"), seen("more", now + number)).await;
        }
        assert_eq!(title("ann").await, None);
        let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM link_previews")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(kept, MOST_KEPT + 1);
    }
}
