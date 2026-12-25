//! What a company spent in a period, as its pages show it (P90; TS
//! `services/costs.ts`: `summary`, `byAgent`, `byProvider`, `byBiller`).

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{
    Appearance, Store, StoreError, StoreResult, cost_exact_cents, cost_range_bounds,
    cost_spend_cents, int, opt_text, saved_appearance, text,
};

/// What every group of costs is told with.
///
/// Before receipts were kept, Codex counted what it read from the cache as input,
/// too. The programs that did not do so named their models `openai/…`.
const SUMS: &str = "COUNT(*) AS event_count, \
     COALESCE(SUM(CASE WHEN ce.cost_status = 'estimated' THEN 1 ELSE 0 END), 0) AS estimated, \
     COALESCE(SUM(CASE WHEN ce.cost_status = 'unpriced' \
       AND ce.billing_type <> 'subscription_included' THEN 1 ELSE 0 END), 0) AS unpriced, \
     COALESCE(SUM(CASE WHEN ce.billing_type = 'unknown' THEN 1 ELSE 0 END), 0) AS unknown, \
     COALESCE(SUM(ce.fresh), 0) AS input, \
     COALESCE(SUM(ce.cached_input_tokens), 0) AS cached, \
     COALESCE(SUM(ce.output_tokens), 0) AS output, \
     COUNT(DISTINCT CASE WHEN ce.billing_type = 'metered_api' THEN ce.heartbeat_run_id END) \
       AS api_runs, \
     COUNT(DISTINCT CASE WHEN ce.is_plan = 1 THEN ce.heartbeat_run_id END) AS plan_runs, \
     COALESCE(SUM(ce.is_plan * ce.fresh), 0) AS plan_input, \
     COALESCE(SUM(ce.is_plan * ce.cached_input_tokens), 0) AS plan_cached, \
     COALESCE(SUM(ce.is_plan * ce.output_tokens), 0) AS plan_output, \
     COALESCE(SUM(ce.amount_sub_cents), 0) AS amount";

/// The costs of a company in a period. It takes the company, and each bound twice.
const COSTS: &str = "(SELECT c.*, \
       CASE WHEN c.billing_type IN ('subscription_included', 'subscription_overage') \
         THEN 1 ELSE 0 END AS is_plan, \
       CASE WHEN c.receipt_hash IS NULL AND c.provider = 'openai' \
           AND c.model NOT LIKE 'openai/_%' \
         THEN CASE WHEN c.input_tokens < c.cached_input_tokens THEN 0 \
           ELSE c.input_tokens - c.cached_input_tokens END \
         ELSE c.input_tokens END AS fresh \
     FROM cost_events c WHERE c.company_id = ? AND (? IS NULL OR c.occurred_at >= ?) \
       AND (? IS NULL OR c.occurred_at <= ?)) ce";

/// Money under the names that the pages read, and those that were here before.
pub(super) fn add_money(told: &mut Value, sub_cents: i64) {
    let (exact, cents) = (cost_exact_cents(sub_cents), cost_spend_cents(sub_cents));
    told["amountSubCents"] = json!(sub_cents);
    for (key, exactly) in [
        ("costCents", "costCentsExact"),
        ("spendCents", "spendCentsExact"),
    ] {
        told[key] = json!(cents);
        told[exactly] = json!(exact);
    }
}

/// Add what [`SUMS`] says of a group.
fn add_sums(told: &mut Value, row: &AnyRow) -> StoreResult<()> {
    for (key, column) in [
        ("eventCount", "event_count"),
        ("estimatedEventCount", "estimated"),
        ("unpricedEventCount", "unpriced"),
        ("inputTokens", "input"),
        ("cachedInputTokens", "cached"),
        ("outputTokens", "output"),
        ("apiRunCount", "api_runs"),
        ("subscriptionRunCount", "plan_runs"),
        ("subscriptionInputTokens", "plan_input"),
        ("subscriptionCachedInputTokens", "plan_cached"),
        ("subscriptionOutputTokens", "plan_output"),
    ] {
        told[key] = json!(int(row, column)?);
    }
    add_money(told, int(row, "amount")?);
    Ok(())
}

type Period<'a> = (Option<&'a str>, Option<&'a str>);

impl Store {
    /// Groups of costs. `sql` begins where the sums end.
    async fn cost_groups(
        &self,
        (groups, rest): (&str, &str),
        company: Uuid,
        (from, to): Period<'_>,
    ) -> StoreResult<Vec<AnyRow>> {
        let (from, to) = cost_range_bounds(from, to)?;
        let sql = format!("SELECT {groups}, {SUMS} FROM {COSTS} {rest}");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(from.clone())
            .bind(from)
            .bind(to.clone())
            .bind(to)
            .fetch_all(self.pool())
            .await?;
        Ok(rows)
    }

    /// All that a company spent, beside what it may spend in a month.
    pub async fn cost_summary(&self, company: Uuid, period: Period<'_>) -> StoreResult<Value> {
        let budget: Option<i64> =
            sqlx::query_scalar("SELECT budget_monthly_cents FROM companies WHERE id = ?")
                .bind(company.to_string())
                .fetch_optional(self.pool())
                .await?;
        let budget = budget.ok_or_else(|| StoreError::NotFound(format!("company {company}")))?;
        let rows = self.cost_groups(("1 AS whole", ""), company, period);
        let rows = rows.await?;
        let row = rows.first().ok_or(sqlx::Error::RowNotFound)?;
        let (from, to) = cost_range_bounds(period.0, period.1)?;
        // They are over, but not booked yet.
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ? \
               AND cost_accounting_pending = 1 \
               AND status IN ('succeeded', 'failed', 'timed_out', 'cancelled', 'interrupted') \
               AND (? IS NULL OR COALESCE(finished_at, created_at) >= ?) \
               AND (? IS NULL OR COALESCE(finished_at, created_at) <= ?)",
        )
        .bind(company.to_string())
        .bind(from.clone())
        .bind(from)
        .bind(to.clone())
        .bind(to)
        .fetch_one(self.pool())
        .await?;
        let (unpriced, amount) = (int(row, "unpriced")?, int(row, "amount")?);
        let spent = cost_spend_cents(amount);
        let used = match budget {
            1.. => spent / budget as f64 * 100.0,
            _ => 0.0,
        };
        Ok(json!({
            "companyId": company.to_string(),
            "eventCount": int(row, "event_count")?,
            "estimatedEventCount": int(row, "estimated")?,
            "unpricedEventCount": unpriced,
            "unknownBillingEventCount": int(row, "unknown")?,
            "pendingRunCount": pending,
            "pricingComplete": unpriced == 0 && pending == 0,
            "spendCents": spent,
            "spendCentsExact": cost_exact_cents(amount),
            "budgetCents": budget,
            "utilizationPercent": (used * 100.0).round() / 100.0,
            // From before the rest was told.
            "totalAmountSubCents": amount,
        }))
    }

    /// What each agent cost, the dearest first. What is of none is of `null`.
    pub async fn costs_by_agent(
        &self,
        company: Uuid,
        period: Period<'_>,
    ) -> StoreResult<Vec<Value>> {
        let who = "ce.agent_id AS agent_id, a.name AS agent_name, a.appearance AS appearance, \
                   a.status AS agent_status";
        let rest = "LEFT JOIN agents a ON a.id = ce.agent_id \
                    GROUP BY ce.agent_id, a.name, a.appearance, a.status \
                    ORDER BY amount DESC, ce.agent_id";
        let rows = self.cost_groups((who, rest), company, period).await?;
        let rows = rows.iter().map(|row| {
            let appearance = saved_appearance(row)?;
            let mut told = json!({
                "agentId": opt_text(row, "agent_id")?,
                "agentName": opt_text(row, "agent_name")?,
                "agentStatus": opt_text(row, "agent_status")?,
                "avatarUrl": appearance.as_ref().map(Appearance::avatar_url),
                "agentAppearance": appearance,
            });
            add_sums(&mut told, row)?;
            Ok::<_, StoreError>(told)
        });
        rows.collect()
    }

    pub async fn costs_by_provider(
        &self,
        company: Uuid,
        period: Period<'_>,
    ) -> StoreResult<Vec<Value>> {
        let of = "ce.provider AS provider, ce.biller AS biller, \
                  ce.billing_type AS billing_type, ce.model AS model";
        let rest = "GROUP BY ce.provider, ce.biller, ce.billing_type, ce.model \
                    ORDER BY amount DESC, ce.provider, ce.biller, ce.billing_type, ce.model";
        let rows = self.cost_groups((of, rest), company, period).await?;
        let rows = rows.iter().map(|row| {
            let mut told = json!({
                "provider": text(row, "provider")?,
                "biller": text(row, "biller")?,
                "billingType": text(row, "billing_type")?,
                "model": text(row, "model")?,
            });
            add_sums(&mut told, row)?;
            Ok::<_, StoreError>(told)
        });
        rows.collect()
    }

    pub async fn costs_by_biller(
        &self,
        company: Uuid,
        period: Period<'_>,
    ) -> StoreResult<Vec<Value>> {
        let of = "ce.biller AS biller, COUNT(DISTINCT ce.provider) AS providers, \
                  COUNT(DISTINCT ce.model) AS models";
        let rest = "GROUP BY ce.biller ORDER BY amount DESC, ce.biller";
        let rows = self.cost_groups((of, rest), company, period).await?;
        let rows = rows.iter().map(|row| {
            let mut told = json!({
                "biller": text(row, "biller")?,
                "providerCount": int(row, "providers")?,
                "modelCount": int(row, "models")?,
            });
            add_sums(&mut told, row)?;
            Ok::<_, StoreError>(told)
        });
        rows.collect()
    }
}
