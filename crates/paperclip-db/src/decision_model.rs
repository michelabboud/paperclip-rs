//! Which shared connection answers small questions for the server, and what
//! each question cost (W4-25; TS `services/decision-models.ts`). Plan:
//! `docs/plans/parity/w4-25-decision-model.md`.
//!
//! A question is written down before it is sent, and its cost after that, so
//! none goes out that nobody knows of.

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::agent_timers::spent_on;
use super::resource_visibility::{ReadScope, issue_read_condition};
use super::{
    AiConnectionRow, Store, StoreResult, cost_exact_cents, fmt_time, int, new_id, now, opt_text,
    parse_time, parse_uuid, text,
};

/// So many forgotten questions are closed at a time.
const CHUNK: i64 = 100;
/// After every date that there is.
const LAST_DAY: &str = "9999-12-31T23:59:59.999Z";

#[derive(Debug, Clone)]
pub struct DecisionSettings {
    pub enabled: bool,
    /// Also for what no person asked for.
    pub allow_background: bool,
    /// The connection and its grant, both or none.
    pub account: Option<(Uuid, Uuid)>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub updated_at: String,
}

fn settings_from(row: &AnyRow) -> StoreResult<DecisionSettings> {
    let id = |column: &str| -> StoreResult<Option<Uuid>> {
        let id = opt_text(row, column)?;
        id.map(|id| parse_uuid(column, &id)).transpose()
    };
    Ok(DecisionSettings {
        enabled: int(row, "enabled")? != 0,
        allow_background: int(row, "allow_background")? != 0,
        account: id("connection_id")?.zip(id("grant_id")?),
        provider: opt_text(row, "provider")?,
        model: opt_text(row, "model")?,
        updated_at: text(row, "updated_at")?,
    })
}

/// What is to be saved.
#[derive(Debug)]
pub struct NewDecisionSettings<'a> {
    pub enabled: bool,
    /// `None` leaves it as it is.
    pub allow_background: Option<bool>,
    pub account: Option<(Uuid, Uuid)>,
    /// The provider and its model.
    pub model: Option<(&'a str, &'a str)>,
}

/// Who asks what, with what was found when the credential was opened.
#[derive(Debug)]
pub struct DecisionAsked<'a> {
    pub company: Uuid,
    pub feature: &'a str,
    pub person: &'a str,
    /// The person is the operator of this machine, who has no membership.
    pub is_operator: bool,
    pub settings: &'a DecisionSettings,
    pub account: &'a AiConnectionRow,
    /// The secret that was opened, and its version.
    pub secret: (Uuid, i64),
    pub question_types: &'a [&'a str],
}

/// A question that was sent, or is about to be.
#[derive(Debug, Clone)]
pub struct Invocation {
    pub id: Uuid,
    pub company: Uuid,
    pub provider: String,
    pub model: String,
    person: Option<String>,
    started_at: OffsetDateTime,
}

#[derive(Debug)]
pub enum Admitted {
    Started(Invocation),
    /// Something changed since the credential was opened.
    Changed,
    /// The company is stopped, or spent what it may.
    Blocked,
}

/// What the provider said about the cost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receipt {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub request_id: Option<String>,
    /// `None` when nobody knows.
    pub sub_cents: Option<i64>,
    /// The provider named the cost. Else it follows from a price list.
    pub is_reported: bool,
}

impl Receipt {
    pub fn status(&self) -> &'static str {
        match self.sub_cents {
            None => "unpriced",
            Some(_) if self.is_reported => "reported",
            Some(_) => "estimated",
        }
    }

    /// In cents, exactly.
    pub fn cents(&self) -> Option<String> {
        self.sub_cents.map(cost_exact_cents)
    }
}

/// How a question ended.
#[derive(Debug)]
pub struct Settled<'a> {
    pub is_answered: bool,
    pub error: Option<&'a str>,
    /// The provider refused it before it did anything.
    pub is_free: bool,
    pub receipt: &'a Receipt,
}

/// The end of a question that the server forgot, as it stopped meanwhile.
pub const INTERRUPTED: &str = "interrupted";

impl Store {
    pub async fn decision_settings(&self, company: Uuid) -> StoreResult<Option<DecisionSettings>> {
        let row = sqlx::query(
            "SELECT connection_id, grant_id, CAST(enabled AS BIGINT) AS enabled, \
               CAST(allow_background AS BIGINT) AS allow_background, provider, model, updated_at \
             FROM company_decision_models WHERE company_id = ?",
        )
        .bind(company.to_string())
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(settings_from).transpose()
    }

    /// Turn it off and keep the rest, when this is the account in use.
    pub async fn turn_off_decisions(
        &self,
        company: Uuid,
        account: (Uuid, Uuid),
        allow_background: Option<bool>,
    ) -> StoreResult<bool> {
        let done = sqlx::query(
            "UPDATE company_decision_models SET enabled = 0, \
               allow_background = COALESCE(?, allow_background), updated_at = ? \
             WHERE company_id = ? AND connection_id = ? AND grant_id = ?",
        )
        .bind(allow_background.map(i64::from))
        .bind(fmt_time(now()))
        .bind(company.to_string())
        .bind(account.0.to_string())
        .bind(account.1.to_string())
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn save_decision_settings(
        &self,
        company: Uuid,
        new: &NewDecisionSettings<'_>,
    ) -> StoreResult<()> {
        let allow = new.allow_background.map(i64::from);
        sqlx::query(
            "INSERT INTO company_decision_models (company_id, connection_id, grant_id, enabled, \
               allow_background, provider, model, updated_at) \
             VALUES (?, ?, ?, ?, COALESCE(?, 1), ?, ?, ?) \
             ON CONFLICT (company_id) DO UPDATE SET connection_id = excluded.connection_id, \
               grant_id = excluded.grant_id, enabled = excluded.enabled, \
               allow_background = COALESCE(?, company_decision_models.allow_background), \
               provider = excluded.provider, model = excluded.model, \
               updated_at = excluded.updated_at",
        )
        .bind(company.to_string())
        .bind(new.account.map(|account| account.0.to_string()))
        .bind(new.account.map(|account| account.1.to_string()))
        .bind(i64::from(new.enabled))
        .bind(allow)
        .bind(new.model.map(|model| model.0))
        .bind(new.model.map(|model| model.1))
        .bind(fmt_time(now()))
        .bind(allow)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Write a question down before it is sent, when nothing changed since
    /// its credential was opened and the company may still spend.
    pub async fn admit_decision(&self, asked: &DecisionAsked<'_>) -> StoreResult<Admitted> {
        let company = asked.company.to_string();
        let mut tx = self.begin_tree_write(asked.company).await?;
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM companies WHERE id = ?")
                .bind(company.clone())
                .fetch_optional(&mut *tx)
                .await?;
        if status.as_deref() != Some("active") {
            return Ok(Admitted::Blocked);
        }
        let (Some(provider), Some(model)) = (&asked.settings.provider, &asked.settings.model)
        else {
            return Ok(Admitted::Changed);
        };
        let account = asked.account;
        let same: Option<String> = sqlx::query_scalar(
            "SELECT m.company_id FROM company_decision_models m \
             JOIN tool_connections c ON c.id = m.connection_id AND c.company_id = m.company_id \
             JOIN connection_grants g ON g.id = m.grant_id AND g.company_id = m.company_id \
               AND g.connection_id = c.id \
             JOIN company_secrets s ON s.id = ? AND s.company_id = m.company_id \
             WHERE m.company_id = ? AND m.enabled = 1 AND m.updated_at = ? \
               AND m.connection_id = ? AND m.grant_id = ? \
               AND c.enabled = 1 AND c.status = 'active' AND c.health_status = 'ok' \
               AND c.config = ? AND g.kind = 'organization' AND g.status = 'active' \
               AND g.credential_secret_refs = ? \
               AND s.status = 'active' AND s.deleted_at IS NULL AND s.version = ? \
               AND (? = 1 OR EXISTS (SELECT 1 FROM company_memberships p \
                 WHERE p.company_id = m.company_id AND p.principal_type = 'user' \
                   AND p.principal_id = ? AND p.status = 'active')) \
               AND (NOT EXISTS (SELECT 1 FROM connection_grant_members a \
                   WHERE a.company_id = m.company_id AND a.grant_id = g.id) \
                 OR EXISTS (SELECT 1 FROM connection_grant_members a \
                   WHERE a.company_id = m.company_id AND a.grant_id = g.id \
                     AND a.subject_id = ?))",
        )
        .bind(asked.secret.0.to_string())
        .bind(company.clone())
        .bind(asked.settings.updated_at.clone())
        .bind(account.connection_id.clone())
        .bind(account.grant_id.clone())
        .bind(account.config_json.clone())
        .bind(account.credential_refs_json.clone())
        .bind(asked.secret.1)
        .bind(i64::from(asked.is_operator))
        .bind(asked.person)
        .bind(asked.person)
        .fetch_optional(&mut *tx)
        .await?;
        if same.is_none() {
            return Ok(Admitted::Changed);
        }
        let started_at = now();
        if spent_on(&mut tx, asked.company, None, started_at)
            .await?
            .is_some()
        {
            return Ok(Admitted::Blocked);
        }
        let (id, at) = (new_id(), fmt_time(started_at));
        sqlx::query(
            "INSERT INTO decision_invocations (id, company_id, feature, actor_type, actor_id, \
               responsible_user_id, connection_id, grant_id, provider, model, question_types, \
               started_at) VALUES (?, ?, ?, 'user', ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company.clone())
        .bind(asked.feature)
        .bind(asked.person)
        .bind(asked.person)
        .bind(account.connection_id.clone())
        .bind(account.grant_id.clone())
        .bind(provider.clone())
        .bind(model.clone())
        .bind(json!(asked.question_types).to_string())
        .bind(at.clone())
        .execute(&mut *tx)
        .await?;
        // No amount is set aside, as in TS without a limit that asks for it.
        // It says that the cost is still open.
        sqlx::query(
            "INSERT INTO budget_reservations (id, company_id, decision_invocation_id, \
               amount_sub_cents, state, provider_started_at, created_at) \
             VALUES (?, ?, ?, 0, 'held', ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company)
        .bind(id.to_string())
        .bind(at.clone())
        .bind(at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Admitted::Started(Invocation {
            id,
            company: asked.company,
            provider: provider.clone(),
            model: model.clone(),
            person: Some(asked.person.to_owned()),
            started_at,
        }))
    }

    /// Book how a question ended. Only the first end counts, but the cost of
    /// one that was given up is still taken when it comes.
    pub async fn settle_decision(
        &self,
        invocation: &Invocation,
        end: &Settled<'_>,
    ) -> StoreResult<()> {
        let (company, id) = (invocation.company.to_string(), invocation.id.to_string());
        let mut tx = self.begin_tree_write(invocation.company).await?;
        let current: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT status, error_code, cost_event_id FROM decision_invocations \
             WHERE id = ? AND company_id = ?",
        )
        .bind(id.clone())
        .bind(company.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, error, event)) = current else {
            return Ok(());
        };
        let receipt = end.receipt;
        let was_given_up = error.as_deref() == Some(INTERRUPTED) && receipt.sub_cents.is_some();
        if status != "running" && !was_given_up {
            return Ok(());
        }
        let finished = now();
        let event = match event {
            Some(event) => {
                sqlx::query(
                    "UPDATE cost_events SET amount_sub_cents = ?, cost_status = ?, \
                       input_tokens = ?, output_tokens = ?, provider_request_id = ? \
                     WHERE id = ? AND company_id = ? AND cost_status = 'unpriced'",
                )
                .bind(receipt.sub_cents.unwrap_or(0))
                .bind(receipt.status())
                .bind(receipt.input_tokens.unwrap_or(0))
                .bind(receipt.output_tokens.unwrap_or(0))
                .bind(receipt.request_id.clone())
                .bind(event.clone())
                .bind(company.clone())
                .execute(&mut *tx)
                .await?;
                event
            }
            None => {
                let event = new_id().to_string();
                // The maker of the model, which OpenRouter only sells.
                let maker = match invocation.provider.as_str() {
                    "openrouter" => "typesafe",
                    other => other,
                };
                sqlx::query(
                    "INSERT INTO cost_events (id, company_id, usage_kind, responsible_user_id, \
                       idempotency_key, provider, biller, billing_type, cost_status, model, \
                       input_tokens, output_tokens, amount_sub_cents, provider_request_id, \
                       occurred_at, created_at) \
                     VALUES (?, ?, 'decision', ?, ?, ?, ?, 'metered_api', ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(event.clone())
                .bind(company.clone())
                .bind(invocation.person.clone())
                .bind(format!("decision:{id}"))
                .bind(maker)
                .bind(invocation.provider.clone())
                .bind(receipt.status())
                .bind(invocation.model.clone())
                .bind(receipt.input_tokens.unwrap_or(0))
                .bind(receipt.output_tokens.unwrap_or(0))
                .bind(receipt.sub_cents.unwrap_or(0))
                .bind(receipt.request_id.clone())
                .bind(fmt_time(invocation.started_at))
                .bind(fmt_time(finished))
                .execute(&mut *tx)
                .await?;
                event
            }
        };
        let status = match (end.is_answered, receipt.sub_cents) {
            (true, _) => "succeeded",
            (false, None) => "unknown",
            (false, Some(_)) => "failed",
        };
        let took = (finished - invocation.started_at).whole_milliseconds();
        sqlx::query(
            "UPDATE decision_invocations SET status = ?, error_code = ?, cost_event_id = ?, \
               provider_request_id = ?, input_tokens = ?, output_tokens = ?, finished_at = ?, \
               duration_ms = ? WHERE id = ? AND company_id = ?",
        )
        .bind(status)
        .bind(end.error)
        .bind(event)
        .bind(receipt.request_id.clone())
        .bind(receipt.input_tokens)
        .bind(receipt.output_tokens)
        .bind(fmt_time(finished))
        .bind(i64::try_from(took.max(0)).unwrap_or(i64::MAX))
        .bind(id.clone())
        .bind(company.clone())
        .execute(&mut *tx)
        .await?;
        // It stays open while nobody knows the cost.
        if receipt.sub_cents.is_some() {
            sqlx::query(
                "UPDATE budget_reservations SET state = ?, settled_at = ? \
                 WHERE company_id = ? AND decision_invocation_id = ? AND state = 'held'",
            )
            .bind(if end.is_free { "released" } else { "settled" })
            .bind(fmt_time(finished))
            .bind(company)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Questions that nobody waits for any more.
    pub async fn forgotten_decisions(&self, older: Duration) -> StoreResult<Vec<Invocation>> {
        let rows = sqlx::query(
            "SELECT id, company_id, provider, model, responsible_user_id, started_at \
             FROM decision_invocations WHERE status = 'running' AND started_at < ? \
             ORDER BY started_at, id LIMIT ?",
        )
        .bind(fmt_time(now() - older))
        .bind(CHUNK)
        .fetch_all(self.pool())
        .await?;
        let one = |row: &AnyRow| {
            Ok(Invocation {
                id: parse_uuid("id", &text(row, "id")?)?,
                company: parse_uuid("company_id", &text(row, "company_id")?)?,
                provider: text(row, "provider")?,
                model: text(row, "model")?,
                person: opt_text(row, "responsible_user_id")?,
                started_at: parse_time("started_at", &text(row, "started_at")?)?,
            })
        };
        rows.iter().map(one).collect()
    }

    /// What was asked, the newest first. The task of one is shown to its
    /// readers.
    pub async fn decision_history(
        &self,
        company: Uuid,
        (from, to): (Option<&str>, Option<&str>),
        limit: usize,
        scope: &ReadScope,
    ) -> StoreResult<Vec<Value>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "SELECT d.id, d.feature, d.actor_type, d.responsible_user_id, u.name AS user_name, \
               d.agent_id, d.run_id, d.connection_id, d.provider, d.model, d.status, \
               d.error_code, d.started_at, d.finished_at, d.duration_ms, d.input_tokens, \
               d.output_tokens, i.id AS issue, i.identifier, e.cost_status, e.amount_sub_cents \
             FROM decision_invocations d \
             LEFT JOIN cost_events e ON e.id = d.cost_event_id AND e.company_id = d.company_id \
             LEFT JOIN \"user\" u ON u.id = d.responsible_user_id \
             LEFT JOIN issues i ON i.id = d.issue_id AND i.company_id = d.company_id AND {} \
             WHERE d.company_id = ? AND d.started_at >= ? AND d.started_at <= ? \
             ORDER BY d.started_at DESC, d.id DESC LIMIT ?",
            readable.sql
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for value in &readable.binds {
            query = query.bind(value.clone());
        }
        let rows = query
            .bind(company.to_string())
            .bind(from.unwrap_or("").to_owned())
            .bind(to.unwrap_or(LAST_DAY).to_owned())
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(entry_json).collect()
    }
}

fn entry_json(row: &AnyRow) -> StoreResult<Value> {
    use sqlx::Row as _;
    let issue = opt_text(row, "issue")?;
    let cost = opt_text(row, "cost_status")?;
    let amount: Option<i64> = row.try_get("amount_sub_cents")?;
    let cents = amount.filter(|_| cost.as_deref() != Some("unpriced"));
    Ok(json!({
        "id": text(row, "id")?,
        "feature": text(row, "feature")?,
        "actorType": text(row, "actor_type")?,
        "responsibleUserId": opt_text(row, "responsible_user_id")?,
        "userName": opt_text(row, "user_name")?,
        "issueIdentifier": opt_text(row, "identifier")?,
        "agentId": opt_text(row, "agent_id")?,
        "runId": opt_text(row, "run_id")?.filter(|_| issue.is_some()),
        "issueId": issue,
        "connectionId": text(row, "connection_id")?,
        "provider": text(row, "provider")?,
        "model": text(row, "model")?,
        "status": text(row, "status")?,
        "errorCode": opt_text(row, "error_code")?,
        "startedAt": text(row, "started_at")?,
        "finishedAt": opt_text(row, "finished_at")?,
        "durationMs": row.try_get::<Option<i64>, _>("duration_ms")?,
        "inputTokens": row.try_get::<Option<i64>, _>("input_tokens")?,
        "outputTokens": row.try_get::<Option<i64>, _>("output_tokens")?,
        "costCents": cents.map(cost_exact_cents),
        "costStatus": cost,
    }))
}
