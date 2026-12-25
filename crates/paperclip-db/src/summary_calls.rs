//! The calls of a model that write the summaries of responsibilities, and
//! what each cost (W4-32; TS `services/responsibility-summary-generator.ts`).
//! Plan: `docs/plans/parity/w4-32-responsibility-summaries.md`.

use paperclip_domain::{new_id, now};
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::agent_timers::spent_on;
use super::fast_responses::{FastSettings, TABLE as CHOICE};
use super::model_calls::{
    Booking, INTERRUPTED, Kind, Opened, Receipt, Settled, book_on, is_same_on, reserve_on, took,
};
use super::{Store, StoreResult, fmt_time, opt_text, parse_time, parse_uuid, text};

/// So many are closed at a time.
const CHUNK: i64 = 50;
const KIND: Kind = Kind {
    usage: "responsibility_summary",
    key: "responsibility-summary",
    column: "responsibility_summary_invocation_id",
};

/// What is to be written, and for whom.
#[derive(Debug, Clone)]
pub struct SummaryAsk {
    pub company: Uuid,
    /// `where_things_stand` or `what_is_affecting_the_number`.
    pub feature: &'static str,
    /// The one that it is about, if not all.
    pub responsibility: Option<Uuid>,
    pub owner: String,
    /// Who looks at it.
    pub person: String,
    pub prompt_version: &'static str,
}

/// One that is on its way.
#[derive(Debug, Clone)]
pub struct SummaryCall {
    pub id: Uuid,
    company: Uuid,
    person: Option<String>,
    pub model: String,
    provider: String,
    started_at: OffsetDateTime,
}

/// Why nothing is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotAdmitted {
    /// The choice, the account or its secret changed since it was opened.
    Changed,
    /// The company may not spend.
    Blocked,
}

impl Store {
    /// Write a call down before it is sent, when nothing changed since its
    /// credential was opened and the company may still spend.
    pub async fn admit_summary(
        &self,
        ask: &SummaryAsk,
        settings: &FastSettings,
        opened: &Opened<'_>,
        provider: &str,
    ) -> StoreResult<Result<SummaryCall, NotAdmitted>> {
        let company = ask.company.to_string();
        let mut tx = self.begin_tree_write(ask.company).await?;
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM companies WHERE id = ?")
                .bind(company.clone())
                .fetch_optional(&mut *tx)
                .await?;
        if status.as_deref() != Some("active") {
            return Ok(Err(NotAdmitted::Blocked));
        }
        let Some(model) = &settings.model else {
            return Ok(Err(NotAdmitted::Changed));
        };
        if !is_same_on(&mut tx, CHOICE, ask.company, opened).await? {
            return Ok(Err(NotAdmitted::Changed));
        }
        let started_at = now();
        let spent = spent_on(&mut tx, ask.company, None, started_at).await?;
        if spent.is_some() {
            return Ok(Err(NotAdmitted::Blocked));
        }
        let (id, at) = (new_id(), fmt_time(started_at));
        sqlx::query(
            "INSERT INTO responsibility_summary_invocations (id, company_id, feature, \
               responsibility_id, owner_user_id, actor_type, actor_id, responsible_user_id, \
               connection_id, grant_id, provider, model, prompt_version, started_at) \
             VALUES (?, ?, ?, ?, ?, 'user', ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company)
        .bind(ask.feature)
        .bind(ask.responsibility.map(|id| id.to_string()))
        .bind(ask.owner.clone())
        .bind(ask.person.clone())
        .bind(ask.person.clone())
        .bind(opened.account.connection_id.clone())
        .bind(opened.account.grant_id.clone())
        .bind(provider.to_owned())
        .bind(model.clone())
        .bind(ask.prompt_version)
        .bind(at.clone())
        .execute(&mut *tx)
        .await?;
        reserve_on(&mut tx, KIND, ask.company, id, &at).await?;
        tx.commit().await?;
        Ok(Ok(SummaryCall {
            id,
            company: ask.company,
            person: Some(ask.person.clone()),
            model: model.clone(),
            provider: provider.to_owned(),
            started_at,
        }))
    }

    /// Book how one ended. Only the first end counts, but the cost of one that
    /// was given up is still taken when it comes.
    pub async fn settle_summary(&self, call: &SummaryCall, end: &Settled<'_>) -> StoreResult<()> {
        let (company, id) = (call.company.to_string(), call.id.to_string());
        let mut tx = self.begin_tree_write(call.company).await?;
        let current: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT status, error_code, cost_event_id FROM responsibility_summary_invocations \
             WHERE id = ? AND company_id = ?",
        )
        .bind(id.clone())
        .bind(company.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((status, error, event)) = current else {
            return Ok(());
        };
        if !end.counts_after(&status, error.as_deref()) {
            return Ok(());
        }
        let booking = Booking {
            company: call.company,
            call: call.id,
            person: call.person.as_deref(),
            agent: None,
            issue: None,
            maker: &call.provider,
            biller: &call.provider,
            model: &call.model,
            started_at: call.started_at,
        };
        let event = book_on(&mut tx, KIND, &booking, event, end).await?;
        let (receipt, finished) = (end.receipt, now());
        sqlx::query(
            "UPDATE responsibility_summary_invocations SET status = ?, error_code = ?, \
               cost_event_id = ?, provider_request_id = ?, input_tokens = ?, output_tokens = ?, \
               finished_at = ?, duration_ms = ? WHERE id = ? AND company_id = ?",
        )
        .bind(end.status())
        .bind(end.error.map(str::to_owned))
        .bind(event)
        .bind(receipt.request_id.clone())
        .bind(receipt.input_tokens)
        .bind(receipt.output_tokens)
        .bind(fmt_time(finished))
        .bind(took(call.started_at, finished))
        .bind(id)
        .bind(company)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Close what the server forgot when it stopped, with an unknown cost.
    pub async fn close_forgotten_summaries(&self, older: Duration) -> StoreResult<usize> {
        let rows = sqlx::query(
            "SELECT id, company_id, responsible_user_id, provider, model, started_at \
             FROM responsibility_summary_invocations \
             WHERE status = 'running' AND started_at < ? ORDER BY started_at, id LIMIT ?",
        )
        .bind(fmt_time(now() - older))
        .bind(CHUNK)
        .fetch_all(self.pool())
        .await?;
        let receipt = Receipt::default();
        let mut closed = 0;
        for row in &rows {
            let end = Settled {
                is_answered: false,
                error: Some(INTERRUPTED),
                is_free: false,
                receipt: &receipt,
            };
            let call = call_from(row)?;
            match self.settle_summary(&call, &end).await {
                Ok(()) => closed += 1,
                // The others are not to wait for this one.
                Err(err) => tracing::error!(id = %call.id, %err, "a summary is not closed"),
            }
        }
        Ok(closed)
    }
}

fn call_from(row: &AnyRow) -> StoreResult<SummaryCall> {
    Ok(SummaryCall {
        id: parse_uuid("id", &text(row, "id")?)?,
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        person: opt_text(row, "responsible_user_id")?,
        model: text(row, "model")?,
        provider: text(row, "provider")?,
        started_at: parse_time("started_at", &text(row, "started_at")?)?,
    })
}
