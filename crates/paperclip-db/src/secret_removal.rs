//! Deleting a secret of a company together with what refers to it (TS
//! `services/secret-runtime-binding-removal.ts` and `secrets.ts`
//! `removeSecretInternal`): settings lose the variable, proposals to use it
//! are turned down, and a saved sign-in keeps it from being deleted.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::agent_settings::{SettingsChange, settings_on};
use super::managed_agent_profiles::profile_with_secret_on;
use super::{
    IssueCreator, SecretProposalRow, Store, StoreError, StoreResult, fmt_time, now, parse_uuid,
    routine_revisions, text,
};

const REASON: &str = "The referenced secret was deleted.";

/// A setting that takes its value from the secret.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SecretUse {
    /// `agent`, `environment`, `project` or `routine`.
    pub kind: String,
    pub target: Uuid,
    pub config_path: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SecretRemovalError {
    /// The name of the connection.
    #[error(
        "This secret is the saved sign-in for \"{0}\". Disconnect that account instead of \
         deleting its secret."
    )]
    SignIn(String),
    /// The name of the managed agent profile.
    #[error("This secret is the API key of the managed agent profile \"{0}\".")]
    ApiKey(String),
    /// It is used somewhere the caller was not asked about.
    #[error("Secret changed during removal. Retry removal.")]
    Changed,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for SecretRemovalError {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

/// Where in the settings the value can stand, or nothing for a use that is
/// no setting. What an agent has access to is one of those. Imports used to
/// save the name of a variable alone, without `env.`.
fn paths_of<'a>(kind: &str, config_path: &'a str) -> Vec<Vec<&'a str>> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let is_name = |name: &str| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(word)
    };
    let (name, prefixed) = match config_path.strip_prefix("env.") {
        Some(name) => (name, true),
        None => (config_path, false),
    };
    match kind {
        "environment" if !name.is_empty() => vec![vec![name]],
        "project" | "routine" if is_name(name) => vec![vec![name]],
        "agent" if prefixed && is_name(name) => vec![vec!["env", name]],
        "agent"
            if !prefixed
                && !config_path.is_empty()
                && config_path != "env"
                && !config_path.starts_with("access.") =>
        {
            vec![vec![config_path], vec!["env", config_path]]
        }
        _ => Vec::new(),
    }
}

/// Take the reference out, if it still is one to this secret.
fn take_out(settings: &mut Value, path: &[&str], secret: &str) -> bool {
    let Some((last, before)) = path.split_last() else {
        return false;
    };
    let mut place = settings;
    for key in before {
        let Some(next) = place.get_mut(*key) else {
            return false;
        };
        place = next;
    }
    let Some(map) = place.as_object_mut() else {
        return false;
    };
    let refers = map
        .get(*last)
        .is_some_and(|value| value["type"] == "secret_ref" && value["secretId"] == secret);
    refers && map.remove(*last).is_some()
}

async fn uses_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    secret_id: Uuid,
) -> StoreResult<Vec<SecretUse>> {
    let rows = sqlx::query(
        "SELECT target_type, target_id, config_path FROM company_secret_bindings \
         WHERE company_id = ? AND secret_id = ? ORDER BY target_type, target_id, config_path",
    )
    .bind(company_id.to_string())
    .bind(secret_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let mut uses = Vec::new();
    for row in &rows {
        let (kind, config_path) = (text(row, "target_type")?, text(row, "config_path")?);
        let target = Uuid::parse_str(&text(row, "target_id")?);
        if let Ok(target) = target
            && !paths_of(&kind, &config_path).is_empty()
        {
            uses.push(SecretUse {
                kind,
                target,
                config_path,
            });
        }
    }
    // An environment names its secrets in its settings alone.
    let rows = sqlx::query(
        "SELECT id, env_vars_json FROM environments WHERE env_vars_json LIKE ? ORDER BY id",
    )
    .bind(format!("%\"{secret_id}\"%"))
    .fetch_all(&mut *conn)
    .await?;
    for row in &rows {
        let target = parse_uuid("id", &text(row, "id")?)?;
        let env = serde_json::from_str::<Value>(&text(row, "env_vars_json")?).unwrap_or_default();
        for (name, value) in env.as_object().into_iter().flatten() {
            let used = SecretUse {
                kind: "environment".to_owned(),
                target,
                config_path: format!("env.{name}"),
            };
            let refers = value["type"] == "secret_ref" && value["secretId"] == json!(secret_id);
            if refers && !uses.contains(&used) {
                uses.push(used);
            }
        }
    }
    Ok(uses)
}

/// The connection that signs in with this secret, if there is one, or the
/// chat channel that checks its messages with it. The secret of an OAuth
/// client is known by its name, which names the connection.
async fn sign_in_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    secret_id: Uuid,
) -> StoreResult<Option<String>> {
    any_sign_in_on(conn, company_id, secret_id, false).await
}

/// The same, or also one that ended, as its key may still open something.
async fn any_sign_in_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    secret_id: Uuid,
    also_ended: bool,
) -> StoreResult<Option<String>> {
    let also_ended = i64::from(also_ended);
    let channel: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(name, provider) FROM chat_endpoints \
         WHERE company_id = ? AND (? = 1 OR status NOT IN ('revoked', 'archived')) \
           AND (signing_secret_id = ? OR webhook_secret_id = ?) \
         ORDER BY id LIMIT 1",
    )
    .bind(company_id.to_string())
    .bind(also_ended)
    .bind(secret_id.to_string())
    .bind(secret_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    if channel.is_some() {
        return Ok(channel);
    }
    Ok(sqlx::query_scalar(
        "SELECT c.name FROM tool_connections c \
         WHERE c.company_id = ? AND (? = 1 OR c.status <> 'archived') \
           AND (c.credential_secret_refs LIKE ? OR EXISTS (SELECT 1 FROM connection_grants g \
             WHERE g.company_id = c.company_id AND g.connection_id = c.id \
               AND (? = 1 OR g.status <> 'revoked') AND g.credential_secret_refs LIKE ?) \
             OR EXISTS (SELECT 1 FROM company_secrets s WHERE s.id = ? \
               AND s.company_id = c.company_id \
               AND s.name = 'tool_oauth:' || c.id || ':oauth.client_secret')) \
         ORDER BY c.name LIMIT 1",
    )
    .bind(company_id.to_string())
    .bind(also_ended)
    .bind(format!("%\"{secret_id}\"%"))
    .bind(also_ended)
    .bind(format!("%\"{secret_id}\"%"))
    .bind(secret_id.to_string())
    .fetch_optional(&mut *conn)
    .await?)
}

pub(super) async fn definition_sign_in_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    definition_id: Uuid,
) -> StoreResult<Option<String>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM company_secrets WHERE company_id = ? \
         AND user_secret_definition_id = ? AND deleted_at IS NULL ORDER BY id",
    )
    .bind(company_id.to_string())
    .bind(definition_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    for id in ids {
        let found = sign_in_on(&mut *conn, company_id, parse_uuid("id", &id)?).await?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// Change the settings of one target. Whether they held the reference.
async fn clear_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    used: &SecretUse,
    secret_id: Uuid,
) -> StoreResult<bool> {
    // Environments belong to the installation, not to a company.
    let (read, write) = match used.kind.as_str() {
        "agent" => (
            "SELECT adapter_config AS env FROM agents WHERE id = ? AND company_id = ?",
            "UPDATE agents SET adapter_config = ?, updated_at = ? WHERE id = ?",
        ),
        "project" => (
            "SELECT env FROM projects WHERE id = ? AND company_id = ?",
            "UPDATE projects SET env = ?, updated_at = ? WHERE id = ?",
        ),
        "routine" => (
            "SELECT env FROM routines WHERE id = ? AND company_id = ?",
            "UPDATE routines SET env = ?, updated_at = ? WHERE id = ?",
        ),
        "environment" => (
            "SELECT env_vars_json AS env FROM environments WHERE id = ? AND ? IS NOT NULL",
            "UPDATE environments SET env_vars_json = ?, updated_at = ? WHERE id = ?",
        ),
        _ => return Ok(false),
    };
    let row = sqlx::query(read)
        .bind(used.target.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    let saved: Option<String> = row.map(|row| row.try_get("env")).transpose()?.flatten();
    let settings = saved.and_then(|saved| serde_json::from_str::<Value>(&saved).ok());
    let Some(mut settings) = settings else {
        return Ok(false);
    };
    let secret = secret_id.to_string();
    let mut taken = false;
    for path in paths_of(&used.kind, &used.config_path) {
        taken |= take_out(&mut settings, &path, &secret);
    }
    if !taken {
        return Ok(false);
    }
    sqlx::query(write)
        .bind(settings.to_string())
        .bind(fmt_time(now()))
        .bind(used.target.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(true)
}

impl Store {
    /// The settings that take their value from this secret.
    pub async fn secret_uses(
        &self,
        company_id: Uuid,
        secret_id: Uuid,
    ) -> StoreResult<Vec<SecretUse>> {
        let mut conn = self.pool().acquire().await?;
        uses_on(&mut conn, company_id, secret_id).await
    }

    /// The connection that signs in with this secret, if there is one.
    pub async fn secret_sign_in(
        &self,
        company_id: Uuid,
        secret_id: Uuid,
    ) -> StoreResult<Option<String>> {
        let mut conn = self.pool().acquire().await?;
        sign_in_on(&mut conn, company_id, secret_id).await
    }

    /// What signs in with this secret, or did: a connection, a shared AI
    /// account, a chat channel or a managed agent.
    pub async fn secret_ever_signed_in(
        &self,
        company_id: Uuid,
        secret_id: Uuid,
    ) -> StoreResult<Option<String>> {
        let mut conn = self.pool().acquire().await?;
        let found = any_sign_in_on(&mut conn, company_id, secret_id, true).await?;
        match found {
            Some(found) => Ok(Some(found)),
            None => profile_with_secret_on(&mut conn, company_id, &secret_id.to_string()).await,
        }
    }

    /// The same for the values people have of a personal secret.
    pub async fn definition_sign_in(
        &self,
        company_id: Uuid,
        definition_id: Uuid,
    ) -> StoreResult<Option<String>> {
        let mut conn = self.pool().acquire().await?;
        definition_sign_in_on(&mut conn, company_id, definition_id).await
    }

    /// Delete a secret that no setting refers to, unless something signs in
    /// with it.
    pub async fn remove_personal_secret(
        &self,
        company_id: Uuid,
        secret_id: Uuid,
    ) -> Result<(), SecretRemovalError> {
        let mut tx = self.begin_write().await?;
        if let Some(name) = sign_in_on(&mut tx, company_id, secret_id).await? {
            return Err(SecretRemovalError::SignIn(name));
        }
        let gone = sqlx::query(
            "DELETE FROM company_secrets WHERE id = ? AND company_id = ? AND scope <> 'company'",
        )
        .bind(secret_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        if gone.rows_affected() == 0 {
            return Err(StoreError::NotFound("secret not found".to_owned()).into());
        }
        Ok(tx.commit().await?)
    }

    /// Delete a secret of the company. `uses` are the ones the caller may
    /// change; when there are others by now nothing happens. Returns how
    /// many settings lost it, and the proposals that were turned down.
    pub async fn remove_company_secret(
        &self,
        company_id: Uuid,
        secret_id: Uuid,
        uses: &[SecretUse],
        by: &IssueCreator,
    ) -> Result<(usize, Vec<SecretProposalRow>), SecretRemovalError> {
        let mut tx = self.begin_write().await?;
        if let Some(name) = sign_in_on(&mut tx, company_id, secret_id).await? {
            return Err(SecretRemovalError::SignIn(name));
        }
        let id = secret_id.to_string();
        if let Some(name) = profile_with_secret_on(&mut tx, company_id, &id).await? {
            return Err(SecretRemovalError::ApiKey(name));
        }
        let now_used = uses_on(&mut tx, company_id, secret_id).await?;
        if now_used.iter().any(|used| !uses.contains(used)) {
            return Err(SecretRemovalError::Changed);
        }
        let (mut cleared, mut routines) = (0, BTreeSet::new());
        for used in &now_used {
            let agent = match used.kind.as_str() {
                "agent" => match settings_on(&mut tx, used.target).await {
                    Err(StoreError::NotFound(_)) => None,
                    // A row that is broken elsewhere does not keep a secret.
                    Err(StoreError::InvalidJson(column, _)) => {
                        tracing::warn!(agent = %used.target, column, "settings without history");
                        None
                    }
                    found => Some(found?),
                },
                _ => None,
            };
            if clear_on(&mut tx, company_id, used, secret_id).await? {
                cleared += 1;
                if used.kind == "routine" {
                    routines.insert(used.target);
                }
                if let Some(before) = agent {
                    let change = SettingsChange::of("secret_deleted", by);
                    self.note_settings_on(&mut tx, &before, &change).await?;
                }
            }
        }
        for routine in routines {
            let summary = "Removed a deleted secret";
            routine_revisions::append_on(&mut tx, routine, by, summary).await?;
        }
        let pending: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM company_secret_proposals WHERE company_id = ? AND secret_id = ? \
             AND kind = 'binding' AND status = 'pending' ORDER BY created_at, id",
        )
        .bind(company_id.to_string())
        .bind(secret_id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let pending = pending.iter().map(|id| parse_uuid("id", id));
        let pending: Vec<Uuid> = pending.collect::<StoreResult<_>>()?;
        for id in &pending {
            Self::transition_secret_proposal_on(
                &mut tx,
                company_id,
                *id,
                None,
                "rejected",
                by.user_id.as_deref(),
                Some(REASON),
                &fmt_time(now()),
            )
            .await?;
        }
        let mut rejected = Vec::new();
        for id in pending {
            rejected.extend(Self::secret_proposal_on(&mut tx, company_id, id).await?);
        }
        let gone = sqlx::query(
            "DELETE FROM company_secrets WHERE id = ? AND company_id = ? AND scope = 'company'",
        )
        .bind(secret_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        if gone.rows_affected() == 0 {
            return Err(StoreError::NotFound("secret not found".to_owned()).into());
        }
        tx.commit().await?;
        Ok((cleared, rejected))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_settings_have_a_path() {
        for (kind, config_path, paths) in [
            ("agent", "env.KEY", vec![vec!["env", "KEY"]]),
            (
                "agent",
                "apiKey",
                vec![vec!["apiKey"], vec!["env", "apiKey"]],
            ),
            ("agent", "access.KEY", vec![]),
            ("agent", "env.a-b", vec![]),
            ("agent", "env", vec![]),
            ("routine", "env.KEY", vec![vec!["KEY"]]),
            ("environment", "env.a-b", vec![vec!["a-b"]]),
            ("project", "KEY", vec![vec!["KEY"]]),
            ("plugin", "env.KEY", vec![]),
        ] {
            assert_eq!(paths_of(kind, config_path), paths, "{kind} {config_path}");
        }
    }

    #[test]
    fn another_value_in_its_place_stays() {
        let mine = json!({ "type": "secret_ref", "secretId": "s" });
        let mut settings = json!({ "env": { "A": mine, "B": "b" }, "key": mine });
        assert!(!take_out(&mut settings, &["env", "A"], "other"));
        assert!(!take_out(&mut settings, &["env", "B"], "s"));
        assert!(!take_out(&mut settings, &["none", "A"], "s"));
        assert!(take_out(&mut settings, &["env", "A"], "s"));
        assert!(take_out(&mut settings, &["key"], "s"));
        assert_eq!(settings, json!({ "env": { "B": "b" } }));
    }
}
