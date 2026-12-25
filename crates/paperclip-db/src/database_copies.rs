//! Copies of the whole database, as it is at one moment (P68).

use std::path::Path;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection};

use super::{Store, StoreError, StoreResult};

impl Store {
    /// How large a copy can get at most, in bytes. None is a database that
    /// this server does not copy.
    pub async fn database_size(&self) -> StoreResult<Option<u64>> {
        if !self.sqlite {
            return Ok(None);
        }
        let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(self.pool())
            .await?;
        let size: i64 = sqlx::query_scalar("PRAGMA page_size")
            .fetch_one(self.pool())
            .await?;
        Ok(u64::try_from(pages.saturating_mul(size)).ok())
    }

    /// Write a copy to a file, which has to be empty or not there. Others go on
    /// reading and writing meanwhile.
    pub async fn copy_database(&self, to: &Path) -> StoreResult<()> {
        let to = to.to_str().ok_or_else(|| {
            StoreError::Conflict("The path of a copy has to be readable as text".to_owned())
        })?;
        sqlx::query("VACUUM INTO ?")
            .bind(to.to_owned())
            .execute(self.pool())
            .await?;
        Ok(())
    }
}

/// Read a copy from front to back. `Err` in the end is what is wrong with it.
pub async fn check_copy(file: &Path) -> StoreResult<Result<(), String>> {
    let options = SqliteConnectOptions::new().filename(file).read_only(true);
    let mut conn = options.connect().await?;
    let told: String = sqlx::query_scalar("PRAGMA quick_check(1)")
        .fetch_one(&mut conn)
        .await?;
    conn.close().await?;
    Ok(if told == "ok" { Ok(()) } else { Err(told) })
}
