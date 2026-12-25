//! Copies of the whole database, as it is at one moment (P68).

use std::path::Path;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection};

use super::{Store, StoreError, StoreResult};

const OWN_ID: &str = "SELECT database_id FROM instance_settings WHERE singleton_key = 'default'";

impl Store {
    /// Which database this is. A copy says the same, and one that was made
    /// anew does not.
    pub async fn database_id(&self) -> StoreResult<String> {
        let id: Option<String> = sqlx::query_scalar(OWN_ID).fetch_one(self.pool()).await?;
        if let Some(id) = id {
            return Ok(id);
        }
        // Another server can be doing the same.
        sqlx::query(
            "UPDATE instance_settings SET database_id = ? \
             WHERE singleton_key = 'default' AND database_id IS NULL",
        )
        // All of it is by chance, unlike in other ids, as names have only its
        // beginning.
        .bind(uuid::Uuid::new_v4().simple().to_string())
        .execute(self.pool())
        .await?;
        Ok(sqlx::query_scalar(OWN_ID).fetch_one(self.pool()).await?)
    }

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

/// Read a copy from front to back, and see that it is of the database with this
/// id. `Err` in the end is what is wrong with it.
pub async fn check_copy(file: &Path, id: &str) -> StoreResult<Result<(), String>> {
    let options = SqliteConnectOptions::new().filename(file).read_only(true);
    let mut conn = options.connect().await?;
    let told: String = sqlx::query_scalar("PRAGMA quick_check(1)")
        .fetch_one(&mut conn)
        .await?;
    // An empty file is a whole database for SQLite, and it writes none when the
    // database itself is only in memory.
    let own: Result<Option<String>, _> = sqlx::query_scalar(OWN_ID).fetch_one(&mut conn).await;
    conn.close().await?;
    Ok(match own {
        _ if told != "ok" => Err(told),
        Ok(Some(own)) if own == id => Ok(()),
        Ok(_) => Err("it is of another database".to_owned()),
        Err(err) => Err(format!("it does not say of which database it is: {err}")),
    })
}
