//! What a run cost, booked once and in one step (P70; TS
//! `services/run-cost-accounting.ts`).
//!
//! A run that reported usage is over and not booked yet in the same change.
//! Whoever books it saves the costs, adds them to what was spent, and takes
//! the mark away. When that fails or the server stops, the mark stays.

use serde_json::{Value, json};
use sqlx::AnyConnection;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, fmt_time, int, new_id, now, opt_text, p10_canonical,
    p10_sha256_hex, text,
};

/// The states of a run that is over.
const OVER: &str = "('succeeded', 'failed', 'timed_out', 'cancelled', 'interrupted')";
/// So many are booked in one go.
const MOST: i64 = 100;
/// One that could not be booked is left alone for so long.
const AGAIN_AFTER: Duration = Duration::minutes(1);
/// The longest word that an adapter reports, as the name of a model.
const LONGEST_WORD: usize = 250;
/// More tokens than this are booked as so many. It is what the column holds.
pub const MOST_TOKENS: i64 = i32::MAX as i64;
/// No cost is more than 100,000 dollars. Sums of more could not be
/// added up any more.
pub(super) const MOST_SUB_CENTS: i64 = 100_000_000_000_000;
/// Paid with the plan: it costs nothing more, whatever a program says.
pub const INCLUDED: &str = "subscription_included";

/// Tokens and money of a part of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    model: String,
    input: i64,
    cached: i64,
    output: i64,
    sub_cents: i64,
}

/// What is booked of a run.
#[derive(Debug, PartialEq, Eq)]
struct Bill {
    provider: String,
    biller: String,
    billing: String,
    status: &'static str,
    /// The end of the key under which each part is booked.
    parts: Vec<(String, Part)>,
}

fn word(value: &Value) -> Option<String> {
    let word = value.as_str()?.trim();
    (!word.is_empty()).then(|| word.chars().take(LONGEST_WORD).collect())
}

fn tokens(value: &Value) -> i64 {
    let whole = value.as_i64().or_else(|| {
        let number = value.as_f64()?;
        Some(number.round() as i64)
    });
    whole.unwrap_or(0).clamp(0, MOST_TOKENS)
}

/// The money that a run reported, in sub-cents. None is a price that nobody
/// knows, or that cannot be.
pub fn reported_sub_cents(usage: &Value) -> Option<i64> {
    said_sub_cents(usage).filter(|sum| *sum <= MOST_SUB_CENTS)
}

fn said_sub_cents(usage: &Value) -> Option<i64> {
    let dollars = ["costUsdExact", "costUsd"];
    let dollars = dollars.iter().map(|key| &usage[*key]);
    if let Some(dollars) = dollars.into_iter().find(|value| !value.is_null()) {
        return Store::receipt_usd_sub_cents(dollars);
    }
    let whole = usage["amountSubCents"].as_i64().filter(|sum| *sum >= 0);
    let cents = || {
        let cents = usage["costCents"].as_f64()?;
        (cents.is_finite() && cents >= 0.0).then(|| (cents * 10_000_000.0).round() as i64)
    };
    whole.or_else(cents)
}

fn part_of(usage: &Value, model: String, sub_cents: i64) -> Part {
    Part {
        model,
        input: tokens(&usage["inputTokens"]),
        cached: tokens(&usage["cachedInputTokens"]),
        output: tokens(&usage["outputTokens"]),
        sub_cents,
    }
}

/// The parts by model, when they are the whole.
fn by_model(usage: &Value, whole: &Part) -> Option<Vec<Part>> {
    let mut parts = Vec::new();
    for said in usage["usageByModel"].as_array()? {
        let sub_cents = Store::receipt_usd_sub_cents(&said["costUsd"])?;
        let part = part_of(&said["usage"], word(&said["model"])?, sub_cents);
        if parts.iter().any(|other: &Part| other.model == part.model) {
            return None;
        }
        parts.push(part);
    }
    let sum = |of: fn(&Part) -> i64| parts.iter().map(of).fold(0_i64, i64::saturating_add);
    let is_whole = [
        (sum(|part| part.input), whole.input),
        (sum(|part| part.cached), whole.cached),
        (sum(|part| part.output), whole.output),
        (sum(|part| part.sub_cents), whole.sub_cents),
    ];
    let is_whole = is_whole.iter().all(|(sum, whole)| sum == whole);
    (is_whole && !parts.is_empty()).then_some(parts)
}

/// `is_model` is a program that works with a model, so that it cost something
/// also when it did not say what.
fn bill(usage: &Value, is_model: bool) -> Bill {
    let provider = word(&usage["provider"]).unwrap_or_else(|| "unknown".to_owned());
    let billing = word(&usage["billingType"]).unwrap_or_else(|| "unknown".to_owned());
    let is_included = billing == INCLUDED;
    let reported = reported_sub_cents(usage);
    let model = word(&usage["model"]).unwrap_or_else(|| "unknown".to_owned());
    let whole = part_of(usage, model, reported.unwrap_or(0));
    let has_tokens = whole.input > 0 || whole.cached > 0 || whole.output > 0;
    let is_unpriced = reported.is_none() && !is_included && (is_model || has_tokens);
    let parts = by_model(usage, &whole).filter(|_| reported.is_some());
    let mut parts: Vec<_> = match parts {
        Some(parts) => {
            let parts = parts.into_iter().enumerate();
            parts
                .map(|(at, part)| (format!("model:{at}"), part))
                .collect()
        }
        None => vec![("final".to_owned(), whole)],
    };
    if is_included {
        parts.iter_mut().for_each(|(_, part)| part.sub_cents = 0);
    }
    Bill {
        biller: word(&usage["biller"]).unwrap_or_else(|| provider.clone()),
        provider,
        billing,
        status: match usage["costStatus"].as_str() {
            _ if is_unpriced => "unpriced",
            Some("estimated") => "estimated",
            _ => "reported",
        },
        parts,
    }
}

/// Whether a cost with this key is one of a run. Nobody else may use those:
/// the run could not be booked any more.
pub fn is_of_run(key: &str) -> bool {
    ["heartbeat:", "run:"].iter().any(|of| key.starts_with(of))
}

/// Add to what an agent and its company have spent. It can be less than
/// nothing, when a cost was corrected.
pub(super) async fn add_spent_on(
    conn: &mut AnyConnection,
    company: &str,
    agent: Option<&str>,
    sub_cents: i64,
) -> StoreResult<()> {
    if sub_cents == 0 {
        return Ok(());
    }
    let stamp = fmt_time(now());
    let of_company = "UPDATE companies SET spent_sub_cents = spent_sub_cents + ?, updated_at = ? \
         WHERE id = ?";
    let of_agent = "UPDATE agents SET spent_sub_cents = spent_sub_cents + ?, updated_at = ? \
         WHERE id = ? AND company_id = ?";
    sqlx::query(of_company)
        .bind(sub_cents)
        .bind(stamp.clone())
        .bind(company.to_owned())
        .execute(&mut *conn)
        .await?;
    if let Some(agent) = agent {
        sqlx::query(of_agent)
            .bind(sub_cents)
            .bind(stamp)
            .bind(agent.to_owned())
            .bind(company.to_owned())
            .execute(conn)
            .await?;
    }
    Ok(())
}

impl Store {
    /// Book what a run cost. False is one with nothing to book: it is not
    /// over, or was booked before. Whoever does this lets the budgets be judged
    /// after.
    pub async fn book_run(&self, run: Uuid) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let sql = format!(
            "SELECT r.company_id, r.agent_id, r.issue_id, r.usage_json, a.adapter_type, \
               COALESCE(r.finished_at, r.created_at) AS at \
             FROM heartbeat_runs r JOIN agents a ON a.id = r.agent_id \
             WHERE r.id = ? AND r.cost_accounting_pending = 1 AND r.status IN {OVER}"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(run.to_string())
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else { return Ok(false) };
        let (company, agent) = (text(&row, "company_id")?, text(&row, "agent_id")?);
        let at = text(&row, "at")?;
        let usage = opt_text(&row, "usage_json")?.unwrap_or_else(|| "{}".to_owned());
        let usage: Value = serde_json::from_str(&usage)
            .map_err(|err| StoreError::InvalidData("usage_json".to_owned(), err.to_string()))?;
        let adapter = text(&row, "adapter_type")?;
        let bill = bill(&usage, adapter != "process");
        // Where it worked then. What is gone by now takes no cost with it.
        let scope = &usage["ledgerScope"];
        let issue = match scope {
            Value::Object(_) => word(&scope["issueId"]),
            _ => opt_text(&row, "issue_id")?,
        };
        let project = word(&scope["projectId"]);
        let pricing = usage["pricingProvenance"].as_object();
        let pricing = pricing.map(|pricing| json!(pricing).to_string());
        let mut spent = 0_i64;
        for (key, part) in &bill.parts {
            let key = format!("heartbeat:{run}:{key}");
            let receipt = p10_sha256_hex(&p10_canonical(&json!({
                "run": run, "key": key, "provider": bill.provider, "biller": bill.biller,
                "billingType": bill.billing, "model": part.model, "status": bill.status,
                "tokens": [part.input, part.cached, part.output], "subCents": part.sub_cents,
            })));
            let booked = sqlx::query(
                "INSERT INTO cost_events (id, company_id, agent_id, issue_id, project_id, \
                   heartbeat_run_id, idempotency_key, receipt_hash, provider, biller, billing_type, \
                   cost_status, model, input_tokens, cached_input_tokens, output_tokens, \
                   amount_sub_cents, reported_amount_sub_cents, provider_request_id, occurred_at, \
                   created_at, pricing_json, subscription_id) \
                 VALUES (?, ?, ?, (SELECT id FROM issues WHERE id = ? AND company_id = ?), \
                   (SELECT id FROM projects WHERE id = ? AND company_id = ?), \
                   ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
                   (SELECT id FROM ai_subscriptions WHERE id = ? AND company_id = ?)) \
                 ON CONFLICT (company_id, idempotency_key) DO NOTHING",
            )
            .bind(new_id().to_string())
            .bind(company.clone())
            .bind(agent.clone())
            .bind(issue.clone())
            .bind(company.clone())
            .bind(project.clone())
            .bind(company.clone())
            .bind(run.to_string())
            .bind(key)
            .bind(receipt)
            .bind(bill.provider.clone())
            .bind(bill.biller.clone())
            .bind(bill.billing.clone())
            .bind(bill.status)
            .bind(part.model.clone())
            .bind(part.input)
            .bind(part.cached)
            .bind(part.output)
            .bind(part.sub_cents)
            .bind(part.sub_cents)
            .bind(word(&usage["providerRequestId"]))
            .bind(at.clone())
            .bind(fmt_time(now()))
            .bind(pricing.clone())
            .bind(word(&usage["subscriptionId"]))
            .bind(company.clone())
            .execute(&mut *tx)
            .await?;
            if booked.rows_affected() > 0 {
                spent = spent.saturating_add(part.sub_cents);
            }
        }
        add_spent_on(&mut tx, &company, Some(&agent), spent).await?;
        super::budgets::let_go_on(&mut tx, &run.to_string(), "settled").await?;
        // Nothing was counted elsewhere before: earlier costs are booked, too.
        sqlx::query(
            "INSERT INTO accounting_runtime_baselines (agent_id, company_id, amount_sub_cents, \
               input_tokens, cached_input_tokens, output_tokens, created_at) \
             VALUES (?, ?, 0, 0, 0, 0, ?) ON CONFLICT (agent_id) DO NOTHING",
        )
        .bind(agent)
        .bind(company)
        .bind(fmt_time(now()))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE heartbeat_runs SET cost_accounting_pending = 0, cost_accounted_at = ?, \
               accounting_projection_version = 'v2', accounting_last_error = NULL, \
               accounting_last_attempt_at = ? \
             WHERE id = ?",
        )
        .bind(fmt_time(now()))
        .bind(fmt_time(now()))
        .bind(run.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// What a session of an agent had used after the last of its other runs, for
    /// a program that tells of all of it.
    pub async fn session_totals(
        &self,
        (company, agent, run): (Uuid, Uuid, Uuid),
        session: &str,
    ) -> StoreResult<Option<Value>> {
        let totals: Option<String> = sqlx::query_scalar(
            "SELECT json_extract(usage_json, '$.sessionTotals') FROM heartbeat_runs \
             WHERE company_id = ? AND agent_id = ? AND id <> ? \
               AND CASE WHEN json_valid(usage_json) \
                 THEN json_extract(usage_json, '$.sessionTotals.session') END = ? \
             ORDER BY COALESCE(finished_at, created_at) DESC, id DESC LIMIT 1",
        )
        .bind(company.to_string())
        .bind(agent.to_string())
        .bind(run.to_string())
        .bind(session.to_owned())
        .fetch_optional(self.pool())
        .await?;
        totals
            .map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(|err| StoreError::InvalidData("usage_json".to_owned(), err.to_string()))
    }

    /// Keep what a run reported that this server could not end itself, as when
    /// it was too late. It is booked once the run is over.
    pub async fn keep_usage(&self, run: Uuid, usage: &Value) -> StoreResult<()> {
        sqlx::query(
            "UPDATE heartbeat_runs SET usage_json = ?, cost_accounting_pending = 1 \
             WHERE id = ? AND cost_accounting_pending = 0 AND cost_accounted_at IS NULL",
        )
        .bind(usage.to_string())
        .bind(run.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Keep why a run could not be booked, for those who look after it.
    pub async fn note_not_booked(&self, run: Uuid, why: &str) -> StoreResult<()> {
        sqlx::query(
            "UPDATE heartbeat_runs SET accounting_last_attempt_at = ?, accounting_last_error = ?, \
               accounting_attempt_count = accounting_attempt_count + 1 \
             WHERE id = ? AND cost_accounting_pending = 1",
        )
        .bind(fmt_time(now()))
        .bind(Self::accounting_error_text(why))
        .bind(run.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The runs that are over and not booked, those first that were not tried
    /// for the longest time.
    pub async fn runs_to_book(&self, at: OffsetDateTime) -> StoreResult<Vec<Uuid>> {
        let sql = format!(
            "SELECT id FROM heartbeat_runs WHERE cost_accounting_pending = 1 AND status IN {OVER} \
               AND COALESCE(accounting_last_attempt_at, '') < ? \
             ORDER BY COALESCE(accounting_last_attempt_at, ''), id LIMIT {MOST}"
        );
        let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(fmt_time(at - AGAIN_AFTER))
            .fetch_all(self.pool())
            .await?;
        ids.iter().map(|id| super::parse_uuid("id", id)).collect()
    }

    /// Whether the company has this run.
    pub async fn has_run(&self, company: Uuid, run: Uuid) -> StoreResult<bool> {
        let row =
            sqlx::query("SELECT COUNT(*) AS n FROM heartbeat_runs WHERE id = ? AND company_id = ?")
                .bind(run.to_string())
                .bind(company.to_string())
                .fetch_one(self.pool())
                .await?;
        Ok(int(&row, "n")? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(model: &str, tokens: [i64; 3], sub_cents: i64) -> Part {
        let [input, cached, output] = tokens;
        let model = model.to_owned();
        Part {
            model,
            input,
            cached,
            output,
            sub_cents,
        }
    }

    #[test]
    fn money_is_read_in_each_way_it_is_said() {
        for (usage, sum) in [
            (json!({ "costUsd": 1.5 }), Some(1_500_000_000)),
            (
                json!({ "costUsdExact": "0.1", "costUsd": 9 }),
                Some(100_000_000),
            ),
            (json!({ "costUsd": null, "amountSubCents": 42 }), Some(42)),
            (json!({ "costCents": 150 }), Some(1_500_000_000)),
            (json!({ "costUsd": -1.0 }), None),
            (json!({ "costUsd": 100_000 }), Some(MOST_SUB_CENTS)),
            (json!({ "costUsd": 100_001 }), None),
            (json!({ "amountSubCents": i64::MAX }), None),
            (json!({ "costUsd": null }), None),
            (json!({}), None),
        ] {
            assert_eq!(reported_sub_cents(&usage), sum, "{usage}");
        }
    }

    #[test]
    fn a_price_that_nobody_knows_is_told_from_none() {
        let tokens = json!({ "provider": "openai", "model": "m", "inputTokens": 5 });
        let made = bill(&tokens, true);
        assert_eq!(made.status, "unpriced");
        assert_eq!((&*made.biller, &*made.billing), ("openai", "unknown"));
        assert_eq!(made.parts, [("final".to_owned(), part("m", [5, 0, 0], 0))]);
        assert_eq!(bill(&json!({}), true).status, "unpriced");
        assert_eq!(bill(&json!({}), false).status, "reported");
        let mut included = tokens.clone();
        included["billingType"] = json!(INCLUDED);
        included["costUsd"] = json!(3);
        let made = bill(&included, true);
        assert_eq!(made.status, "reported");
        assert_eq!(made.parts[0].1, part("m", [5, 0, 0], 0));
    }

    #[test]
    fn odd_numbers_are_made_even() {
        let odd =
            json!({ "inputTokens": 1e300, "cachedInputTokens": -4, "outputTokens": u64::MAX });
        let made = bill(&odd, true);
        assert_eq!(
            made.parts[0].1,
            part("unknown", [MOST_TOKENS, 0, MOST_TOKENS], 0)
        );
    }

    #[test]
    fn models_are_booked_apart_only_when_they_are_the_whole() {
        let mut usage = json!({
            "model": "mixed", "inputTokens": 30, "cachedInputTokens": 3, "outputTokens": 11,
            "costUsd": 0.25,
            "usageByModel": [
                { "model": "a", "costUsd": 0.1,
                  "usage": { "inputTokens": 10, "cachedInputTokens": 0, "outputTokens": 5 } },
                { "model": "b", "costUsd": 0.15,
                  "usage": { "inputTokens": 20, "cachedInputTokens": 3, "outputTokens": 6 } },
            ],
        });
        let made = bill(&usage, true).parts;
        let a = ("model:0".to_owned(), part("a", [10, 0, 5], 100_000_000));
        let b = ("model:1".to_owned(), part("b", [20, 3, 6], 150_000_000));
        assert_eq!(made, [a, b]);
        usage["costUsd"] = json!(1.5);
        let made = bill(&usage, true).parts;
        let whole = part("mixed", [30, 3, 11], 1_500_000_000);
        assert_eq!(made, [("final".to_owned(), whole)]);
    }
}
