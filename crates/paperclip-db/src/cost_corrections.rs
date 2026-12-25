//! Correct what was booked, with a reason, and keep what it was before (P71;
//! TS `services/accounting-corrections.ts` and `billing-reconciliation.ts`).

use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, billing_pricing_value, cost_exact_cents, fmt_time, int,
    inv_chars_ok, inv_str, inv_uuid, invoice_invalid, new_id, normalize_invoice_pricing, now,
    opt_text, p10_canonical, p10_parse_sub_cents, p10_sha256_hex, run_costs, text,
};

const CHANGED: &str = "Charge changed since review; review it again";
const NO_EVENT: &str = "Cost event not found";

/// What somebody wants a cost to be.
#[derive(Debug)]
struct Correction {
    key: String,
    /// What they took it to be.
    expected: i64,
    corrected: i64,
    line: Option<Uuid>,
    reason: String,
    pricing: Value,
    /// Whether the price is from a list, and nobody was billed it.
    is_estimated: bool,
}

fn said(input: &Value, key: &'static str, most: usize) -> StoreResult<String> {
    let said = inv_str(input, key, key)?.unwrap_or_default().trim();
    if inv_chars_ok(said, 1, most) {
        return Ok(said.to_owned());
    }
    Err(invoice_invalid(key, "is missing or too long"))
}

impl Correction {
    fn read(input: &Value) -> StoreResult<Self> {
        let money = |key: &'static str| {
            let value = input.get(key).unwrap_or(&Value::Null);
            let sum = p10_parse_sub_cents(value).ok();
            let sum = sum.filter(|sum| *sum <= run_costs::MOST_SUB_CENTS);
            sum.ok_or_else(|| invoice_invalid(key, "is no amount, or too much"))
        };
        let pricing = input.get("pricing").filter(|pricing| pricing.is_object());
        let pricing = pricing.ok_or_else(|| invoice_invalid("pricing", "is required"))?;
        let (_, pricing) = normalize_invoice_pricing(pricing)?;
        let pricing = paperclip_domain::redaction::redact_value(&pricing);
        let reason = said(input, "reason", 1000)?;
        Ok(Self {
            key: said(input, "idempotencyKey", 200)?,
            expected: money("expectedCents")?,
            corrected: money("correctedCents")?,
            line: inv_uuid(input, "invoiceLineId", "invoiceLineId")?,
            reason: paperclip_domain::redaction::redact_text(&reason),
            is_estimated: pricing["source"] == "rate_card",
            pricing,
        })
    }

    fn hash(&self, event: Uuid) -> String {
        p10_sha256_hex(&p10_canonical(&json!({
            "eventId": event,
            "idempotencyKey": self.key,
            "expectedCents": cost_exact_cents(self.expected),
            "correctedCents": cost_exact_cents(self.corrected),
            "invoiceLineId": self.line,
            "reason": self.reason,
            "pricing": self.pricing,
        })))
    }
}

fn adjustment(row: &AnyRow) -> StoreResult<Value> {
    Ok(json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "costEventId": text(row, "cost_event_id")?,
        "invoiceLineId": opt_text(row, "invoice_line_id")?,
        "idempotencyKey": text(row, "idempotency_key")?,
        "receiptHash": text(row, "receipt_hash")?,
        "previousCents": cost_exact_cents(int(row, "previous_sub_cents")?),
        "correctedCents": cost_exact_cents(int(row, "corrected_sub_cents")?),
        "previousStatus": text(row, "previous_status")?,
        "previousPricing": billing_pricing_value(&text(row, "previous_pricing_json")?),
        // Only costs that a provider reports again change this.
        "previousUsageJson": null,
        "reason": text(row, "reason")?,
        "actorId": text(row, "actor_id")?,
        "pricing": billing_pricing_value(&text(row, "pricing_json")?),
        "createdAt": text(row, "created_at")?,
    }))
}

/// Whether this line of an invoice is about this cost and no other, says this
/// amount, and was not used yet.
async fn check_line_on(
    conn: &mut AnyConnection,
    (company, event): (Uuid, Uuid),
    line: Uuid,
    corrected: i64,
) -> StoreResult<()> {
    let invoice: Option<String> = sqlx::query_scalar(
        "SELECT invoice_id FROM billing_invoice_lines WHERE id = ? AND company_id = ?",
    )
    .bind(line.to_string())
    .bind(company.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let missing = || StoreError::NotFound("Invoice line not found".to_owned());
    let invoice = super::parse_uuid("invoice_id", &invoice.ok_or_else(missing)?)?;
    // It looks for the costs with this biller, run, request and model, in
    // dollars only.
    let review = Store::reconcile_invoice_on(conn, company, invoice).await?;
    let review = review.ok_or_else(missing)?;
    let lines = review["lines"].as_array().into_iter().flatten();
    let line_id = line.to_string();
    let found = lines.into_iter().find(|found| found["id"] == *line_id);
    let is_for_it = found.is_some_and(|found| {
        ["matched", "difference"].contains(&found["status"].as_str().unwrap_or_default())
            && found["matchedEventId"] == *event.to_string()
            && found["amountCents"] == *cost_exact_cents(corrected)
    });
    if !is_for_it {
        let told = "Invoice line does not support this correction";
        return Err(StoreError::InvalidData(
            "invoiceLineId".to_owned(),
            told.to_owned(),
        ));
    }
    let used: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cost_adjustments WHERE company_id = ? AND invoice_line_id = ?",
    )
    .bind(company.to_string())
    .bind(line_id)
    .fetch_one(conn)
    .await?;
    if used > 0 {
        let told = "Invoice line has already been applied";
        return Err(StoreError::Conflict(told.to_owned()));
    }
    Ok(())
}

/// Money that was held back for a call whose price nobody knew is not needed
/// any more.
async fn let_go_on(conn: &mut AnyConnection, event: Uuid, kind: &str) -> StoreResult<()> {
    let (calls, column) = match kind {
        "decision" => ("decision_invocations", "decision_invocation_id"),
        "fast_response" => ("fast_response_requests", "fast_response_request_id"),
        "responsibility_summary" => (
            "responsibility_summary_invocations",
            "responsibility_summary_invocation_id",
        ),
        _ => return Ok(()),
    };
    let sql = format!(
        "UPDATE budget_reservations SET state = 'settled', settled_at = ? \
         WHERE state = 'held' AND {column} IN (SELECT id FROM {calls} WHERE cost_event_id = ?)"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(fmt_time(now()))
        .bind(event.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

impl Store {
    /// The corrections of a cost, the last one first.
    pub async fn cost_corrections(&self, company: Uuid, event: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT * FROM cost_adjustments WHERE company_id = ? AND cost_event_id = ? \
             ORDER BY created_at DESC, id DESC",
        )
        .bind(company.to_string())
        .bind(event.to_string())
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(adjustment).collect()
    }

    /// Correct a cost. The same said again is the same correction.
    pub async fn correct_cost(
        &self,
        (company, event): (Uuid, Uuid),
        input: &Value,
        by: &str,
    ) -> StoreResult<Value> {
        let asked = Correction::read(input)?;
        let hash = asked.hash(event);
        let mut tx = self.begin_write().await?;
        self.lock_invoice_company_on(&mut tx, company).await?;
        let before = sqlx::query(
            "SELECT * FROM cost_adjustments WHERE company_id = ? AND idempotency_key = ?",
        )
        .bind(company.to_string())
        .bind(asked.key.clone())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(before) = before {
            if text(&before, "receipt_hash")? == hash {
                return adjustment(&before);
            }
            let told = "Correction key already has different contents";
            return Err(StoreError::Conflict(told.to_owned()));
        }
        let cost = sqlx::query(
            "SELECT agent_id, usage_kind, cost_status, amount_sub_cents, pricing_json, \
               COALESCE(idempotency_key, '') AS idempotency_key \
             FROM cost_events WHERE id = ? AND company_id = ?",
        )
        .bind(event.to_string())
        .bind(company.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let cost = cost.ok_or_else(|| StoreError::NotFound(NO_EVENT.to_owned()))?;
        let was = int(&cost, "amount_sub_cents")?;
        if was != asked.expected {
            return Err(StoreError::Conflict(CHANGED.to_owned()));
        }
        if let Some(line) = asked.line {
            check_line_on(&mut tx, (company, event), line, asked.corrected).await?;
        }
        let (id, pricing) = (new_id(), asked.pricing.to_string());
        let priced = opt_text(&cost, "pricing_json")?.unwrap_or_else(|| "{}".to_owned());
        sqlx::query(
            "INSERT INTO cost_adjustments (id, company_id, cost_event_id, invoice_line_id, \
               idempotency_key, receipt_hash, previous_sub_cents, corrected_sub_cents, \
               previous_status, previous_pricing_json, reason, actor_id, pricing_json, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company.to_string())
        .bind(event.to_string())
        .bind(asked.line.map(|line| line.to_string()))
        .bind(asked.key.clone())
        .bind(hash)
        .bind(was)
        .bind(asked.corrected)
        .bind(text(&cost, "cost_status")?)
        .bind(priced)
        .bind(asked.reason.clone())
        .bind(by.to_owned())
        .bind(pricing.clone())
        .bind(fmt_time(now()))
        .execute(&mut *tx)
        .await?;
        let status = text(&cost, "cost_status")?;
        let changed = sqlx::query(
            "UPDATE cost_events SET amount_sub_cents = ?, cost_status = ?, pricing_json = ?, \
               reported_amount_sub_cents = COALESCE(reported_amount_sub_cents, amount_sub_cents) \
             WHERE id = ? AND company_id = ? AND amount_sub_cents = ? AND cost_status = ?",
        )
        .bind(asked.corrected)
        .bind(if asked.is_estimated {
            "estimated"
        } else {
            "reported"
        })
        .bind(pricing)
        .bind(event.to_string())
        .bind(company.to_string())
        .bind(was)
        .bind(status)
        .execute(&mut *tx)
        .await?;
        // A receipt that came late can have changed it since it was read.
        if changed.rows_affected() == 0 {
            return Err(StoreError::Conflict(CHANGED.to_owned()));
        }
        let_go_on(&mut tx, event, &text(&cost, "usage_kind")?).await?;
        // Only what runs cost is counted there.
        let key = text(&cost, "idempotency_key")?;
        if run_costs::is_of_run(&key) {
            let (company, agent) = (company.to_string(), opt_text(&cost, "agent_id")?);
            let more = asked.corrected - was;
            run_costs::add_spent_on(&mut tx, &company, agent.as_deref(), more).await?;
        }
        self.log_activity_on(
            &mut tx,
            company,
            "user",
            by,
            "accounting.charge_corrected",
            "cost_event",
            &event.to_string(),
            None,
            None,
            &json!({
                "adjustmentId": id,
                "previousCents": cost_exact_cents(was),
                "correctedCents": cost_exact_cents(asked.corrected),
                "reason": asked.reason,
                "pricing": billing_pricing_value(&asked.pricing.to_string()),
            }),
        )
        .await?;
        let made = sqlx::query("SELECT * FROM cost_adjustments WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let made = adjustment(&made)?;
        tx.commit().await?;
        Ok(made)
    }
}
