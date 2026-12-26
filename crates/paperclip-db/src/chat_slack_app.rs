//! The app of a Slack connection, when Paperclip makes it (P119, plan
//! `docs/plans/parity/p119-slack-app.md`; TS `connectors/slack/setup/`).
//!
//! Each step is saved before Slack is asked for the next one, and only goes on
//! from where the last one ended. So nothing is made twice, also when two
//! people press the button or the server stops in between.

use paperclip_domain::{new_id, now};
use serde_json::Value;
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::chat_sending::{KeptSecret, keep_secret};
use super::{Store, StoreError, StoreResult, fmt_time, opt_json, opt_text, parse_uuid, text};

/// After that an app that is being made may be there or not.
const MAKING: Duration = Duration::seconds(60);
/// After that a greeting that was being sent may be there or not.
const SENDING: Duration = Duration::minutes(2);

/// Whether an account in Slack is somebody else's, or was taken off a
/// connection.
pub(crate) const TAKEN: &str = "SELECT 1 FROM chat_identity_links WHERE company_id = ? AND principal_id = ? \
       AND ((status = 'linked' AND COALESCE(paperclip_user_id, '') <> ?) \
         OR (endpoint_id = ? AND status = 'revoked')) LIMIT 1";

/// How the app and its bot are called in Slack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackNames {
    pub app: String,
    pub bot: String,
    pub command: String,
}

#[derive(Debug, Clone)]
pub struct SlackApp {
    pub endpoint: Uuid,
    pub company: Uuid,
    pub method: String,
    pub names: SlackNames,
    /// None before it is begun.
    pub status: Option<String>,
    pub error: Option<String>,
    pub request: Option<String>,
    pub manifest: Option<Value>,
    pub callback: Option<String>,
    pub app_id: Option<String>,
    pub client_id: Option<String>,
    /// Encrypted, as the next one.
    pub client_secret: Option<String>,
    pub bot_token: Option<String>,
    pub workspace: Option<String>,
    pub bot_user: Option<String>,
    pub account: Option<SlackAccount>,
}

/// Who installed the app.
#[derive(Debug, Clone)]
pub struct SlackAccount {
    pub id: String,
    pub person: String,
    pub is_linked: bool,
    pub welcome: String,
    pub verification: String,
}

/// An installation that is under way.
#[derive(Debug, Clone)]
pub struct SlackInstall {
    pub app: SlackApp,
    pub person: String,
    pub session: String,
    pub is_over: bool,
}

/// What Slack told of an app that it made.
#[derive(Debug, Clone)]
pub struct MadeApp {
    pub id: String,
    pub client_id: String,
    pub client_secret: String,
    pub signing_secret: KeptSecret,
}

/// What an installation gave.
#[derive(Debug, Clone)]
pub struct Installed {
    pub workspace: String,
    pub bot_user: String,
    pub bot_token: String,
    pub account: String,
    pub person: String,
}

/// Something to be said to who installed an app.
#[derive(Debug, Clone)]
pub struct Greeting {
    pub endpoint: Uuid,
    pub company: Uuid,
    /// Else that the connection works.
    pub is_welcome: bool,
    pub account: String,
    pub agent_name: String,
    pub bot_token: Uuid,
}

const COLUMNS: &str = "s.endpoint_id, s.company_id, s.method, s.app_name, s.bot_name, s.command, \
     CASE WHEN s.status = 'creating' AND s.updated_at < ? THEN 'uncertain' ELSE s.status END \
       AS status, \
     CASE WHEN s.status = 'creating' AND s.updated_at < ? THEN 'slack_creation_uncertain' \
       ELSE s.error_code END AS error_code, \
     s.request_id, s.manifest, s.callback_uri, s.app_id, s.client_id, s.client_secret_enc, \
     s.bot_token_enc, s.workspace_id, s.bot_user_id, s.account_id, s.account_person, \
     s.account_status, s.welcome_status, s.verification_status";

fn slack_app(row: &AnyRow) -> StoreResult<SlackApp> {
    let some = |column: &str| opt_text(row, column);
    let account = match (some("account_id")?, some("account_person")?) {
        (Some(id), Some(person)) => Some(SlackAccount {
            id,
            person,
            is_linked: some("account_status")?.as_deref() == Some("linked"),
            welcome: some("welcome_status")?.unwrap_or_default(),
            verification: some("verification_status")?.unwrap_or_default(),
        }),
        _ => None,
    };
    Ok(SlackApp {
        endpoint: parse_uuid("endpoint_id", &text(row, "endpoint_id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        method: text(row, "method")?,
        names: SlackNames {
            app: text(row, "app_name")?,
            bot: text(row, "bot_name")?,
            command: text(row, "command")?,
        },
        status: some("status")?,
        error: some("error_code")?,
        request: some("request_id")?,
        manifest: opt_json(row, "manifest")?,
        callback: some("callback_uri")?,
        app_id: some("app_id")?,
        client_id: some("client_id")?,
        client_secret: some("client_secret_enc")?,
        bot_token: some("bot_token_enc")?,
        workspace: some("workspace_id")?,
        bot_user: some("bot_user_id")?,
        account,
    })
}

fn changed() -> StoreError {
    StoreError::Conflict("Slack setup changed. Resume the saved connection.".to_owned())
}

impl Store {
    pub async fn slack_app(&self, endpoint: Uuid) -> StoreResult<Option<SlackApp>> {
        let sql = format!("SELECT {COLUMNS} FROM chat_slack_apps s WHERE s.endpoint_id = ?");
        let late = fmt_time(now() - MAKING);
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(late.clone())
            .bind(late)
            .bind(endpoint.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(slack_app).transpose()
    }

    /// Says how a new connection gets its app, and what it is called.
    pub async fn plan_slack_app(
        &self,
        (company, endpoint): (Uuid, Uuid),
        method: &str,
        names: &SlackNames,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO chat_slack_apps (endpoint_id, company_id, method, app_name, bot_name, \
               command, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(endpoint.to_string())
        .bind(company.to_string())
        .bind(method.to_owned())
        .bind(names.app.clone())
        .bind(names.bot.clone())
        .bind(names.command.clone())
        .bind(stamp.clone())
        .bind(stamp)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Changes that as long as no app is begun. Afterwards one can only go on
    /// by hand, which ends what was begun.
    pub async fn replan_slack_app(
        &self,
        endpoint: Uuid,
        method: Option<&str>,
        names: Option<&SlackNames>,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let had_one: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM chat_slack_apps \
             WHERE endpoint_id = ? AND app_id IS NOT NULL AND status <> 'removed'",
        )
        .bind(endpoint.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let stamp = fmt_time(now());
        let is_by_hand = names.is_none() && matches!(method, Some("manual" | "existing"));
        let new = |of: fn(&SlackNames) -> &String| names.map(of).cloned();
        let set = sqlx::query(
            "UPDATE chat_slack_apps SET method = COALESCE(?, method), \
               app_name = COALESCE(?, app_name), bot_name = COALESCE(?, bot_name), \
               command = COALESCE(?, command), updated_at = ?, \
               client_secret_enc = NULL, bot_token_enc = NULL, install_hash = NULL, \
               status = CASE WHEN status IS NULL OR status = 'failed' THEN status \
                 ELSE 'removed' END \
             WHERE endpoint_id = ? AND EXISTS (SELECT 1 FROM chat_endpoints e \
                 WHERE e.id = chat_slack_apps.endpoint_id AND e.status = 'draft' \
                   AND e.bot_external_id IS NULL) \
               AND (status IS NULL OR status = 'failed' OR ? = 1)",
        )
        .bind(method.map(str::to_owned))
        .bind(new(|names| &names.app))
        .bind(new(|names| &names.bot))
        .bind(new(|names| &names.command))
        .bind(stamp)
        .bind(endpoint.to_string())
        .bind(i64::from(is_by_hand))
        .execute(&mut *tx)
        .await?;
        if set.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "Slack app details are locked once the app is begun or connected".to_owned(),
            ));
        }
        if had_one.is_some() {
            // What it signed with, and that Slack reached us for it.
            sqlx::query(
                "UPDATE chat_endpoints SET webhook_verified_at = NULL, \
                   signing_secret_id = CASE WHEN EXISTS (SELECT 1 FROM company_secrets c \
                     WHERE c.id = chat_endpoints.signing_secret_id \
                       AND c.name = 'chat-' || chat_endpoints.id || '-ingress') \
                     THEN NULL ELSE signing_secret_id END \
                 WHERE id = ?",
            )
            .bind(endpoint.to_string())
            .execute(&mut *tx)
            .await?;
        }
        Ok(tx.commit().await?)
    }

    /// Forgets the secrets of an app whose connection is removed.
    pub async fn forget_slack_app(&self, endpoint: Uuid) -> StoreResult<()> {
        sqlx::query(
            "UPDATE chat_slack_apps SET status = 'removed', client_secret_enc = NULL, \
               bot_token_enc = NULL, install_hash = NULL, updated_at = ? WHERE endpoint_id = ?",
        )
        .bind(fmt_time(now()))
        .bind(endpoint.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Begins to make an app. False when it is begun already. `is_not_there`
    /// says that somebody looked in Slack for the one that may have been made.
    pub async fn begin_slack_app(
        &self,
        endpoint: Uuid,
        (request, is_not_there): (Uuid, bool),
        (manifest, callback): (&Value, &str),
        by: &str,
    ) -> StoreResult<bool> {
        let at = now();
        let set = sqlx::query(
            "UPDATE chat_slack_apps SET status = 'creating', error_code = NULL, request_id = ?, \
               manifest = ?, callback_uri = ?, created_by = ?, updated_at = ? \
             WHERE endpoint_id = ? AND method = 'automatic' AND app_id IS NULL \
               AND COALESCE(request_id, '') <> ? \
               AND EXISTS (SELECT 1 FROM chat_endpoints e \
                 WHERE e.id = chat_slack_apps.endpoint_id AND e.status = 'draft' \
                   AND e.bot_external_id IS NULL) \
               AND (status IS NULL OR status = 'failed' OR (? = 1 AND (status = 'uncertain' \
                 OR (status = 'creating' AND updated_at < ?))))",
        )
        .bind(request.to_string())
        .bind(manifest.to_string())
        .bind(callback.to_owned())
        .bind(by.to_owned())
        .bind(fmt_time(at))
        .bind(endpoint.to_string())
        .bind(request.to_string())
        .bind(i64::from(is_not_there))
        .bind(fmt_time(at - MAKING))
        .execute(self.pool())
        .await?;
        Ok(set.rows_affected() > 0)
    }

    /// Keeps the app that Slack made, with what it signs with, when the
    /// connection still waits for it. Its events are still to be set.
    pub async fn slack_app_made(
        &self,
        app: &SlackApp,
        made: &MadeApp,
        by: Option<&str>,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let mut tx = self.begin_write().await?;
        let set = sqlx::query(
            "UPDATE chat_slack_apps SET status = 'install', app_id = ?, client_id = ?, \
               client_secret_enc = ?, error_code = 'slack_manifest_update_pending', \
               updated_at = ? \
             WHERE endpoint_id = ? AND request_id = ? AND app_id IS NULL \
               AND status IN ('creating', 'uncertain') \
               AND EXISTS (SELECT 1 FROM chat_endpoints e \
                 WHERE e.id = chat_slack_apps.endpoint_id AND e.status = 'draft' \
                   AND e.bot_external_id IS NULL)",
        )
        .bind(made.id.clone())
        .bind(made.client_id.clone())
        .bind(made.client_secret.clone())
        .bind(stamp.clone())
        .bind(app.endpoint.to_string())
        .bind(app.request.clone())
        .execute(&mut *tx)
        .await?;
        if set.rows_affected() == 0 {
            return Err(changed());
        }
        let signing = keep_secret(&mut tx, app.company, &made.signing_secret, by).await?;
        sqlx::query("UPDATE chat_endpoints SET signing_secret_id = ?, updated_at = ? WHERE id = ?")
            .bind(signing)
            .bind(stamp)
            .bind(app.endpoint.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx.commit().await?)
    }

    /// Notes how the last step went. The app stays where it is without a
    /// `status`.
    pub async fn note_slack_app(
        &self,
        app: &SlackApp,
        status: Option<&str>,
        error: Option<&str>,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE chat_slack_apps SET status = COALESCE(?, status), error_code = ?, \
               updated_at = ? \
             WHERE endpoint_id = ? AND request_id = ? AND status <> 'removed'",
        )
        .bind(status.map(str::to_owned))
        .bind(error.map(str::to_owned))
        .bind(fmt_time(now()))
        .bind(app.endpoint.to_string())
        .bind(app.request.clone())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Lets somebody install the app until then, in place of whoever was at it.
    pub async fn begin_slack_install(
        &self,
        app: &SlackApp,
        hash: &str,
        (person, session): (&str, &str),
        until: OffsetDateTime,
    ) -> StoreResult<()> {
        let set = sqlx::query(
            "UPDATE chat_slack_apps SET install_hash = ?, install_person = ?, \
               install_session = ?, install_until = ?, error_code = NULL, updated_at = ? \
             WHERE endpoint_id = ? AND request_id = ? AND app_id IS NOT NULL \
               AND status <> 'removed'",
        )
        .bind(hash.to_owned())
        .bind(person.to_owned())
        .bind(session.to_owned())
        .bind(fmt_time(until))
        .bind(fmt_time(now()))
        .bind(app.endpoint.to_string())
        .bind(app.request.clone())
        .execute(self.pool())
        .await?;
        match set.rows_affected() {
            0 => Err(changed()),
            _ => Ok(()),
        }
    }

    pub async fn slack_install(&self, hash: &str) -> StoreResult<Option<SlackInstall>> {
        let at = now();
        let late = fmt_time(at - MAKING);
        let sql = format!(
            "SELECT {COLUMNS}, s.install_person, s.install_session, s.install_until \
             FROM chat_slack_apps s WHERE s.install_hash = ?"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(late.clone())
            .bind(late)
            .bind(hash.to_owned())
            .fetch_optional(self.pool())
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(SlackInstall {
            app: slack_app(&row)?,
            person: text(&row, "install_person")?,
            session: text(&row, "install_session")?,
            is_over: text(&row, "install_until")? <= fmt_time(at),
        }))
    }

    /// Uses up an installation. False when somebody did before.
    pub async fn end_slack_install(&self, hash: &str) -> StoreResult<bool> {
        let set =
            sqlx::query("UPDATE chat_slack_apps SET install_hash = NULL WHERE install_hash = ?")
                .bind(hash.to_owned())
                .execute(self.pool())
                .await?;
        Ok(set.rows_affected() > 0)
    }

    /// Keeps what an installation gave. Who is linked already stays so.
    pub async fn slack_app_installed(&self, app: &SlackApp, got: &Installed) -> StoreResult<()> {
        let set = sqlx::query(
            "UPDATE chat_slack_apps SET status = 'credentials_saved', error_code = NULL, \
               workspace_id = ?, bot_user_id = ?, bot_token_enc = ?, updated_at = ?, \
               account_person = CASE WHEN account_status = 'linked' THEN account_person \
                 ELSE ? END, \
               welcome_status = CASE WHEN account_status = 'linked' THEN welcome_status \
                 ELSE 'pending' END, \
               verification_status = CASE WHEN account_status = 'linked' \
                 THEN verification_status ELSE 'pending' END, \
               account_id = CASE WHEN account_status = 'linked' THEN account_id ELSE ? END, \
               account_status = CASE WHEN account_status = 'linked' THEN 'linked' \
                 ELSE 'pending' END \
             WHERE endpoint_id = ? AND request_id = ? AND status <> 'removed'",
        )
        .bind(got.workspace.clone())
        .bind(got.bot_user.clone())
        .bind(got.bot_token.clone())
        .bind(fmt_time(now()))
        .bind(got.person.clone())
        .bind(got.account.clone())
        .bind(app.endpoint.to_string())
        .bind(app.request.clone())
        .execute(self.pool())
        .await?;
        match set.rows_affected() {
            0 => Err(changed()),
            _ => Ok(()),
        }
    }

    /// Links an account in Slack to who they are here. A link that somebody
    /// else has, or that was taken away, stays as it is.
    pub async fn link_slack_account(
        &self,
        (company, endpoint): (Uuid, Uuid),
        principal: Uuid,
        person: &str,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let (company, endpoint) = (company.to_string(), endpoint.to_string());
        let principal = principal.to_string();
        let may: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM company_memberships WHERE company_id = ? AND principal_type = 'user' \
               AND principal_id = ? AND status = 'active' \
               AND COALESCE(membership_role, '') <> 'viewer'",
        )
        .bind(company.clone())
        .bind(person.to_owned())
        .fetch_optional(&mut *tx)
        .await?;
        let taken: Option<i64> = sqlx::query_scalar(TAKEN)
            .bind(company.clone())
            .bind(principal.clone())
            .bind(person.to_owned())
            .bind(endpoint.clone())
            .fetch_optional(&mut *tx)
            .await?;
        if may.is_none() {
            return Err(StoreError::NotFound(format!("member {person}")));
        }
        if taken.is_some() {
            return Err(StoreError::Conflict(
                "This Slack account has an existing link".to_owned(),
            ));
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO chat_identity_links (id, company_id, endpoint_id, principal_id, \
               paperclip_user_id, status, confirmed_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'linked', ?, ?, ?) \
             ON CONFLICT (endpoint_id, principal_id) DO UPDATE SET status = 'linked', \
               paperclip_user_id = excluded.paperclip_user_id, confirmation_token_hash = NULL, \
               expires_at = NULL, revoked_at = NULL, updated_at = excluded.updated_at, \
               confirmed_at = COALESCE(chat_identity_links.confirmed_at, excluded.confirmed_at)",
        )
        .bind(new_id().to_string())
        .bind(company)
        .bind(endpoint.clone())
        .bind(principal.clone())
        .bind(person.to_owned())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(stamp.clone())
        .execute(&mut *tx)
        .await?;
        // When it is who installed the app.
        sqlx::query(
            "UPDATE chat_slack_apps SET account_status = 'linked', updated_at = ? \
             WHERE endpoint_id = ? AND account_person = ? AND account_status = 'pending' \
               AND account_id = (SELECT external_id FROM chat_external_principals WHERE id = ?)",
        )
        .bind(stamp)
        .bind(endpoint)
        .bind(person.to_owned())
        .bind(principal)
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
    }

    /// The connection has all it needs of the app now.
    pub async fn slack_app_connected(&self, app: &SlackApp) -> StoreResult<()> {
        sqlx::query(
            "UPDATE chat_slack_apps SET status = 'configured', error_code = NULL, \
               bot_token_enc = NULL, updated_at = ? \
             WHERE endpoint_id = ? AND request_id = ? AND status = 'credentials_saved' \
               AND COALESCE(bot_token_enc, '') = COALESCE(?, '')",
        )
        .bind(fmt_time(now()))
        .bind(app.endpoint.to_string())
        .bind(app.request.clone())
        .bind(app.bot_token.clone())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Takes the next greeting to send. Nobody else gets it, and one that may
    /// have gone out does not come again.
    pub async fn take_slack_greeting(&self) -> StoreResult<Option<Greeting>> {
        let at = now();
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "UPDATE chat_slack_apps SET \
               welcome_status = CASE WHEN welcome_status = 'sending' THEN 'uncertain' \
                 ELSE welcome_status END, \
               verification_status = CASE WHEN verification_status = 'sending' \
                 THEN 'uncertain' ELSE verification_status END \
             WHERE status = 'configured' AND account_status = 'linked' AND updated_at < ? \
               AND (welcome_status = 'sending' OR verification_status = 'sending')",
        )
        .bind(fmt_time(at - SENDING))
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(
            "SELECT s.endpoint_id, s.company_id, s.account_id, s.welcome_status, a.name, \
               e.bot_token_secret_id \
             FROM chat_slack_apps s JOIN chat_endpoints e ON e.id = s.endpoint_id \
             JOIN agents a ON a.id = e.assigned_agent_id \
             WHERE s.status = 'configured' AND s.account_status = 'linked' \
               AND e.status IN ('verifying', 'active') AND e.allow_direct_messages = 1 \
               AND e.bot_token_secret_id IS NOT NULL \
               AND (s.welcome_status = 'pending' OR (s.verification_status = 'pending' \
                 AND s.welcome_status <> 'sending' AND e.webhook_verified_at IS NOT NULL)) \
               AND EXISTS (SELECT 1 FROM chat_identity_links l \
                 JOIN chat_external_principals p ON p.id = l.principal_id \
                   AND p.external_id = s.account_id \
                 JOIN company_memberships m ON m.company_id = s.company_id \
                   AND m.principal_type = 'user' AND m.principal_id = s.account_person \
                   AND m.status = 'active' AND COALESCE(m.membership_role, '') <> 'viewer' \
                 WHERE l.endpoint_id = s.endpoint_id AND l.status = 'linked' \
                   AND l.paperclip_user_id = s.account_person) \
             ORDER BY s.updated_at, s.endpoint_id LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let id = |column: &str| parse_uuid(column, &text(&row, column)?);
        let greeting = Greeting {
            endpoint: id("endpoint_id")?,
            company: id("company_id")?,
            is_welcome: opt_text(&row, "welcome_status")?.as_deref() == Some("pending"),
            account: text(&row, "account_id")?,
            agent_name: text(&row, "name")?,
            bot_token: id("bot_token_secret_id")?,
        };
        say_of(&mut tx, &greeting, "sending").await?;
        tx.commit().await?;
        Ok(Some(greeting))
    }

    /// Notes what became of a greeting: `sent`, `failed` or `uncertain`.
    pub async fn slack_greeting_went(&self, greeting: &Greeting, how: &str) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        say_of(&mut tx, greeting, how).await?;
        Ok(tx.commit().await?)
    }
}

async fn say_of(conn: &mut sqlx::AnyConnection, greeting: &Greeting, how: &str) -> StoreResult<()> {
    let sql = match greeting.is_welcome {
        true => {
            "UPDATE chat_slack_apps SET welcome_status = ?, updated_at = ? WHERE endpoint_id = ?"
        }
        false => {
            "UPDATE chat_slack_apps SET verification_status = ?, updated_at = ? \
             WHERE endpoint_id = ?"
        }
    };
    sqlx::query(sql)
        .bind(how.to_owned())
        .bind(fmt_time(now()))
        .bind(greeting.endpoint.to_string())
        .execute(conn)
        .await?;
    Ok(())
}
