//! Packages that come in parts (P81; TS `services/company-transfer-runs.ts`).
//!
//! `running` takes parts. `applying` is held by the one import that reads them,
//! which ends it in the same change that writes the company: when the server is
//! killed meanwhile, either both are there or none. `failed` can be tried again
//! with its parts. `completed` and `cancelled` are over.

use sqlx::any::AnyRow;
use sqlx::{AnyConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, fmt_time, new_id, now, opt_text, parse_time, parse_uuid, text,
};

pub const RUNNING: &str = "running";
pub const APPLYING: &str = "applying";
pub const COMPLETED: &str = "completed";
pub const FAILED: &str = "failed";
pub const CANCELLED: &str = "cancelled";

/// As many as go into one statement.
const PARTS_AT_ONCE: usize = 100;

/// One part of a zip file, as somebody says that it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferPart {
    pub bytes: i64,
    pub sha256: String,
    /// It came, and was as it was said to be.
    pub is_here: bool,
}

/// A package that somebody is about to upload.
#[derive(Debug, Clone, Copy)]
pub struct Declared<'a> {
    pub person: &'a str,
    pub content_key: &'a str,
    pub zip_sha256: &'a str,
    pub total_bytes: i64,
    pub parts: &'a [TransferPart],
}

#[derive(Debug, Clone)]
pub struct ImportTransfer {
    pub id: Uuid,
    pub zip_sha256: String,
    pub total_bytes: i64,
    pub part_count: i64,
    pub status: String,
    pub company: Option<Uuid>,
    pub updated_at: OffsetDateTime,
    /// None when it is over.
    pub parts: Vec<TransferPart>,
}

impl ImportTransfer {
    fn read(row: &AnyRow) -> StoreResult<Self> {
        let company = opt_text(row, "company_id")?;
        let company = company.map(|id| parse_uuid("company_id", &id));
        Ok(Self {
            id: parse_uuid("id", &text(row, "id")?)?,
            zip_sha256: text(row, "zip_sha256")?,
            total_bytes: row.try_get("total_bytes")?,
            part_count: row.try_get("part_count")?,
            status: text(row, "status")?,
            company: company.transpose()?,
            updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
            parts: Vec::new(),
        })
    }
}

async fn end_on(
    conn: &mut AnyConnection,
    ids: &[String],
    (status, error): (&str, Option<&str>),
    stamp: &str,
) -> StoreResult<()> {
    for id in ids {
        sqlx::query(
            "UPDATE import_transfers SET status = ?, error = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status.to_owned())
        .bind(error.map(str::to_owned))
        .bind(stamp.to_owned())
        .bind(id.clone())
        .execute(&mut *conn)
        .await?;
        sqlx::query("DELETE FROM import_transfer_parts WHERE transfer_id = ?")
            .bind(id.clone())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// End one together with what it brought in.
pub(crate) async fn complete_on(
    conn: &mut AnyConnection,
    id: Uuid,
    company: Uuid,
) -> StoreResult<()> {
    let id = id.to_string();
    let claimed = sqlx::query(
        "UPDATE import_transfers SET company_id = ? WHERE id = ? AND status = 'applying'",
    )
    .bind(company.to_string())
    .bind(id.clone())
    .execute(&mut *conn)
    .await?;
    if claimed.rows_affected() != 1 {
        return Err(StoreError::Conflict(
            "the upload is not being brought in any more".to_owned(),
        ));
    }
    end_on(conn, &[id], (COMPLETED, None), &fmt_time(now())).await
}

fn ids_of(rows: &[AnyRow]) -> StoreResult<Vec<String>> {
    rows.iter().map(|row| text(row, "id")).collect()
}

fn uuids(ids: &[String]) -> StoreResult<Vec<Uuid>> {
    ids.iter().map(|id| parse_uuid("id", id)).collect()
}

impl Store {
    /// The upload of a person for just this package: the one that is there, or a
    /// new one. One that is completed counts as long as its company is there.
    /// Of a person's others only the latest stay open, at most `most` with this
    /// one. Gives back those that had to go, too.
    pub async fn declare_import_transfer(
        &self,
        declared: &Declared<'_>,
        most: usize,
    ) -> StoreResult<(Uuid, Vec<Uuid>)> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let known: Option<AnyRow> = sqlx::query(
            "SELECT id, status FROM import_transfers WHERE person = ? AND content_key = ? \
             AND (status IN ('running', 'applying', 'failed') \
               OR (status = 'completed' AND EXISTS (SELECT 1 FROM companies c \
                 WHERE c.id = import_transfers.company_id AND c.status <> 'archived'))) \
             ORDER BY CASE status WHEN 'completed' THEN 1 ELSE 0 END, created_at DESC, id LIMIT 1",
        )
        .bind(declared.person.to_owned())
        .bind(declared.content_key.to_owned())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = known {
            let (id, status) = (text(&row, "id")?, text(&row, "status")?);
            if status == RUNNING || status == FAILED {
                sqlx::query(
                    "UPDATE import_transfers SET status = 'running', error = NULL, \
                     updated_at = ? WHERE id = ?",
                )
                .bind(stamp)
                .bind(id.clone())
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            return Ok((parse_uuid("id", &id)?, Vec::new()));
        }
        let rows = sqlx::query(
            "SELECT id FROM import_transfers WHERE person = ? AND status IN ('running', 'failed') \
             ORDER BY updated_at DESC, id",
        )
        .bind(declared.person.to_owned())
        .fetch_all(&mut *tx)
        .await?;
        let open = ids_of(&rows)?;
        let old = open.get(most.saturating_sub(1)..).unwrap_or_default();
        let why = Some("the same person began other uploads");
        end_on(&mut tx, old, (CANCELLED, why), &stamp).await?;
        let gone = uuids(old)?;

        let id = new_id();
        let count = i64::try_from(declared.parts.len()).unwrap_or(i64::MAX);
        sqlx::query(
            "INSERT INTO import_transfers (id, person, content_key, zip_sha256, total_bytes, \
             part_count, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'running', ?, ?)",
        )
        .bind(id.to_string())
        .bind(declared.person.to_owned())
        .bind(declared.content_key.to_owned())
        .bind(declared.zip_sha256.to_owned())
        .bind(declared.total_bytes)
        .bind(count)
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        let mut position = 0_i64;
        for some in declared.parts.chunks(PARTS_AT_ONCE) {
            let rows = vec!["(?, ?, ?, ?)"; some.len()].join(", ");
            let sql = format!(
                "INSERT INTO import_transfer_parts (transfer_id, position, byte_size, sha256) \
                 VALUES {rows}"
            );
            let mut insert = sqlx::query(sqlx::AssertSqlSafe(sql));
            for part in some {
                insert = insert
                    .bind(id.to_string())
                    .bind(position)
                    .bind(part.bytes)
                    .bind(part.sha256.clone());
                position += 1;
            }
            insert.execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok((id, gone))
    }

    /// Only the person themself finds it.
    pub async fn import_transfer(
        &self,
        person: &str,
        id: Uuid,
    ) -> StoreResult<Option<ImportTransfer>> {
        let row = sqlx::query("SELECT * FROM import_transfers WHERE id = ? AND person = ?")
            .bind(id.to_string())
            .bind(person.to_owned())
            .fetch_optional(self.pool())
            .await?;
        let Some(mut found) = row.as_ref().map(ImportTransfer::read).transpose()? else {
            return Ok(None);
        };
        let parts = sqlx::query(
            "SELECT byte_size, sha256, is_here FROM import_transfer_parts \
             WHERE transfer_id = ? ORDER BY position",
        )
        .bind(id.to_string())
        .fetch_all(self.pool())
        .await?;
        let read = |row: &AnyRow| -> StoreResult<TransferPart> {
            let is_here: i64 = row.try_get("is_here")?;
            Ok(TransferPart {
                bytes: row.try_get("byte_size")?,
                sha256: text(row, "sha256")?,
                is_here: is_here != 0,
            })
        };
        found.parts = parts.iter().map(read).collect::<StoreResult<_>>()?;
        Ok(Some(found))
    }

    /// Say that somebody is still at it. False when it takes no parts any more.
    pub async fn touch_import_transfer(&self, id: Uuid) -> StoreResult<bool> {
        let touched = sqlx::query(
            "UPDATE import_transfers SET updated_at = ? WHERE id = ? AND status = 'running'",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(touched.rows_affected() == 1)
    }

    /// Say that a part came. False when it takes no parts any more.
    pub async fn part_of_import_came(&self, id: Uuid, position: i64) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let touched = sqlx::query(
            "UPDATE import_transfers SET updated_at = ? WHERE id = ? AND status = 'running'",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        if touched.rows_affected() != 1 {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE import_transfer_parts SET is_here = 1 WHERE transfer_id = ? AND position = ?",
        )
        .bind(id.to_string())
        .bind(position)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Take it for an import. Of two at the same time only one gets it.
    pub async fn claim_import_transfer(&self, id: Uuid) -> StoreResult<bool> {
        let claimed = sqlx::query(
            "UPDATE import_transfers SET status = 'applying', error = NULL, updated_at = ? \
             WHERE id = ? AND status IN ('running', 'failed')",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(claimed.rows_affected() == 1)
    }

    /// Give it back after an import that brought nothing in. One that did is over
    /// and stays so.
    pub async fn release_import_transfer(&self, id: Uuid, why: &str) -> StoreResult<()> {
        sqlx::query(
            "UPDATE import_transfers SET status = 'failed', error = ?, updated_at = ? \
             WHERE id = ? AND status = 'applying'",
        )
        .bind(why.to_owned())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Its parts together are not what they should be, so that all are needed
    /// again.
    pub async fn empty_import_transfer(&self, id: Uuid) -> StoreResult<()> {
        sqlx::query("UPDATE import_transfer_parts SET is_here = 0 WHERE transfer_id = ?")
            .bind(id.to_string())
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Those that an import holds, or held when it ended all at once, and since
    /// when.
    pub async fn applying_import_transfers(&self) -> StoreResult<Vec<(Uuid, String)>> {
        let rows =
            sqlx::query("SELECT id, updated_at FROM import_transfers WHERE status = 'applying'")
                .fetch_all(self.pool())
                .await?;
        let read = |row: &AnyRow| {
            Ok((
                parse_uuid("id", &text(row, "id")?)?,
                text(row, "updated_at")?,
            ))
        };
        rows.iter().map(read).collect()
    }

    /// Give back one whose import is gone. Not when another took it since then.
    pub async fn release_left_import_transfer(&self, id: Uuid, since: &str) -> StoreResult<bool> {
        let released = sqlx::query(
            "UPDATE import_transfers SET status = 'failed', updated_at = ?, \
             error = 'the import ended before it was done' \
             WHERE id = ? AND status = 'applying' AND updated_at = ?",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .bind(since.to_owned())
        .execute(self.pool())
        .await?;
        Ok(released.rows_affected() == 1)
    }

    /// Forget those that ended before then without bringing anything in.
    pub async fn forget_import_transfers(&self, before: OffsetDateTime) -> StoreResult<u64> {
        let gone = sqlx::query(
            "DELETE FROM import_transfers WHERE status = 'cancelled' AND updated_at < ?",
        )
        .bind(fmt_time(before))
        .execute(self.pool())
        .await?;
        Ok(gone.rows_affected())
    }

    /// End those that nobody went on with since then.
    pub async fn cancel_idle_import_transfers(&self, since: OffsetDateTime) -> StoreResult<u64> {
        let mut tx = self.begin_write().await?;
        let rows = sqlx::query(
            "SELECT id FROM import_transfers WHERE status IN ('running', 'failed') \
             AND updated_at < ?",
        )
        .bind(fmt_time(since))
        .fetch_all(&mut *tx)
        .await?;
        let idle = ids_of(&rows)?;
        let why = Some("nobody went on with it for a day");
        end_on(&mut tx, &idle, (CANCELLED, why), &fmt_time(now())).await?;
        tx.commit().await?;
        Ok(u64::try_from(idle.len()).unwrap_or(u64::MAX))
    }

    /// Those whose parts may still be needed.
    pub async fn open_import_transfers(&self) -> StoreResult<Vec<Uuid>> {
        let rows = sqlx::query(
            "SELECT id FROM import_transfers WHERE status IN ('running', 'applying', 'failed')",
        )
        .fetch_all(self.pool())
        .await?;
        uuids(&ids_of(&rows)?)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::new_companies::{Brought, NewCompany};
    use crate::resource_visibility::ReadScope;

    fn part(sha256: &str) -> TransferPart {
        TransferPart {
            bytes: 3,
            sha256: sha256.to_owned(),
            is_here: false,
        }
    }

    async fn begins(store: &Store, person: &str, key: &str) -> (Uuid, Vec<Uuid>) {
        let parts = vec![part("a"); PARTS_AT_ONCE + 1];
        let declared = Declared {
            person,
            content_key: key,
            zip_sha256: "z",
            total_bytes: 3,
            parts: &parts,
        };
        store.declare_import_transfer(&declared, 2).await.unwrap()
    }

    async fn status(store: &Store, id: Uuid) -> String {
        let found = store.import_transfer("ann", id).await.unwrap();
        found.unwrap().status
    }

    #[test]
    fn the_same_package_goes_on_where_it_stopped() {
        sqlx::test_block_on(goes_on());
    }

    async fn goes_on() {
        let store = Store::connect_memory().await.unwrap();
        let (id, gone) = begins(&store, "ann", "one").await;
        assert!(gone.is_empty());
        assert!(store.part_of_import_came(id, 100).await.unwrap());
        assert_eq!(begins(&store, "ann", "one").await.0, id);
        assert_ne!(begins(&store, "ben", "one").await.0, id);
        assert!(store.import_transfer("ben", id).await.unwrap().is_none());
        let found = store.import_transfer("ann", id).await.unwrap().unwrap();
        let here = found.parts.iter().filter(|part| part.is_here).count();
        assert_eq!((found.parts.len(), here), (101, 1));
        assert!(found.parts[100].is_here);

        // A third one takes the place of the one that is longest untouched.
        let (two, _) = begins(&store, "ann", "two").await;
        sqlx::query("UPDATE import_transfers SET updated_at = ? WHERE id = ?")
            .bind(fmt_time(now() - time::Duration::minutes(1)))
            .bind(two.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        assert!(store.touch_import_transfer(id).await.unwrap());
        let (_, gone) = begins(&store, "ann", "three").await;
        assert_eq!(gone, [two]);
        assert_eq!(status(&store, gone[0]).await, CANCELLED);
        assert!(!store.part_of_import_came(gone[0], 0).await.unwrap());

        let later = now() + time::Duration::minutes(1);
        assert_eq!(store.cancel_idle_import_transfers(later).await.unwrap(), 3);
        assert!(store.open_import_transfers().await.unwrap().is_empty());
        let (new, _) = begins(&store, "ann", "one").await;
        assert_ne!(new, id);
        assert_eq!(store.forget_import_transfers(later).await.unwrap(), 4);
        assert_eq!(store.open_import_transfers().await.unwrap(), [new]);
    }

    #[test]
    fn it_is_over_together_with_what_it_brought() {
        sqlx::test_block_on(is_over());
    }

    async fn is_over() {
        let store = Store::connect_memory().await.unwrap();
        let (id, _) = begins(&store, "ann", "one").await;
        let none = BTreeMap::new();
        let brings = async || {
            let new = NewCompany {
                id: Uuid::new_v4(),
                name: "Moon",
                description: None,
                needs_approval: false,
                owner: "ann",
                rights: &[],
            };
            let brought = Brought {
                agents: &[],
                projects: &[],
                goals: &[],
                issues: &[],
                skills: &[],
                parts: None,
                ciphertexts: &none,
                transfer: Some(id),
            };
            let scope = ReadScope::System;
            let made = store.import_new_company(&new, &scope, &brought).await;
            made.map(|_| new.id)
        };
        // Nobody holds it.
        assert!(brings().await.is_err());
        assert!(store.list_companies().await.unwrap().is_empty());
        assert!(store.claim_import_transfer(id).await.unwrap());
        assert!(!store.claim_import_transfer(id).await.unwrap());
        assert!(!store.touch_import_transfer(id).await.unwrap());
        let later = now() + time::Duration::minutes(1);
        assert_eq!(store.cancel_idle_import_transfers(later).await.unwrap(), 0);
        // Its import ends without a word.
        let left = store.applying_import_transfers().await.unwrap();
        assert_eq!((left.len(), left[0].0), (1, id));
        let release = async |since: &str| store.release_left_import_transfer(id, since).await;
        assert!(!release("before").await.unwrap());
        assert!(release(&left[0].1).await.unwrap());
        assert!(store.applying_import_transfers().await.unwrap().is_empty());
        assert_eq!(status(&store, id).await, FAILED);
        assert!(store.claim_import_transfer(id).await.unwrap());
        let company = brings().await.unwrap();
        store.release_import_transfer(id, "late").await.unwrap();
        let found = store.import_transfer("ann", id).await.unwrap().unwrap();
        assert_eq!(
            (found.status.as_str(), found.company),
            (COMPLETED, Some(company))
        );
        assert!(found.parts.is_empty());
        assert_eq!(begins(&store, "ann", "one").await.0, id);
        // Without its company it may come once more.
        store.archive_company(company).await.unwrap();
        assert_ne!(begins(&store, "ann", "one").await.0, id);
    }
}
