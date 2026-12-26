//! Where a company sends what its agents' programs tell about their runs
//! (P101; TS `services/agent-observability.ts`). What it signs in with there is
//! sealed here, and not among the secrets of the company, which more people read
//! and change.

use paperclip_domain::now;
use serde_json::{Value, json};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::{Store, StoreResult, fmt_time, int, json_text, new_id, opt_text, parse_uuid, text};

/// Who opens it, as the list of opened secrets tells it.
pub const CONSUMER: (&str, &str) = ("system", "company-observability");
/// For what.
pub const HEADERS: &str = "headers";

/// No Debug, as nobody has to see what is sealed.
#[derive(Clone, PartialEq)]
pub struct Observability {
    pub company: Uuid,
    pub revision: Uuid,
    pub enabled: bool,
    pub destination: Value,
    pub capture: Value,
    /// What it signs in with, sealed.
    pub sealed: Option<String>,
    pub header_names: Vec<String>,
    pub last_test: Option<Value>,
    pub updated_at: String,
}

/// What it signs in with from now on.
#[derive(Clone)]
pub enum Credentials {
    Keep,
    Nothing,
    Sealed { value: String, names: Vec<String> },
}

#[derive(Clone)]
pub struct NewObservability<'a> {
    pub company: Uuid,
    pub person: &'a str,
    /// The one that they saw.
    pub seen: Option<Uuid>,
    pub enabled: bool,
    pub destination: &'a Value,
    pub capture: &'a Value,
    pub credentials: Credentials,
}

async fn saved_on(conn: &mut AnyConnection, company: Uuid) -> StoreResult<Option<Observability>> {
    let row = sqlx::query(
        "SELECT revision, enabled, destination, capture, credentials, header_names, \
         last_test, updated_at FROM company_observability WHERE company_id = ?",
    )
    .bind(company.to_string())
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let names = serde_json::from_value(json_text(&row, "header_names").unwrap_or_default());
    let last_test = opt_text(&row, "last_test")?;
    Ok(Some(Observability {
        company,
        revision: parse_uuid("revision", &text(&row, "revision")?)?,
        enabled: int(&row, "enabled")? != 0,
        // Whoever uses them checks them.
        destination: json_text(&row, "destination").unwrap_or_default(),
        capture: json_text(&row, "capture").unwrap_or_default(),
        sealed: opt_text(&row, "credentials")?,
        header_names: names.unwrap_or_default(),
        last_test: last_test.and_then(|test| serde_json::from_str(&test).ok()),
        updated_at: text(&row, "updated_at")?,
    }))
}

impl Store {
    pub async fn observability(&self, company: Uuid) -> StoreResult<Option<Observability>> {
        let mut conn = self.pool().acquire().await?;
        saved_on(&mut conn, company).await
    }

    /// Save it all at once. Nothing when somebody else saved it since.
    pub async fn save_observability(
        &self,
        new: &NewObservability<'_>,
    ) -> StoreResult<Option<Observability>> {
        let company = new.company;
        let mut tx = self.begin_write().await?;
        let had = saved_on(&mut tx, company).await?;
        if had.as_ref().map(|had| had.revision) != new.seen {
            return Ok(None);
        }
        let (sealed, names) = match &new.credentials {
            Credentials::Keep => had
                .map(|had| (had.sealed, had.header_names))
                .unwrap_or_default(),
            Credentials::Nothing => (None, Vec::new()),
            Credentials::Sealed { value, names } => (Some(value.clone()), names.clone()),
        };
        let (revision, stamp) = (new_id(), fmt_time(now()));
        sqlx::query(
            "INSERT INTO company_observability (company_id, revision, enabled, destination, \
             capture, credentials, header_names, last_test, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?, ?) \
             ON CONFLICT (company_id) DO UPDATE SET revision = excluded.revision, \
             enabled = excluded.enabled, destination = excluded.destination, \
             capture = excluded.capture, credentials = excluded.credentials, \
             header_names = excluded.header_names, last_test = NULL, \
             updated_at = excluded.updated_at",
        )
        .bind(company.to_string())
        .bind(revision.to_string())
        .bind(i64::from(new.enabled))
        .bind(new.destination.to_string())
        .bind(new.capture.to_string())
        .bind(sealed)
        .bind(json!(names).to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        let details = json!({
            "revision": revision,
            "enabled": new.enabled,
            "provider": new.destination["provider"],
            "capture": new.capture,
            "headerCount": names.len(),
        });
        self.file_observability_on(&mut tx, (company, new.person), "configured", &details)
            .await?;
        let saved = saved_on(&mut tx, company).await?;
        tx.commit().await?;
        Ok(saved)
    }

    /// Whether it was there as they saw it, and is gone now.
    pub async fn remove_observability(
        &self,
        company: Uuid,
        person: &str,
        seen: Uuid,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let had = saved_on(&mut tx, company).await?;
        if had.is_none_or(|had| had.revision != seen) {
            return Ok(false);
        }
        sqlx::query("DELETE FROM company_observability WHERE company_id = ?")
            .bind(company.to_string())
            .execute(&mut *tx)
            .await?;
        let details = json!({ "revision": seen });
        self.file_observability_on(&mut tx, (company, person), "removed", &details)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Keep what came of a test, unless something else was saved meanwhile.
    pub async fn note_observability_test(
        &self,
        company: Uuid,
        person: &str,
        (revision, receipt): (Uuid, &Value),
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let noted = sqlx::query(
            "UPDATE company_observability SET last_test = ? WHERE company_id = ? AND revision = ?",
        )
        .bind(receipt.to_string())
        .bind(company.to_string())
        .bind(revision.to_string())
        .execute(&mut *tx)
        .await?;
        if noted.rows_affected() == 0 {
            return Ok(false);
        }
        let details = json!({
            "revision": revision,
            "status": receipt["status"],
            "marker": receipt["marker"],
        });
        self.file_observability_on(&mut tx, (company, person), "tested", &details)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn file_observability_on(
        &self,
        conn: &mut AnyConnection,
        (company, person): (Uuid, &str),
        what: &str,
        details: &Value,
    ) -> StoreResult<()> {
        let (action, id) = (format!("agent_observability.{what}"), company.to_string());
        self.log_activity_on(
            conn, company, "user", person, &action, "company", &id, None, None, details,
        )
        .await
    }
}
