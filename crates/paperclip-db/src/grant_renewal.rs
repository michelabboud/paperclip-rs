//! Renewing the sign-in of a connection grant (contract
//! `docs/plans/2026-12-14-github-sign-in-contract.md`, slice 3). Whoever
//! holds the lease of a grant is the only one to send its refresh token,
//! which can be used one time.

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    CompleteGithubSigninSecret, Store, StoreError, StoreResult, fmt_time, now, opt_text, text,
};

const ACCESS: &str = "oauth.access_token";
const REFRESH: &str = "oauth.refresh_token";

/// By whom a sign-in is ended.
#[derive(Debug, Clone, Copy)]
pub enum Ending<'a> {
    /// Whoever has this lease.
    Holder(&'a str),
    /// Nobody renews it, and it is still the one that was read, renewed then.
    AsRead(Option<&'a str>),
}

/// A grant as its renewal needs it. Secrets are encrypted.
#[derive(Clone)]
pub struct GrantToRenew {
    pub id: String,
    pub connection_id: Uuid,
    pub status: String,
    pub access_expires_at: Option<String>,
    pub refresh_expires_at: Option<String>,
    pub refreshed_at: Option<String>,
    pub lease_id: Option<String>,
    pub lease_expires_at: Option<String>,
    /// The settings of its connection.
    pub config: String,
    /// The secrets that are named on its connection.
    pub connection_refs: String,
    /// Which account it is of, and where it is renewed.
    pub provider_tenant: String,
    pub refresh_ciphertext: Option<String>,
}

impl std::fmt::Debug for GrantToRenew {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrantToRenew")
            .field("id", &self.id)
            .field("status", &self.status)
            .field("access_expires_at", &self.access_expires_at)
            .field("refreshed_at", &self.refreshed_at)
            .finish_non_exhaustive()
    }
}

/// What somebody gave for the old refresh token.
#[derive(Debug, Clone)]
pub struct RenewedTokens {
    pub access: CompleteGithubSigninSecret,
    pub refresh: Option<CompleteGithubSigninSecret>,
    pub access_expires_at: Option<String>,
    pub refresh_expires_at: Option<String>,
    /// Without another refresh token, the old one is still good.
    pub keeps_refresh: bool,
    /// What is new about it, under `oauth` of the grant.
    pub about: Option<Map<String, Value>>,
}

impl Store {
    /// Once a typed key took the place of a sign-in on a page, neither the end of
    /// that sign-in nor whose it was says anything of the key. Does nothing while the
    /// grant has the token of such a sign-in.
    pub async fn forget_page_sign_in(&self, company: Uuid, grant: &str) -> StoreResult<()> {
        sqlx::query(
            "UPDATE connection_grants SET access_token_expires_at = NULL, \
               refresh_token_expires_at = NULL, refreshed_at = NULL, refresh_lease_id = NULL, \
               refresh_lease_expires_at = NULL, \
               provider_tenant = CASE WHEN json_extract(provider_tenant, '$.github') IS NULL \
                 AND json_extract(provider_tenant, '$.oauth') IS NULL \
                 THEN provider_tenant ELSE '{}' END \
             WHERE company_id = ? AND id = ? \
               AND credential_secret_refs NOT LIKE '%\"oauth.access_token\"%'",
        )
        .bind(company.to_string())
        .bind(grant)
        .execute(self.pool())
        .await?;
        Ok(())
    }
}

/// The secret a grant names for exactly this path.
fn secret_at(refs: &str, path: &str) -> Option<String> {
    let refs: Value = serde_json::from_str(refs).ok()?;
    let found = refs
        .as_array()?
        .iter()
        .find(|one| one["configPath"] == path);
    found?["secretId"].as_str().map(str::to_owned)
}

impl Store {
    pub async fn grant_to_renew(
        &self,
        company_id: Uuid,
        grant_id: &str,
    ) -> StoreResult<Option<GrantToRenew>> {
        let row = sqlx::query(
            "SELECT g.id, g.connection_id, g.status, g.kind, g.subject_user_id, \
             g.credential_secret_refs, g.access_token_expires_at, g.refresh_token_expires_at, \
             g.refreshed_at, g.refresh_lease_id, g.refresh_lease_expires_at, \
             g.provider_tenant, c.config, c.credential_secret_refs AS connection_refs \
             FROM connection_grants g JOIN tool_connections c \
               ON c.id = g.connection_id AND c.company_id = g.company_id \
             WHERE g.id = ? AND g.company_id = ?",
        )
        .bind(grant_id)
        .bind(company_id.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let personal = text(&row, "kind")? == "user";
        let refs = text(&row, "credential_secret_refs")?;
        // Only one that belongs to whom the grant does.
        let refresh_ciphertext = match secret_at(&refs, REFRESH) {
            Some(id) => {
                sqlx::query_scalar(
                    "SELECT ciphertext FROM company_secrets WHERE id = ? AND company_id = ? \
                     AND deleted_at IS NULL AND status = 'active' AND scope = ? \
                     AND owner_user_id IS ?",
                )
                .bind(id)
                .bind(company_id.to_string())
                .bind(if personal { "user" } else { "company" })
                .bind(opt_text(&row, "subject_user_id")?)
                .fetch_optional(self.pool())
                .await?
            }
            None => None,
        };
        let connection_id = text(&row, "connection_id")?;
        Ok(Some(GrantToRenew {
            id: text(&row, "id")?,
            connection_id: super::parse_uuid("connection_id", &connection_id)?,
            status: text(&row, "status")?,
            access_expires_at: opt_text(&row, "access_token_expires_at")?,
            refresh_expires_at: opt_text(&row, "refresh_token_expires_at")?,
            refreshed_at: opt_text(&row, "refreshed_at")?,
            lease_id: opt_text(&row, "refresh_lease_id")?,
            lease_expires_at: opt_text(&row, "refresh_lease_expires_at")?,
            config: text(&row, "config")?,
            connection_refs: text(&row, "connection_refs")?,
            provider_tenant: text(&row, "provider_tenant")?,
            refresh_ciphertext,
        }))
    }

    /// Be the one that renews this grant, as it was read. `false` when
    /// somebody else is, or it changed.
    pub async fn take_renewal_lease(
        &self,
        company_id: Uuid,
        found: &GrantToRenew,
        lease_id: &str,
        until: &str,
    ) -> StoreResult<bool> {
        let done = sqlx::query(
            "UPDATE connection_grants SET refresh_lease_id = ?, refresh_lease_expires_at = ?, \
             updated_at = ? WHERE id = ? AND company_id = ? AND status = 'active' \
             AND refresh_lease_id IS NULL AND refreshed_at IS ?",
        )
        .bind(lease_id)
        .bind(until)
        .bind(fmt_time(now()))
        .bind(&found.id)
        .bind(company_id.to_string())
        .bind(&found.refreshed_at)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Take the lease of a grant that is about to be removed, also from whoever
    /// renews it: they save nothing then, and end the token they got. So the
    /// token that is saved stays the last one. `Some(true)` when somebody had
    /// it, and may have spent the refresh token; `None` when it is not in use.
    pub async fn hold_grant_for_removal(
        &self,
        company_id: Uuid,
        grant_id: &str,
        lease_id: &str,
        until: &str,
    ) -> StoreResult<Option<bool>> {
        let mut tx = self.begin_write().await?;
        let before = sqlx::query(
            "SELECT refresh_lease_id FROM connection_grants \
             WHERE id = ? AND company_id = ? AND status = 'active'",
        )
        .bind(grant_id)
        .bind(company_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(before) = before else {
            return Ok(None);
        };
        let taken = opt_text(&before, "refresh_lease_id")?.is_some();
        sqlx::query(
            "UPDATE connection_grants SET refresh_lease_id = ?, refresh_lease_expires_at = ?, \
             updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(lease_id)
        .bind(until)
        .bind(fmt_time(now()))
        .bind(grant_id)
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(taken))
    }

    /// The refresh token was not used, so that somebody can try again.
    pub async fn drop_renewal_lease(
        &self,
        company_id: Uuid,
        grant_id: &str,
        lease_id: &str,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE connection_grants SET refresh_lease_id = NULL, \
             refresh_lease_expires_at = NULL, updated_at = ? \
             WHERE id = ? AND company_id = ? AND refresh_lease_id = ?",
        )
        .bind(fmt_time(now()))
        .bind(grant_id)
        .bind(company_id.to_string())
        .bind(lease_id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Keep the new tokens in place of the old ones. `false` when the grant
    /// was removed, or the lease is somebody else's by now: then nothing is
    /// saved.
    pub async fn save_renewed_grant(
        &self,
        company_id: Uuid,
        grant_id: &str,
        lease_id: &str,
        renewed: &RenewedTokens,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT credential_secret_refs, provider_tenant, refresh_token_expires_at \
             FROM connection_grants \
             WHERE id = ? AND company_id = ? AND status = 'active' AND refresh_lease_id = ?",
        )
        .bind(grant_id)
        .bind(company_id.to_string())
        .bind(lease_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let refs = text(&row, "credential_secret_refs")?;
        let missing = |what: &str| StoreError::InvalidData(what.to_owned(), "missing".to_owned());
        let stamp = fmt_time(now());
        let access = secret_at(&refs, ACCESS).ok_or_else(|| missing(ACCESS))?;
        let refresh = secret_at(&refs, REFRESH).ok_or_else(|| missing(REFRESH))?;
        let mut saved = refs.clone();
        let pairs = [
            (access, Some(&renewed.access)),
            (refresh, renewed.refresh.as_ref()),
        ];
        for (id, new) in pairs {
            let version: Option<i64> = sqlx::query_scalar(
                "SELECT version FROM company_secrets \
                 WHERE id = ? AND company_id = ? AND deleted_at IS NULL",
            )
            .bind(&id)
            .bind(company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            let version = version.ok_or_else(|| missing("secret of a grant"))?;
            if let Some(new) = new {
                Self::oauth_new_version_on(&mut tx, &id, version + 1, new, None, &stamp).await?;
                continue;
            }
            if renewed.keeps_refresh {
                continue;
            }
            // The old one is spent.
            let mut left: Value = serde_json::from_str(&refs).unwrap_or(json!([]));
            if let Some(left) = left.as_array_mut() {
                left.retain(|one| one["configPath"] != REFRESH);
            }
            saved = left.to_string();
            let own = Some(grant_id);
            if !Self::oauth_secret_still_referenced_on(&mut tx, company_id, &id, own, None).await? {
                Self::oauth_delete_secret_on(&mut tx, company_id, &id).await?;
            }
        }
        let mut tenant = text(&row, "provider_tenant")?;
        if let Some(about) = &renewed.about {
            let mut told: Value = serde_json::from_str(&tenant).unwrap_or(Value::Null);
            if let Some(oauth) = told["oauth"].as_object_mut() {
                oauth.extend(about.clone());
                tenant = told.to_string();
            }
        }
        let refresh_ends = match renewed.keeps_refresh && renewed.refresh.is_none() {
            true => opt_text(&row, "refresh_token_expires_at")?,
            false => renewed.refresh_expires_at.clone(),
        };
        sqlx::query(
            "UPDATE connection_grants SET credential_secret_refs = ?, provider_tenant = ?, \
             access_token_expires_at = ?, refresh_token_expires_at = ?, refreshed_at = ?, \
             refresh_lease_id = NULL, refresh_lease_expires_at = NULL, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(saved)
        .bind(tenant)
        .bind(&renewed.access_expires_at)
        .bind(refresh_ends)
        .bind(&stamp)
        .bind(&stamp)
        .bind(grant_id)
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Whoever it belongs to has to sign in again. `refused` is that the
    /// app said so, and its tokens go.
    pub async fn end_grant_sign_in(
        &self,
        company_id: Uuid,
        grant_id: &str,
        by: Ending<'_>,
        refused: bool,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        // A new sign-in has the same row, and another time.
        let (sql, value) = match by {
            Ending::Holder(lease) => (
                "SELECT connection_id, credential_secret_refs, provider_tenant \
                 FROM connection_grants \
                 WHERE id = ? AND company_id = ? AND status = 'active' AND refresh_lease_id = ?",
                Some(lease),
            ),
            Ending::AsRead(refreshed_at) => (
                "SELECT connection_id, credential_secret_refs, provider_tenant \
                 FROM connection_grants \
                 WHERE id = ? AND company_id = ? AND status = 'active' \
                 AND refresh_lease_id IS NULL AND refreshed_at IS ?",
                refreshed_at,
            ),
        };
        let row = sqlx::query(sql)
            .bind(grant_id)
            .bind(company_id.to_string())
            .bind(value)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let refs = text(&row, "credential_secret_refs")?;
        let kept = if refused { "[]" } else { refs.as_str() };
        sqlx::query(
            "UPDATE connection_grants SET status = 'needs_reauthorization', \
             credential_secret_refs = ?, refresh_lease_id = NULL, \
             refresh_lease_expires_at = NULL, updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(kept)
        .bind(fmt_time(now()))
        .bind(grant_id)
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        if refused {
            for id in Self::oauth_ref_secret_ids(&refs) {
                let own = Some(grant_id);
                let used =
                    Self::oauth_secret_still_referenced_on(&mut tx, company_id, &id, own, None);
                if !used.await? {
                    Self::oauth_delete_secret_on(&mut tx, company_id, &id).await?;
                }
            }
        }
        let tenant: Value =
            serde_json::from_str(&text(&row, "provider_tenant")?).unwrap_or(Value::Null);
        let (by, provider) = match tenant["oauth"]["provider"].as_str() {
            Some(provider) if !tenant["github"].is_object() => ("sign_in_renewal", provider),
            _ => ("github_renewal", "github"),
        };
        self.log_activity_on(
            &mut tx,
            company_id,
            "system",
            by,
            "tool_connection.reauthorization_required",
            "tool_connection",
            &text(&row, "connection_id")?,
            None,
            None,
            &json!({ "provider": provider, "grantId": grant_id, "refused": refused }),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}
