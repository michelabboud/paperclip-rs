//! The GitHub sign-in a project may use for its repositories (P36; TS
//! `project-git-authorization.ts`). Only the person it belongs to can say so,
//! and it holds for the account it was then, not for another one they sign
//! in with later.

use serde_json::Value;
use sqlx::AnyConnection;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, now, opt_text, text};

/// A sign-in somebody can let a project use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnSignIn {
    pub grant_id: String,
    connection_id: Uuid,
    pub connection_name: String,
    pub login: String,
    account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitAuthorization {
    pub grant_id: String,
    pub connection_id: Uuid,
    pub user_id: String,
}

/// The id and login of the GitHub account a grant is for.
fn account_in(tenant: &str) -> Option<(String, String)> {
    let tenant: Value = serde_json::from_str(tenant).ok()?;
    let github = &tenant["github"];
    let id = github["id"].as_str().or(github["userId"].as_str())?;
    let login = github["login"].as_str()?;
    Some((id.to_owned(), login.to_owned()))
}

fn is_github(config: &str) -> bool {
    let config: Value = serde_json::from_str(config).unwrap_or_default();
    config["sourceTemplateKey"] == "github"
}

/// Those of a member who may use credentials, through connections that the
/// whole company has.
async fn own_sign_ins_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    user_id: &str,
) -> StoreResult<Vec<OwnSignIn>> {
    let rows = sqlx::query(
        "SELECT g.id, c.id AS connection_id, g.provider_tenant, c.name, c.config, c.transport_config \
         FROM connection_grants g \
         JOIN tool_connections c ON c.id = g.connection_id AND c.company_id = g.company_id \
         WHERE g.company_id = ? AND g.kind = 'user' AND g.subject_user_id = ? \
           AND g.status = 'active' AND c.status = 'active' AND c.enabled <> 0 \
           AND EXISTS (SELECT 1 FROM tool_connection_installs i \
             WHERE i.company_id = g.company_id AND i.connection_id = c.id \
               AND i.target_type = 'company' AND i.target_id = g.company_id) \
           AND EXISTS (SELECT 1 FROM company_memberships m \
             WHERE m.company_id = g.company_id AND m.principal_type = 'user' \
               AND m.principal_id = g.subject_user_id AND m.status = 'active' \
               AND COALESCE(m.membership_role, '') <> 'viewer') \
         ORDER BY c.name, g.id",
    )
    .bind(company_id.to_string())
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut found = Vec::new();
    for row in &rows {
        let configs = [text(row, "config")?, text(row, "transport_config")?];
        let account = account_in(&text(row, "provider_tenant")?);
        if let Some((account_id, login)) = account
            && configs.iter().any(|config| is_github(config))
        {
            found.push(OwnSignIn {
                grant_id: text(row, "id")?,
                connection_id: super::parse_uuid("id", &text(row, "connection_id")?)?,
                connection_name: text(row, "name")?,
                login,
                account_id,
            });
        }
    }
    Ok(found)
}

/// Somebody signs in anew after they had taken the sign-in back. What they let
/// projects do before is over.
pub(super) async fn forget_consent_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    grant_id: &str,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE projects SET git_authorization_grant_id = NULL, \
         git_authorized_by_user_id = NULL, git_authorized_account_id = NULL \
         WHERE company_id = ? AND git_authorization_grant_id = ?",
    )
    .bind(company_id.to_string())
    .bind(grant_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

impl Store {
    pub async fn own_github_sign_ins(
        &self,
        company_id: Uuid,
        user_id: &str,
    ) -> StoreResult<Vec<OwnSignIn>> {
        let mut conn = self.pool().acquire().await?;
        own_sign_ins_on(&mut conn, company_id, user_id).await
    }

    /// What a project may use, as long as that person could still let it: not
    /// after they left or signed out, nor for another account. An archived one
    /// uses none.
    pub async fn project_git_authorization(
        &self,
        company_id: Uuid,
        project_id: Uuid,
    ) -> StoreResult<Option<GitAuthorization>> {
        let mut conn = self.pool().acquire().await?;
        let row = sqlx::query(
            "SELECT git_authorization_grant_id, git_authorized_by_user_id, \
             git_authorized_account_id FROM projects \
             WHERE id = ? AND company_id = ? AND archived_at IS NULL",
        )
        .bind(project_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let (Some(grant_id), Some(user_id), Some(account_id)) = (
            opt_text(&row, "git_authorization_grant_id")?,
            opt_text(&row, "git_authorized_by_user_id")?,
            opt_text(&row, "git_authorized_account_id")?,
        ) else {
            return Ok(None);
        };
        let own = own_sign_ins_on(&mut conn, company_id, &user_id).await?;
        let holds = |own: &OwnSignIn| own.grant_id == grant_id && own.account_id == account_id;
        Ok(own.into_iter().find(holds).map(|own| GitAuthorization {
            grant_id: own.grant_id,
            connection_id: own.connection_id,
            user_id,
        }))
    }

    /// Let the project use one of this person's own sign-ins. An archived one
    /// starts nothing new.
    pub async fn authorize_project_git(
        &self,
        company_id: Uuid,
        project_id: Uuid,
        user_id: &str,
        grant_id: &str,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let own = own_sign_ins_on(&mut tx, company_id, user_id).await?;
        let Some(own) = own.into_iter().find(|own| own.grant_id == grant_id) else {
            return Err(StoreError::NotFound("sign-in".to_owned()));
        };
        let done = sqlx::query(
            "UPDATE projects SET git_authorization_grant_id = ?, git_authorized_by_user_id = ?, \
             git_authorized_account_id = ?, updated_at = ? \
             WHERE id = ? AND company_id = ? AND archived_at IS NULL",
        )
        .bind(own.grant_id)
        .bind(user_id)
        .bind(own.account_id)
        .bind(fmt_time(now()))
        .bind(project_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "An archived project cannot use a GitHub sign-in".to_owned(),
            ));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whether there was one to be taken back.
    pub async fn withdraw_project_git(
        &self,
        company_id: Uuid,
        project_id: Uuid,
    ) -> StoreResult<bool> {
        let done = sqlx::query(
            "UPDATE projects SET git_authorization_grant_id = NULL, \
             git_authorized_by_user_id = NULL, git_authorized_account_id = NULL, updated_at = ? \
             WHERE id = ? AND company_id = ? AND git_authorization_grant_id IS NOT NULL",
        )
        .bind(fmt_time(now()))
        .bind(project_id.to_string())
        .bind(company_id.to_string())
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }
}
