//! What a provider says that its projects or workspaces cost, day by day (P72;
//! TS `services/provider-billing-import.ts`).
//!
//! A report that is read again books only what is different.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, cost_exact_cents, fmt_time, int, new_id, now,
    p10_parse_sub_cents, text,
};

/// Events of this kind are only made here.
pub(super) const SOURCE: &str = "provider_cost_report";
/// Their keys begin so. Nobody else may use one.
pub(super) const KEYS: &str = "provider-report:";
/// A million dollars on one day of one project. Sums still have to fit.
const MOST_SUB_CENTS: i64 = 1_000_000_000_000_000;
/// So much of a project's id is in the words of an event.
const LONGEST_SHOWN: usize = 100;
const NEWER: &str = "A newer provider report was imported. Fetch the report again.";

/// Whose costs are read.
#[derive(Debug, Clone, Copy)]
pub struct CostAccount<'a> {
    pub company: Uuid,
    pub provider: &'a str,
    pub account: &'a str,
}

/// What a project or workspace cost on a day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyCost {
    /// `YYYY-MM-DD`
    pub day: String,
    pub scope: String,
    pub sub_cents: i64,
}

/// How often each day of each project was changed.
pub type Revisions = BTreeMap<(String, String), i64>;

/// Dollars in sub-cents, when they can be true.
pub fn from_dollars(value: &Value) -> Option<i64> {
    // OpenAI wrote nothing as "0E-6176" for a while.
    let said = value
        .as_str()
        .and_then(|said| said.trim().parse::<f64>().ok());
    if said == Some(0.0) {
        return Some(0);
    }
    let sum = Store::receipt_usd_sub_cents(value);
    sum.filter(|sum| (0..=MOST_SUB_CENTS).contains(sum))
}

/// Cents in sub-cents, when they can be true.
pub fn from_cents(value: &Value) -> Option<i64> {
    let sum = p10_parse_sub_cents(value).ok();
    sum.filter(|sum| (0..=MOST_SUB_CENTS).contains(sum))
}

impl Store {
    /// What was read before of the days from the first to before the last.
    pub async fn provider_cost_revisions(
        &self,
        of: CostAccount<'_>,
        (from, to): (&str, &str),
    ) -> StoreResult<Revisions> {
        let rows = sqlx::query(
            "SELECT day, scope_id, revision FROM provider_cost_snapshots \
             WHERE company_id = ? AND provider = ? AND account_id = ? AND day >= ? AND day < ?",
        )
        .bind(of.company.to_string())
        .bind(of.provider.to_owned())
        .bind(of.account.to_owned())
        .bind(from.to_owned())
        .bind(to.to_owned())
        .fetch_all(self.pool())
        .await?;
        let read = |row: &sqlx::any::AnyRow| {
            let at = (text(row, "day")?, text(row, "scope_id")?);
            Ok((at, int(row, "revision")?))
        };
        rows.iter().map(read).collect()
    }

    /// Book what is different from what was read before, all or nothing, and
    /// tell how many events that made. `seen` is what was there before the
    /// provider was asked: what somebody else read since is not undone.
    pub async fn apply_provider_costs(
        &self,
        of: CostAccount<'_>,
        days: &[DailyCost],
        seen: &Revisions,
    ) -> StoreResult<usize> {
        let mut tx = self.begin_write().await?;
        self.lock_invoice_company_on(&mut tx, of.company).await?;
        let mut count = 0;
        for cost in days {
            let before = sqlx::query(
                "SELECT id, amount_sub_cents, revision FROM provider_cost_snapshots \
                 WHERE company_id = ? AND provider = ? AND account_id = ? AND scope_id = ? \
                   AND day = ?",
            )
            .bind(of.company.to_string())
            .bind(of.provider.to_owned())
            .bind(of.account.to_owned())
            .bind(cost.scope.clone())
            .bind(cost.day.clone())
            .fetch_optional(&mut *tx)
            .await?;
            let (id, was, revision) = match &before {
                Some(row) => (
                    text(row, "id")?,
                    int(row, "amount_sub_cents")?,
                    int(row, "revision")?,
                ),
                None => (new_id().to_string(), 0, 0),
            };
            let change = cost.sub_cents - was;
            if before.is_some() && change == 0 {
                continue;
            }
            let at = (cost.day.clone(), cost.scope.clone());
            if seen.get(&at).copied().unwrap_or(0) != revision {
                return Err(StoreError::InvalidData(
                    "report".to_owned(),
                    NEWER.to_owned(),
                ));
            }
            let revision = revision + 1;
            let sql = "INSERT INTO provider_cost_snapshots (id, company_id, provider, account_id, \
                   scope_id, day, amount_sub_cents, revision, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (company_id, provider, account_id, scope_id, day) DO UPDATE \
                 SET amount_sub_cents = excluded.amount_sub_cents, revision = excluded.revision, \
                   updated_at = excluded.updated_at";
            sqlx::query(sql)
                .bind(id.clone())
                .bind(of.company.to_string())
                .bind(of.provider.to_owned())
                .bind(of.account.to_owned())
                .bind(cost.scope.clone())
                .bind(cost.day.clone())
                .bind(cost.sub_cents)
                .bind(revision)
                .bind(fmt_time(now()))
                .execute(&mut *tx)
                .await?;
            if change == 0 {
                continue;
            }
            let (provider, scope, day) = (of.provider, &cost.scope, &cost.day);
            let short: String = scope.chars().take(LONGEST_SHOWN).collect();
            let again = if revision > 1 { " (correction)" } else { "" };
            let event = json!({
                "idempotencyKey": format!("{KEYS}{id}:{revision}"),
                "biller": provider,
                "eventKind": "inference_charge",
                "direction": if change < 0 { "credit" } else { "debit" },
                "currency": "USD",
                "amountCents": cost_exact_cents(change.abs()),
                "occurredAt": format!("{day}T00:00:00.000Z"),
                "description": format!("{provider} cost report · {short} · {day}{again}"),
                "metadataJson": {
                    "source": SOURCE,
                    "accountId": of.account,
                    "scopeId": scope,
                    "revision": revision,
                    "totalCents": cost_exact_cents(cost.sub_cents),
                },
            });
            self.record_finance_event_on(&mut tx, of.company, &event)
                .await?;
            count += 1;
        }
        tx.commit().await?;
        Ok(count)
    }
}
