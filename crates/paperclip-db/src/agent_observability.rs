//! Where a company sends what its agents' programs tell about their runs
//! (P101; TS `services/agent-observability.ts`). What it signs in with there is
//! a secret of the company.

use paperclip_domain::now;
use serde_json::{Value, json};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::{
    NewSecret, SecretRef, SecretRow, Store, StoreResult, fmt_time, int, json_text, new_id,
    opt_text, opt_uuid, parse_uuid, text,
};

/// Who uses that secret, as secrets tell it.
pub const CONSUMER: (&str, &str) = ("system", "company-observability");
/// For what.
pub const HEADERS: &str = "headers";

#[derive(Debug, Clone, PartialEq)]
pub struct Observability {
    pub company: Uuid,
    pub revision: Uuid,
    pub enabled: bool,
    pub destination: Value,
    pub capture: Value,
    pub secret: Option<Uuid>,
    pub header_names: Vec<String>,
    pub last_test: Option<Value>,
    pub updated_at: String,
}

/// What it signs in with from now on.
#[derive(Clone)]
pub enum Credentials {
    Keep,
    Nothing,
    Sealed {
        ciphertext: String,
        value_sha256: String,
        fingerprint_sha256: String,
        names: Vec<String>,
    },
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
        "SELECT revision, enabled, destination, capture, credentials_secret_id, header_names, \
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
        secret: opt_uuid(&row, "credentials_secret_id")?,
        header_names: names.unwrap_or_default(),
        last_test: last_test.and_then(|test| serde_json::from_str(&test).ok()),
        updated_at: text(&row, "updated_at")?,
    }))
}

fn is_usable(secret: &SecretRow) -> bool {
    secret.status == "active" && secret.deleted_at.is_none()
}

async fn forget_on(conn: &mut AnyConnection, company: Uuid, secret: Uuid) -> StoreResult<()> {
    sqlx::query("DELETE FROM company_secrets WHERE id = ? AND company_id = ?")
        .bind(secret.to_string())
        .bind(company.to_string())
        .execute(conn)
        .await?;
    Ok(())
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
        let before = match self.observability(company).await? {
            Some(Observability {
                secret: Some(secret),
                ..
            }) => self.get_secret(secret).await?,
            _ => None,
        };
        // One that was turned off is not turned on again by this.
        let before = before.filter(is_usable).map(|secret| secret.id);
        let mut tx = self.begin_write().await?;
        let had = saved_on(&mut tx, company).await?;
        if had.as_ref().map(|had| had.revision) != new.seen {
            return Ok(None);
        }
        let old = had.as_ref().and_then(|had| had.secret);
        let (secret, names) = match &new.credentials {
            Credentials::Keep => (old, had.map(|had| had.header_names).unwrap_or_default()),
            Credentials::Nothing => (None, Vec::new()),
            Credentials::Sealed {
                ciphertext,
                value_sha256,
                fingerprint_sha256,
                names,
            } => {
                let secret = match old.filter(|old| before == Some(*old)) {
                    Some(secret) => {
                        let person = Some(new.person);
                        Self::rotate_secret_on(
                            &mut tx,
                            secret,
                            ciphertext,
                            value_sha256,
                            fingerprint_sha256,
                            person,
                            None,
                        )
                        .await?;
                        secret
                    }
                    None => {
                        let mark = new_id();
                        let key = mark.simple();
                        let made = NewSecret {
                            company_id: company,
                            name: format!("agent-observability.{mark}"),
                            key: Some(format!("AGENT_OBSERVABILITY_HEADERS_{key}")),
                            scope: "company".to_owned(),
                            ciphertext: ciphertext.clone(),
                            created_by_user_id: Some(new.person.to_owned()),
                            provider: None,
                            description: None,
                            external_ref: None,
                            provider_config_id: None,
                            owner_user_id: None,
                            user_secret_definition_id: None,
                            owner_agent_id: None,
                            owner_project_id: None,
                            owner_plugin_id: None,
                            value_sha256: value_sha256.clone(),
                            fingerprint_sha256: fingerprint_sha256.clone(),
                        };
                        Self::insert_secret_on(&mut tx, &made).await?
                    }
                };
                (Some(secret), names.clone())
            }
        };
        if !matches!(new.credentials, Credentials::Keep) {
            let used = secret.map(|secret_id| SecretRef {
                secret_id,
                config_path: HEADERS.to_owned(),
                version_selector: None,
                required: None,
                label: None,
                projection_class: None,
                projection_allowlist_key: None,
            });
            let (kind, id) = CONSUMER;
            Self::sync_secret_refs_on(&mut tx, company, kind, id, used.as_slice(), true).await?;
        }
        let (revision, stamp) = (new_id(), fmt_time(now()));
        sqlx::query(
            "INSERT INTO company_observability (company_id, revision, enabled, destination, \
             capture, credentials_secret_id, header_names, last_test, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?, ?) \
             ON CONFLICT (company_id) DO UPDATE SET revision = excluded.revision, \
             enabled = excluded.enabled, destination = excluded.destination, \
             capture = excluded.capture, credentials_secret_id = excluded.credentials_secret_id, \
             header_names = excluded.header_names, last_test = NULL, \
             updated_at = excluded.updated_at",
        )
        .bind(company.to_string())
        .bind(revision.to_string())
        .bind(i64::from(new.enabled))
        .bind(new.destination.to_string())
        .bind(new.capture.to_string())
        .bind(secret.map(|id| id.to_string()))
        .bind(json!(names).to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        if let Some(old) = old.filter(|old| secret != Some(*old)) {
            forget_on(&mut tx, company, old).await?;
        }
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
        let Some(had) = had.filter(|had| had.revision == seen) else {
            return Ok(false);
        };
        let (kind, id) = CONSUMER;
        Self::sync_secret_refs_on(&mut tx, company, kind, id, &[], true).await?;
        sqlx::query("DELETE FROM company_observability WHERE company_id = ?")
            .bind(company.to_string())
            .execute(&mut *tx)
            .await?;
        if let Some(secret) = had.secret {
            forget_on(&mut tx, company, secret).await?;
        }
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
