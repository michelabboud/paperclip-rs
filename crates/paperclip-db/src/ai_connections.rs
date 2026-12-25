//! Atomic save of one AI connection (W5-20 S3, plan D55; TS
//! `aiConnectionService.save`): credential, application,
//! connection, grant, bindings, default, installs and activity
//! commit together or not at all.

use serde_json::{Value, json};
use sqlx::{AnyConnection, Row as _};
use time::OffsetDateTime;
use uuid::Uuid;

use super::used_up::Waiting;
use crate::{
    NewSecret, SecretRef, Store, StoreError, StoreResult, constraint_conflict, fmt_time, new_id,
    now, opt_text, text,
};

const CREDENTIAL_PATH: &str = "ai.credential";

/// Encrypted credential; plaintext never reaches the store.
pub struct AiCredentialMaterial {
    pub ciphertext: String,
    pub value_sha256: String,
    pub fingerprint_sha256: String,
}

/// One authorised save. The caller has already checked who may
/// share or install; ownership and membership are checked here,
/// inside the transaction.
pub struct SaveAiConnection {
    pub company_id: Uuid,
    pub user_id: String,
    /// False only for the implicit local board (no user row).
    pub require_membership: bool,
    /// Set to reconnect an existing connection.
    pub connection_id: Option<Uuid>,
    pub provider: String,
    pub method: String,
    pub name: String,
    pub personal: bool,
    pub routing: Option<Value>,
    pub all_agents: bool,
    pub agent_ids: Vec<Uuid>,
    /// Catalog entry of the provider application.
    pub catalog_slug: String,
    pub application_name: String,
    /// It was signed in to for this account alone, so that nothing else uses
    /// up its sign-in.
    pub is_signed_in_apart: bool,
    /// None only for endpoints without authentication.
    pub credential: Option<AiCredentialMaterial>,
    /// A reconnect loses to any change made after this moment.
    pub attempt_started_at: OffsetDateTime,
    pub actor_type: String,
    pub actor_id: String,
    pub actor_agent_id: Option<Uuid>,
    pub actor_run_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiSaveRefusal {
    NotMember,
    NotFound,
    NotOwner,
    ProviderChanged,
    RoutingChanged,
    MethodOrOwnershipChanged,
    ChangedSinceStart,
    SlotTampered,
    ForeignAgent,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AiSaveOutcome {
    Saved { connection_id: Uuid, grant_id: Uuid },
    Refused(AiSaveRefusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiDefaultOutcome {
    Changed,
    /// Not this person's own personal account.
    NotOwner,
    /// Revoked, disabled, unhealthy or not an AI account.
    NotConnected,
    /// A custom endpoint is chosen per agent, never by default.
    CustomEndpoint,
}

/// Who asked for a change, for the activity log.
pub struct AiActor<'a> {
    pub kind: &'a str,
    pub id: &'a str,
    pub agent_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
}

struct Reconnect {
    connection_id: Uuid,
    grant_id: Uuid,
    config: Value,
    secret_id: Option<Uuid>,
}

fn stored_json(column: &str, raw: &str) -> StoreResult<Value> {
    serde_json::from_str(raw).map_err(|e| StoreError::InvalidJson(column.to_owned(), e.to_string()))
}

fn stored_uuid(column: &str, raw: &str) -> StoreResult<Uuid> {
    Uuid::parse_str(raw).map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

/// Key of the private user-secret slot owned by one grant.
fn slot_key(grant_id: Uuid) -> String {
    format!("ai_{}", grant_id.to_string().replace('-', "_"))
}

impl Store {
    /// Create or reconnect one AI connection in a single write
    /// transaction. A refusal or error leaves nothing behind.
    pub async fn save_ai_connection(&self, input: &SaveAiConnection) -> StoreResult<AiSaveOutcome> {
        let mut tx = self.begin_write().await?;
        match self.save_ai_connection_on(&mut tx, input).await? {
            Ok((connection_id, grant_id)) => {
                tx.commit().await?;
                Ok(AiSaveOutcome::Saved {
                    connection_id,
                    grant_id,
                })
            }
            Err(refusal) => {
                tx.rollback().await?;
                Ok(AiSaveOutcome::Refused(refusal))
            }
        }
    }

    /// Whether an agent may work with a connection. None is one that is not
    /// made yet, for which only the whole company counts.
    pub async fn is_connection_installed(
        &self,
        company: Uuid,
        connection: &str,
        agent: Option<&str>,
    ) -> StoreResult<bool> {
        let found: Option<String> = sqlx::query_scalar(
            "SELECT id FROM tool_connection_installs \
             WHERE company_id = ? AND connection_id = ? \
               AND ((target_type = 'company' AND target_id = ?) \
                 OR (target_type = 'agent' AND target_id = ?)) LIMIT 1",
        )
        .bind(company.to_string())
        .bind(connection.to_owned())
        .bind(company.to_string())
        .bind(agent.map(str::to_owned))
        .fetch_optional(self.pool())
        .await?;
        Ok(found.is_some())
    }

    /// Let an agent use a connection, of whatever kind, beside those that may
    /// already. False when it may, or when there is no such connection.
    pub async fn install_connection(
        &self,
        company: Uuid,
        connection: Uuid,
        agent: Uuid,
        by: &str,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let is_new = Self::install_connection_on(&mut tx, company, connection, agent, by);
        let is_new = is_new.await?;
        tx.commit().await?;
        Ok(is_new)
    }

    pub(super) async fn install_connection_on(
        conn: &mut AnyConnection,
        company: Uuid,
        connection: Uuid,
        agent: Uuid,
        by: &str,
    ) -> StoreResult<bool> {
        let done = sqlx::query(
            "INSERT INTO tool_connection_installs \
             (id, company_id, connection_id, target_type, target_id, created_by_user_id, \
              created_at) \
             SELECT ?, c.company_id, c.id, 'agent', a.id, ?, ? \
             FROM tool_connections c JOIN agents a ON a.company_id = c.company_id AND a.id = ? \
             WHERE c.company_id = ? AND c.id = ? AND c.status <> 'archived' \
               AND NOT EXISTS (SELECT 1 FROM tool_connection_installs i \
                 WHERE i.company_id = c.company_id AND i.connection_id = c.id \
                   AND (i.target_type = 'company' \
                     OR (i.target_type = 'agent' AND i.target_id = a.id))) \
             ON CONFLICT DO NOTHING",
        )
        .bind(new_id().to_string())
        .bind(by.to_owned())
        .bind(fmt_time(now()))
        .bind(agent.to_string())
        .bind(company.to_string())
        .bind(connection.to_string())
        .execute(conn)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Save a sign-in that a program renewed, unless the account has another
    /// one by now, or none. `seen` is the secret and the version it renewed.
    /// An account that was marked meanwhile works again: another run was refused
    /// with the sign-in that this one replaces.
    pub async fn renew_ai_credential(
        &self,
        company: Uuid,
        grant: &str,
        (secret, version): (Uuid, i64),
        material: &AiCredentialMaterial,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT g.credential_secret_refs, g.connection_id, g.status, s.version \
             FROM connection_grants g \
             JOIN company_secrets s ON s.company_id = g.company_id AND s.id = ? \
             WHERE g.company_id = ? AND g.id = ? \
               AND g.status IN ('active', 'needs_reauthorization') \
               AND s.deleted_at IS NULL AND s.status = 'active'",
        )
        .bind(secret.to_string())
        .bind(company.to_string())
        .bind(grant.to_owned())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else { return Ok(false) };
        let refs = stored_json(
            "credential_secret_refs",
            &text(&row, "credential_secret_refs")?,
        )?;
        let is_its = refs.as_array().into_iter().flatten().any(|one| {
            one["configPath"] == CREDENTIAL_PATH && one["secretId"] == secret.to_string()
        });
        if !is_its || row.try_get::<i64, _>("version")? != version {
            return Ok(false);
        }
        Self::rotate_secret_on(
            &mut tx,
            secret,
            &material.ciphertext,
            &material.value_sha256,
            &material.fingerprint_sha256,
            None,
            None,
        )
        .await?;
        if text(&row, "status")? != "active" {
            let stamp = fmt_time(now());
            sqlx::query(
                "UPDATE connection_grants SET status = 'active', updated_at = ? \
                 WHERE company_id = ? AND id = ?",
            )
            .bind(&stamp)
            .bind(company.to_string())
            .bind(grant.to_owned())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE tool_connections SET health_status = 'ok', health_message = NULL, \
                 updated_at = ? WHERE company_id = ? AND id = ?",
            )
            .bind(&stamp)
            .bind(company.to_string())
            .bind(text(&row, "connection_id")?)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Mark an account whose sign-in the provider does not take any more, so
    /// that nothing works with it until somebody signs in again. False when it
    /// has another sign-in than the one that was `seen`, or does not work
    /// already (TS `markAuthenticationFailed`). With `unless_lent` also when
    /// another run works with it: that one may have renewed the sign-in, and
    /// saves it when it ends.
    pub async fn refuse_ai_sign_in(
        &self,
        company: Uuid,
        (connection, grant): (&str, &str),
        (secret, version): (Uuid, i64),
        unless_lent: bool,
        by: &AiActor<'_>,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT g.credential_secret_refs, c.config, s.version FROM connection_grants g \
             JOIN tool_connections c ON c.company_id = g.company_id AND c.id = g.connection_id \
             JOIN company_secrets s ON s.company_id = g.company_id AND s.id = ? \
             WHERE g.company_id = ? AND g.id = ? AND c.id = ? AND g.status = 'active' \
               AND c.connection_purpose = 'ai' AND s.deleted_at IS NULL",
        )
        .bind(secret.to_string())
        .bind(company.to_string())
        .bind(grant.to_owned())
        .bind(connection.to_owned())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else { return Ok(false) };
        let refs = stored_json(
            "credential_secret_refs",
            &text(&row, "credential_secret_refs")?,
        )?;
        let is_its = refs.as_array().into_iter().flatten().any(|one| {
            one["configPath"] == CREDENTIAL_PATH && one["secretId"] == secret.to_string()
        });
        if !is_its || row.try_get::<i64, _>("version")? != version {
            return Ok(false);
        }
        if unless_lent {
            let others: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ? \
                 AND status = 'running' AND id <> ? \
                 AND json_extract(context_snapshot, '$.aiConnection.grantId') = ?",
            )
            .bind(company.to_string())
            .bind(by.run_id.map(|run| run.to_string()).unwrap_or_default())
            .bind(grant.to_owned())
            .fetch_one(&mut *tx)
            .await?;
            if others > 0 {
                return Ok(false);
            }
        }
        let config = stored_json("config", &text(&row, "config")?)?;
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE connection_grants SET status = 'needs_reauthorization', updated_at = ? \
             WHERE company_id = ? AND id = ?",
        )
        .bind(&stamp)
        .bind(company.to_string())
        .bind(grant.to_owned())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE tool_connections SET health_status = 'error', health_message = ?, \
             updated_at = ? WHERE company_id = ? AND id = ?",
        )
        .bind("Sign in again to restore this AI connection.")
        .bind(&stamp)
        .bind(company.to_string())
        .bind(connection.to_owned())
        .execute(&mut *tx)
        .await?;
        self.log_activity_on(
            &mut tx,
            company,
            by.kind,
            by.id,
            "ai_connection.authentication_failed",
            "tool_connection",
            connection,
            by.agent_id,
            by.run_id,
            &json!({ "provider": config["ai"]["provider"], "grantId": grant }),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Whether a run may work with the sign-in of this account to ChatGPT, or is
    /// about to. It is only noted with a run which account it has after it got it.
    /// One that broke off after `since` may have left a newer sign-in that is not
    /// saved yet.
    pub async fn may_be_lent(
        &self,
        company: Uuid,
        grant: &str,
        since: OffsetDateTime,
    ) -> StoreResult<bool> {
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM heartbeat_runs r \
             JOIN agents a ON a.id = r.agent_id AND a.company_id = r.company_id \
             WHERE r.company_id = ?1 AND ((r.status IN ('queued', 'running') \
                 AND (json_extract(r.context_snapshot, '$.aiConnection.grantId') = ?2 \
                   OR json_extract(a.runtime_config, '$.aiConnection.provider') = 'openai' \
                   OR a.adapter_type = 'codex_local')) \
               OR (r.status <> 'succeeded' AND r.finished_at > ?3 \
                 AND json_extract(r.context_snapshot, '$.aiConnection.grantId') = ?2)) LIMIT 1",
        )
        .bind(company.to_string())
        .bind(grant.to_owned())
        .bind(fmt_time(since))
        .fetch_optional(self.pool())
        .await?;
        Ok(found.is_some())
    }

    /// The run that was made last for a task.
    pub async fn latest_run_of_task(&self, company: Uuid, task: Uuid) -> StoreResult<Option<Uuid>> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM heartbeat_runs WHERE company_id = ? AND issue_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_optional(self.pool())
        .await?;
        id.map(|id| stored_uuid("id", &id)).transpose()
    }

    /// Keep with a run which account it works with.
    pub async fn note_run_account(&self, run: Uuid, about: &Value) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let found: Option<Option<String>> =
            sqlx::query_scalar("SELECT context_snapshot FROM heartbeat_runs WHERE id = ?")
                .bind(run.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        let Some(context) = found else {
            return Err(StoreError::NotFound(format!("run {run}")));
        };
        let context = context.as_deref().unwrap_or("{}");
        let mut context: Value = serde_json::from_str(context).unwrap_or_default();
        if !context.is_object() {
            context = json!({});
        }
        context["aiConnection"] = about.clone();
        sqlx::query("UPDATE heartbeat_runs SET context_snapshot = ? WHERE id = ?")
            .bind(context.to_string())
            .bind(run.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// TS setDefault: `user_id` chooses one of their own accounts
    /// for its provider. The check, the change and the activity row
    /// commit together.
    pub async fn choose_ai_provider_default(
        &self,
        company_id: Uuid,
        user_id: &str,
        grant_id: Uuid,
        actor: &AiActor<'_>,
    ) -> StoreResult<AiDefaultOutcome> {
        let grant = grant_id.to_string();
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT c.connection_purpose, c.enabled, c.health_status, c.config, \
             g.status AS grant_status \
             FROM connection_grants g JOIN tool_connections c \
               ON c.company_id = g.company_id AND c.id = g.connection_id \
             WHERE g.company_id = ? AND g.id = ? AND g.kind = 'user' \
               AND g.subject_user_id = ?",
        )
        .bind(company_id.to_string())
        .bind(&grant)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(AiDefaultOutcome::NotOwner);
        };
        let connected = text(&row, "connection_purpose")? == "ai"
            && text(&row, "grant_status")? == "active"
            && row.try_get::<i64, _>("enabled")? != 0
            && text(&row, "health_status")? == "ok";
        let config = stored_json("config", &text(&row, "config")?)?;
        let ai = &config["ai"];
        let (true, Some(provider)) = (connected, ai["provider"].as_str()) else {
            return Ok(AiDefaultOutcome::NotConnected);
        };
        if ai.get("routing").is_some() {
            return Ok(AiDefaultOutcome::CustomEndpoint);
        }
        let before =
            Self::set_ai_provider_default_on(&mut tx, company_id, user_id, provider, &grant)
                .await?;
        if let Some(before) = before.filter(|before| *before != grant) {
            let by = (actor.kind, actor.id, "ai_connection_changed");
            self.let_go_on(&mut tx, company_id, Waiting::ForGrant(&before), by)
                .await?;
        }
        self.log_activity_on(
            &mut tx,
            company_id,
            actor.kind,
            actor.id,
            "ai_connection.default_changed",
            "connection_grant",
            &grant,
            actor.agent_id,
            actor.run_id,
            &json!({}),
        )
        .await?;
        tx.commit().await?;
        Ok(AiDefaultOutcome::Changed)
    }

    pub(crate) async fn save_ai_connection_on(
        &self,
        conn: &mut sqlx::AnyConnection,
        input: &SaveAiConnection,
    ) -> StoreResult<Result<(Uuid, Uuid), AiSaveRefusal>> {
        let company = input.company_id.to_string();
        let stamp = fmt_time(now());
        if input.require_membership {
            let member: Option<String> = sqlx::query_scalar(
                "SELECT id FROM company_memberships \
                 WHERE company_id = ? AND principal_type = 'user' \
                   AND principal_id = ? AND status = 'active' LIMIT 1",
            )
            .bind(&company)
            .bind(&input.user_id)
            .fetch_optional(&mut *conn)
            .await?;
            if member.is_none() {
                return Ok(Err(AiSaveRefusal::NotMember));
            }
        }
        let reconnect = match input.connection_id {
            None => None,
            Some(id) => match Self::load_reconnect_on(conn, input, id).await? {
                Ok(found) => Some(found),
                Err(refusal) => return Ok(Err(refusal)),
            },
        };
        let connection_id = reconnect.as_ref().map_or_else(new_id, |r| r.connection_id);
        let grant_id = reconnect.as_ref().map_or_else(new_id, |r| r.grant_id);

        let mut agent_ids = input.agent_ids.clone();
        agent_ids.sort_unstable();
        agent_ids.dedup();
        for agent_id in &agent_ids {
            let found: Option<String> =
                sqlx::query_scalar("SELECT id FROM agents WHERE company_id = ? AND id = ?")
                    .bind(&company)
                    .bind(agent_id.to_string())
                    .fetch_optional(&mut *conn)
                    .await?;
            if found.is_none() {
                return Ok(Err(AiSaveRefusal::ForeignAgent));
            }
        }

        let secret_id = match &input.credential {
            None => None,
            Some(material) => {
                let current = reconnect.as_ref().and_then(|r| r.secret_id);
                match self
                    .store_ai_credential_on(conn, input, grant_id, current, material)
                    .await?
                {
                    Ok(id) => Some(id),
                    Err(refusal) => return Ok(Err(refusal)),
                }
            }
        };
        let refs_json = match secret_id {
            Some(id) => json!([{
                "secretId": id.to_string(),
                "configPath": CREDENTIAL_PATH,
                "required": true,
                "versionSelector": "latest",
            }]),
            None => json!([]),
        }
        .to_string();

        if let Some(existing) = &reconnect {
            let mut config = existing.config.clone();
            config["aiIsolatedSubscription"] = json!(input.is_signed_in_apart);
            sqlx::query(
                "UPDATE tool_connections SET enabled = 1, status = 'active', \
                 health_status = 'ok', health_message = NULL, config = ?, updated_at = ? \
                 WHERE company_id = ? AND id = ?",
            )
            .bind(config.to_string())
            .bind(&stamp)
            .bind(&company)
            .bind(connection_id.to_string())
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "UPDATE connection_grants SET status = 'active', provider_tenant = '{}', \
                 credential_secret_refs = ?, revoked_at = NULL, updated_at = ? \
                 WHERE company_id = ? AND id = ?",
            )
            .bind(&refs_json)
            .bind(&stamp)
            .bind(&company)
            .bind(grant_id.to_string())
            .execute(&mut *conn)
            .await?;
        } else {
            let application_id = Self::ensure_ai_application_on(conn, input, &stamp).await?;
            let mut ai = json!({ "provider": input.provider, "method": input.method });
            if let Some(routing) = &input.routing {
                ai["routing"] = routing.clone();
            }
            let config = json!({
                "sourceTemplateKey": input.catalog_slug,
                "ai": ai,
                "aiIsolatedSubscription": input.is_signed_in_apart,
            });
            sqlx::query(
                "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
                 connection_purpose, transport, auth_kind, credential_policy, status, enabled, \
                 health_status, config, created_by_user_id, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, 'ai', 'runtime_auth', 'api_key', ?, 'active', 1, \
                 'ok', ?, ?, ?, ?)",
            )
            .bind(connection_id.to_string())
            .bind(&company)
            .bind(application_id)
            .bind(&input.name)
            .bind(format!("ai-{connection_id}"))
            .bind(if input.personal { "per_user" } else { "shared" })
            .bind(config.to_string())
            .bind(&input.user_id)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
                 subject_user_id, is_default, provider_tenant, credential_secret_refs, status, \
                 created_by_user_id, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, '{}', ?, 'active', ?, ?, ?)",
            )
            .bind(grant_id.to_string())
            .bind(&company)
            .bind(connection_id.to_string())
            .bind(if input.personal {
                "user"
            } else {
                "organization"
            })
            .bind(input.personal.then_some(input.user_id.as_str()))
            .bind(i64::from(!input.personal))
            .bind(&refs_json)
            .bind(&input.user_id)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *conn)
            .await?;
        }

        let bindings: Vec<SecretRef> = secret_id
            .into_iter()
            .map(|secret_id| SecretRef {
                secret_id,
                config_path: CREDENTIAL_PATH.to_owned(),
                version_selector: Some("latest".to_owned()),
                required: Some(true),
                label: None,
                projection_class: None,
                projection_allowlist_key: None,
            })
            .collect();
        self.apply_connection_credential_bindings_on(
            conn,
            input.company_id,
            connection_id,
            &bindings,
        )
        .await?;

        if input.personal && input.routing.is_none() {
            sqlx::query(
                "INSERT INTO ai_provider_defaults \
                 (id, company_id, user_id, provider, grant_id, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (company_id, user_id, provider) DO NOTHING",
            )
            .bind(new_id().to_string())
            .bind(&company)
            .bind(&input.user_id)
            .bind(&input.provider)
            .bind(grant_id.to_string())
            .bind(&stamp)
            .execute(&mut *conn)
            .await?;
        }
        if reconnect.is_none() {
            let targets: Vec<(&str, String)> = if input.all_agents {
                vec![("company", company.clone())]
            } else {
                agent_ids
                    .iter()
                    .map(|id| ("agent", id.to_string()))
                    .collect()
            };
            for (target_type, target_id) in targets {
                sqlx::query(
                    "INSERT INTO tool_connection_installs (id, company_id, connection_id, \
                     target_type, target_id, created_by_user_id, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(new_id().to_string())
                .bind(&company)
                .bind(connection_id.to_string())
                .bind(target_type)
                .bind(target_id)
                .bind(&input.user_id)
                .bind(&stamp)
                .execute(&mut *conn)
                .await?;
            }
        }
        self.log_activity_on(
            conn,
            input.company_id,
            &input.actor_type,
            &input.actor_id,
            if reconnect.is_some() {
                "ai_connection.reconnected"
            } else {
                "ai_connection.connected"
            },
            "tool_connection",
            &connection_id.to_string(),
            input.actor_agent_id,
            input.actor_run_id,
            &json!({
                "provider": input.provider,
                "method": input.method,
                "grantId": grant_id.to_string(),
            }),
        )
        .await?;
        Ok(Ok((connection_id, grant_id)))
    }

    /// Reconnect target plus the TS immutability rules, in order.
    async fn load_reconnect_on(
        conn: &mut sqlx::AnyConnection,
        input: &SaveAiConnection,
        connection_id: Uuid,
    ) -> StoreResult<Result<Reconnect, AiSaveRefusal>> {
        let row = sqlx::query(
            "SELECT c.config, g.id AS grant_id, g.kind, g.subject_user_id, \
             g.created_by_user_id, g.credential_secret_refs, g.updated_at \
             FROM tool_connections c \
             JOIN connection_grants g \
               ON g.company_id = c.company_id AND g.connection_id = c.id \
             WHERE c.company_id = ? AND c.id = ? AND c.connection_purpose = 'ai' \
             ORDER BY g.created_at, g.id LIMIT 1",
        )
        .bind(input.company_id.to_string())
        .bind(connection_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else {
            return Ok(Err(AiSaveRefusal::NotFound));
        };
        let personal = text(&row, "kind")? == "user";
        let user = Some(input.user_id.as_str());
        if opt_text(&row, "created_by_user_id")?.as_deref() != user
            || (personal && opt_text(&row, "subject_user_id")?.as_deref() != user)
        {
            return Ok(Err(AiSaveRefusal::NotOwner));
        }
        let config = stored_json("config", &text(&row, "config")?)?;
        let ai = &config["ai"];
        if ai["provider"] != input.provider.as_str() {
            return Ok(Err(AiSaveRefusal::ProviderChanged));
        }
        if ai.get("routing") != input.routing.as_ref() {
            return Ok(Err(AiSaveRefusal::RoutingChanged));
        }
        if ai["method"] != input.method.as_str() || personal != input.personal {
            return Ok(Err(AiSaveRefusal::MethodOrOwnershipChanged));
        }
        // Canonical UTC stamps: lexical order is time order.
        if text(&row, "updated_at")? > fmt_time(input.attempt_started_at) {
            return Ok(Err(AiSaveRefusal::ChangedSinceStart));
        }
        let refs = stored_json(
            "credential_secret_refs",
            &text(&row, "credential_secret_refs")?,
        )?;
        let secret_id = refs
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["configPath"] == CREDENTIAL_PATH)
            .and_then(|r| r["secretId"].as_str())
            .map(|raw| stored_uuid("secretId", raw))
            .transpose()?;
        Ok(Ok(Reconnect {
            connection_id,
            grant_id: stored_uuid("grant_id", &text(&row, "grant_id")?)?,
            config,
            secret_id,
        }))
    }

    /// Rotate this grant's private slot, or create it. A secret the
    /// grant merely points at (adopted, used elsewhere) is never
    /// overwritten: the grant gets its own slot instead.
    async fn store_ai_credential_on(
        &self,
        conn: &mut sqlx::AnyConnection,
        input: &SaveAiConnection,
        grant_id: Uuid,
        current: Option<Uuid>,
        material: &AiCredentialMaterial,
    ) -> StoreResult<Result<Uuid, AiSaveRefusal>> {
        let company = input.company_id.to_string();
        let key = slot_key(grant_id);
        let shared_name = format!("ai-{grant_id}");
        if let Some(secret_id) = current {
            let source = sqlx::query(
                "SELECT s.name, d.key FROM company_secrets s \
                 LEFT JOIN user_secret_definitions d ON d.id = s.user_secret_definition_id \
                 WHERE s.company_id = ? AND s.id = ? AND s.deleted_at IS NULL",
            )
            .bind(&company)
            .bind(secret_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            let private = match &source {
                None => false,
                Some(row) if input.personal => {
                    opt_text(row, "key")?.as_deref() == Some(key.as_str())
                }
                Some(row) => text(row, "name")? == shared_name,
            };
            if private {
                Self::rotate_secret_on(
                    conn,
                    secret_id,
                    &material.ciphertext,
                    &material.value_sha256,
                    &material.fingerprint_sha256,
                    Some(&input.user_id),
                    None,
                )
                .await?;
                return Ok(Ok(secret_id));
            }
        }
        let mut secret = NewSecret {
            company_id: input.company_id,
            name: shared_name,
            key: None,
            scope: "company".to_owned(),
            ciphertext: material.ciphertext.clone(),
            created_by_user_id: Some(input.user_id.clone()),
            provider: None,
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: None,
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: material.value_sha256.clone(),
            fingerprint_sha256: material.fingerprint_sha256.clone(),
        };
        if input.personal {
            let definition_id = match Self::ai_slot_definition_on(conn, input, &key).await? {
                Ok(id) => id,
                Err(refusal) => return Ok(Err(refusal)),
            };
            secret.scope = "user".to_owned();
            // This schema wants secret names unique per scope (TS does
            // not); two accounts, or an adopted and a private slot of
            // one account, may share a display name.
            let slot = Uuid::new_v4();
            secret.name = format!("{} ({}) {slot}", input.name, input.user_id);
            secret.key = Some(format!("user.{key}.{slot}"));
            secret.owner_user_id = Some(input.user_id.clone());
            secret.user_secret_definition_id = Some(definition_id);
        }
        Ok(Ok(Self::insert_secret_on(conn, &secret).await?))
    }

    async fn ai_slot_definition_on(
        conn: &mut sqlx::AnyConnection,
        input: &SaveAiConnection,
        key: &str,
    ) -> StoreResult<Result<String, AiSaveRefusal>> {
        let company = input.company_id.to_string();
        let existing = sqlx::query(
            "SELECT id, created_by_user_id, deleted_at, status, provider, \
             provider_config_id, managed_mode FROM user_secret_definitions \
             WHERE company_id = ? AND key = ? ORDER BY created_at DESC, id LIMIT 1",
        )
        .bind(&company)
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(row) = existing {
            let intact = opt_text(&row, "created_by_user_id")?.as_deref()
                == Some(input.user_id.as_str())
                && opt_text(&row, "deleted_at")?.is_none()
                && text(&row, "status")? == "active"
                && text(&row, "provider")? == "local_encrypted"
                && opt_text(&row, "provider_config_id")?.is_none()
                && text(&row, "managed_mode")? == "paperclip_managed";
            return Ok(if intact {
                Ok(text(&row, "id")?)
            } else {
                Err(AiSaveRefusal::SlotTampered)
            });
        }
        let id = new_id().to_string();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO user_secret_definitions (id, company_id, key, name, status, provider, \
             managed_mode, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'active', 'local_encrypted', 'paperclip_managed', ?, ?, ?)",
        )
        .bind(&id)
        .bind(&company)
        .bind(key)
        .bind(&input.name)
        .bind(&input.user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!("user secret definition {key} already exists for this company"),
            )
        })?;
        Ok(Ok(id))
    }

    /// Provider application by catalog key, else by name, else new.
    async fn ensure_ai_application_on(
        conn: &mut sqlx::AnyConnection,
        input: &SaveAiConnection,
        stamp: &str,
    ) -> StoreResult<String> {
        let company = input.company_id.to_string();
        let key = format!("app-gallery:{}", input.catalog_slug);
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id FROM tool_applications \
             WHERE company_id = ? AND (application_key = ? OR name = ?) \
             ORDER BY CASE WHEN application_key = ? THEN 0 ELSE 1 END LIMIT 1",
        )
        .bind(&company)
        .bind(&key)
        .bind(&input.application_name)
        .bind(&key)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(id) = existing {
            return Ok(id);
        }
        let id = new_id().to_string();
        sqlx::query(
            "INSERT INTO tool_applications (id, company_id, application_key, name, type, \
             status, metadata, owner_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'mcp_http', 'active', ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&company)
        .bind(&key)
        .bind(&input.application_name)
        .bind(json!({ "sourceTemplateKey": input.catalog_slug }).to_string())
        .bind(&input.user_id)
        .bind(stamp)
        .bind(stamp)
        .execute(&mut *conn)
        .await?;
        Ok(id)
    }
}
