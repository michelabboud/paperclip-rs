//! Signing in to an app on its own page (P129, plan
//! `docs/plans/parity/p129-app-sign-in.md`): what a connection remembers of its
//! client, and the tokens that somebody got.

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    CompleteGithubSigninSecret, Store, StoreError, StoreResult, fmt_time, new_id, now, opt_text,
    text,
};

const ACCESS: &str = "oauth.access_token";
const REFRESH: &str = "oauth.refresh_token";
const CLIENT_SECRET: &str = "oauth.client_secret";

/// What a connection remembers of how somebody signs in on it.
#[derive(Debug, Clone, Copy)]
pub struct SignInSettings<'a> {
    /// Where the connection has to lead, still.
    pub address: Option<&'a str>,
    /// Goes over what is there under these names.
    pub oauth: &'a Map<String, Value>,
    /// The secret of the client: another one, none any more, or as it is.
    pub client_secret: Option<Option<&'a Value>>,
}

/// A sign-in that is to be saved. Secrets are encrypted.
#[derive(Debug, Clone)]
pub struct AppSignIn {
    pub company_id: Uuid,
    pub connection_id: Uuid,
    /// Whoever signed in.
    pub person: String,
    /// `user`, `agent` or `organization`: whose sign-in it is.
    pub kind: &'static str,
    pub agent: Option<String>,
    /// As the connection was when it began, and has to be still.
    pub credential_policy: String,
    pub address: Option<String>,
    pub access: CompleteGithubSigninSecret,
    pub refresh: Option<CompleteGithubSigninSecret>,
    pub access_ends: Option<String>,
    /// What is known about it, under `oauth` of the grant.
    pub about: Value,
    /// The same for the connection.
    pub settings: Map<String, Value>,
}

fn object(text: &str) -> Value {
    let read: Option<Value> = serde_json::from_str(text).ok();
    read.filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn with_oauth(config: &str, set: &Map<String, Value>) -> String {
    let mut config = object(config);
    if !config["oauth"].is_object() {
        config["oauth"] = json!({});
    }
    for (name, value) in set {
        config["oauth"][name] = value.clone();
    }
    config.to_string()
}

fn list(text: &str) -> Vec<Value> {
    serde_json::from_str(text).unwrap_or_default()
}

/// Whether a sign-in may go on with a connection that was read again.
fn is_same(row: &sqlx::any::AnyRow, address: Option<&str>) -> StoreResult<bool> {
    let status = text(row, "status")?;
    let config = object(&text(row, "config")?);
    Ok(!matches!(status.as_str(), "archived" | "disabled") && config["url"].as_str() == address)
}

impl Store {
    /// Remembers how somebody signs in on a connection. `false` when it leads
    /// elsewhere by now, or is not in use any more.
    pub async fn keep_sign_in_settings(
        &self,
        company_id: Uuid,
        connection_id: Uuid,
        settings: SignInSettings<'_>,
    ) -> StoreResult<bool> {
        self.refuse_ai_connection(company_id, connection_id).await?;
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT status, config, transport_config, credential_secret_refs \
             FROM tool_connections WHERE id = ? AND company_id = ?",
        )
        .bind(connection_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        if !is_same(&row, settings.address)? {
            return Ok(false);
        }
        let mut refs = list(&text(&row, "credential_secret_refs")?);
        if let Some(secret) = settings.client_secret {
            refs.retain(|one| one["configPath"] != CLIENT_SECRET);
            refs.extend(secret.cloned());
        }
        sqlx::query(
            "UPDATE tool_connections SET config = ?, transport_config = ?, \
             credential_secret_refs = ?, auth_kind = 'oauth', updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(with_oauth(&text(&row, "config")?, settings.oauth))
        .bind(with_oauth(&text(&row, "transport_config")?, settings.oauth))
        .bind(Value::Array(refs).to_string())
        .bind(fmt_time(now()))
        .bind(connection_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Saves the tokens somebody got, all or nothing. Returns the grant, or `None`
    /// when the connection is not as it was any more: then nothing is saved. One
    /// that is being set up stays a draft.
    pub async fn save_app_sign_in(&self, new: &AppSignIn) -> StoreResult<Option<String>> {
        let (company, connection) = (new.company_id, new.connection_id);
        self.refuse_ai_connection(company, connection).await?;
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT status, credential_policy, config, transport_config, application_id \
             FROM tool_connections WHERE id = ? AND company_id = ?",
        )
        .bind(connection.to_string())
        .bind(company.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        if !is_same(&row, new.address.as_deref())?
            || text(&row, "credential_policy")? != new.credential_policy
        {
            return Ok(None);
        }
        let (subject_user, subject_agent) = match new.kind {
            "user" => (Some(new.person.as_str()), None),
            "agent" => {
                let agent = new.agent.as_deref();
                let missing = || StoreError::InvalidData("agent".to_owned(), "missing".to_owned());
                (None, Some(agent.ok_or_else(missing)?))
            }
            _ => (None, None),
        };
        let before = sqlx::query(
            "SELECT id, status, provider_tenant, credential_secret_refs, created_by_user_id \
             FROM connection_grants WHERE company_id = ? AND connection_id = ? AND kind = ? \
             AND subject_user_id IS ? AND subject_agent_id IS ? \
             AND (kind <> 'organization' OR is_default = 1) LIMIT 1",
        )
        .bind(company.to_string())
        .bind(connection.to_string())
        .bind(new.kind)
        .bind(subject_user)
        .bind(subject_agent)
        .fetch_optional(&mut *tx)
        .await?;

        // A refresh token from before can be of another account.
        let (mut refs, mut tenant) = match &before {
            Some(before) => (
                list(&text(before, "credential_secret_refs")?),
                object(&text(before, "provider_tenant")?),
            ),
            None => (Vec::new(), json!({})),
        };
        refs.retain(|one| one["configPath"] != ACCESS && one["configPath"] != REFRESH);
        let tokens = [(ACCESS, Some(&new.access)), (REFRESH, new.refresh.as_ref())];
        for (path, token) in tokens {
            let Some(token) = token else {
                continue;
            };
            let id = self
                .save_token_on(&mut tx, new, path, token, subject_agent, &stamp)
                .await?;
            refs.push(json!({
                "secretId": id,
                "configPath": path,
                "versionSelector": "latest",
                "required": path == ACCESS,
            }));
        }
        tenant["oauth"] = new.about.clone();
        let (refs, tenant) = (Value::Array(refs).to_string(), tenant.to_string());
        let grant = match &before {
            Some(before) => {
                let id = text(before, "id")?;
                // Whoever signs an agent in anew decides anew who may lend it.
                let by_another =
                    opt_text(before, "created_by_user_id")?.as_deref() != Some(&*new.person);
                if new.kind == "agent" && by_another {
                    sqlx::query(
                        "DELETE FROM connection_grant_delegations \
                         WHERE company_id = ? AND grant_id = ?",
                    )
                    .bind(company.to_string())
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                }
                sqlx::query(
                    "UPDATE connection_grants SET status = 'active', revoked_at = NULL, \
                     revoked_by_agent_id = NULL, revoked_by_user_id = NULL, \
                     provider_tenant = ?, credential_secret_refs = ?, created_by_user_id = ?, \
                     access_token_expires_at = ?, refresh_token_expires_at = NULL, \
                     refreshed_at = ?, refresh_lease_id = NULL, \
                     refresh_lease_expires_at = NULL, updated_at = ? \
                     WHERE id = ? AND company_id = ?",
                )
                .bind(&tenant)
                .bind(&refs)
                .bind(&new.person)
                .bind(&new.access_ends)
                .bind(&stamp)
                .bind(&stamp)
                .bind(&id)
                .bind(company.to_string())
                .execute(&mut *tx)
                .await?;
                id
            }
            None => {
                let id = new_id().to_string();
                sqlx::query(
                    "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
                     subject_user_id, subject_agent_id, provider_tenant, \
                     credential_secret_refs, status, is_default, created_by_user_id, \
                     access_token_expires_at, refreshed_at, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(company.to_string())
                .bind(connection.to_string())
                .bind(new.kind)
                .bind(subject_user)
                .bind(subject_agent)
                .bind(&tenant)
                .bind(&refs)
                .bind(i64::from(new.kind == "organization"))
                .bind(&new.person)
                .bind(&new.access_ends)
                .bind(&stamp)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        let is_draft = text(&row, "status")? == "draft";
        sqlx::query(
            "UPDATE tool_connections SET auth_kind = 'oauth', config = ?, transport_config = ?, \
             status = ?, last_error = NULL, updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(with_oauth(&text(&row, "config")?, &new.settings))
        .bind(with_oauth(&text(&row, "transport_config")?, &new.settings))
        .bind(if is_draft { "draft" } else { "active" })
        .bind(&stamp)
        .bind(connection.to_string())
        .bind(company.to_string())
        .execute(&mut *tx)
        .await?;
        self.log_activity_on(
            &mut tx,
            company,
            "user",
            &new.person,
            "tool_connection.oauth_connected",
            "tool_connection",
            &connection.to_string(),
            None,
            None,
            &json!({
                "provider": new.about["provider"], "grantId": grant, "grantKind": new.kind,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(grant))
    }

    /// Puts one token into the secret of whoever it is of.
    async fn save_token_on(
        &self,
        tx: &mut sqlx::AnyConnection,
        new: &AppSignIn,
        path: &str,
        token: &CompleteGithubSigninSecret,
        agent: Option<&str>,
        stamp: &str,
    ) -> StoreResult<String> {
        let (company, connection) = (new.company_id, new.connection_id);
        if new.kind != "user" {
            let of = agent.map_or_else(String::new, |agent| format!("agent.{agent}:"));
            let name = format!("tool_oauth:{connection}:{of}{path}");
            return Self::oauth_upsert_secret_on(
                tx,
                company,
                "company",
                &name,
                None,
                None,
                token,
                &new.person,
                stamp,
            )
            .await;
        }
        let name = format!("tool_oauth.{connection}.{path}");
        let definition =
            Self::oauth_ensure_definition_on(tx, company, &name, &new.person, stamp).await?;
        let id = Self::oauth_upsert_secret_on(
            tx,
            company,
            "user",
            &name,
            Some(&new.person),
            Some(&definition),
            token,
            &new.person,
            stamp,
        )
        .await?;
        let key = path.replace('.', "_");
        Self::oauth_declare_on(tx, company, connection, &definition, path, &key, stamp).await?;
        Ok(id)
    }
}
