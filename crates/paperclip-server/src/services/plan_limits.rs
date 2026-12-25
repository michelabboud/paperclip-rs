//! How much of the plans behind connections is used up (P73; TS
//! `services/quota-windows.ts`, `fetchCodexQuota`, `fetchClaudeQuota`).
//!
//! Only accounts that somebody connected are asked about, never the sign-in of
//! whoever runs this server.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::StreamExt;
use paperclip_domain::now;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_ai_connections::{PlanAccount, open_credential, plan_accounts};
use crate::services::ai_account_probe::{ProbeFailure, iso_millis, raw_usage};
use crate::services::plan_renewal;

/// An answer is told again for so long, as pages ask often.
const FRESH: Duration = Duration::from_secs(30);
const MOST_KEPT: usize = 500;
/// So long a page waits for a sign-in to be renewed, and what is asked with it.
const LONGEST_WAIT: Duration = Duration::from_secs(20);
/// So many accounts are asked about at once.
const AT_ONCE: usize = 4;
const AWAY: &str = "Subscription quota is currently unavailable. Check usage with your provider.";
const NOBODY: &str = "Connect a subscription account in AI connections to view its quota.";

/// What was answered not long ago.
#[derive(Debug, Default)]
pub struct KeptLimits(Mutex<HashMap<String, (Instant, Value)>>);

impl KeptLimits {
    #[cfg(test)]
    pub(crate) fn forget(&self) {
        self.0.lock().unwrap().clear();
    }

    fn get(&self, key: &str) -> Option<Value> {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (at, told) = kept.get(key)?;
        (at.elapsed() < FRESH).then(|| told.clone())
    }

    fn keep(&self, key: String, told: Value) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.retain(|_, (at, _)| at.elapsed() < FRESH);
        if kept.len() < MOST_KEPT {
            kept.insert(key, (Instant::now(), told));
        }
    }
}

fn window(label: &str, percent: Option<f64>, resets: Option<String>) -> Value {
    json!({
        "label": label, "usedPercent": percent, "resetsAt": resets, "valueLabel": null,
        "detail": null,
    })
}

/// Seconds since 1970, or a time as text.
fn at(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.chars().take(40).collect());
    }
    let at = value.as_f64()? as i64;
    let at = time::OffsetDateTime::from_unix_timestamp(at).ok()?;
    Some(iso_millis(at))
}

fn percent(value: &Value) -> Option<f64> {
    let percent = value.as_f64().filter(|percent| percent.is_finite())?;
    Some(percent.clamp(0.0, 100.0))
}

fn codex(body: &Value) -> Vec<Value> {
    let limits = &body["rate_limit"];
    let mut windows = Vec::new();
    for (key, label) in [
        ("primary_window", "5h limit"),
        ("secondary_window", "Weekly limit"),
    ] {
        let of = &limits[key];
        if of.is_object() {
            windows.push(window(
                label,
                percent(&of["used_percent"]),
                at(&of["reset_at"]),
            ));
        }
    }
    let credits = &body["credits"];
    if credits.is_object() && credits["unlimited"] != true {
        let mut left = window("Credits", None, None);
        let balance = &credits["balance"];
        let number = || balance.as_str()?.trim().parse::<f64>().ok();
        let balance = balance.as_f64().or_else(number);
        let balance = balance.filter(|balance| balance.is_finite());
        left["valueLabel"] = json!(balance.map_or_else(
            || "N/A".to_owned(),
            |cents| format!("{} remaining", money(cents, "USD"))
        ));
        windows.push(left);
    }
    windows
}

/// Cents as people read them.
fn money(cents: f64, currency: &str) -> String {
    let cents = cents.round() as i64;
    let sign = if cents < 0 { "-" } else { "" };
    let (whole, rest) = (cents.unsigned_abs() / 100, cents.unsigned_abs() % 100);
    let digits = whole.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    let unit = match currency {
        "USD" => "$".to_owned(),
        "EUR" => "€".to_owned(),
        "GBP" => "£".to_owned(),
        other => format!("{other} "),
    };
    format!("{sign}{unit}{grouped}.{rest:02}")
}

fn claude(body: &Value) -> Vec<Value> {
    let mut windows = Vec::new();
    for (key, label) in [
        ("five_hour", "Current session"),
        ("seven_day", "Current week (all models)"),
        ("seven_day_sonnet", "Current week (Sonnet only)"),
        ("seven_day_opus", "Current week (Opus only)"),
    ] {
        let of = &body[key];
        if of.is_object() {
            let used = percent(&of["utilization"]).map(f64::round);
            windows.push(window(label, used, at(&of["resets_at"])));
        }
    }
    let extra = &body["extra_usage"];
    if !extra.is_object() {
        return windows;
    }
    let is_off = extra["is_enabled"] == false;
    let used = percent(&extra["utilization"]).map(f64::round);
    let mut more = window("Extra usage", used.filter(|_| !is_off), None);
    more["detail"] = json!(if is_off {
        "Extra usage not enabled"
    } else {
        "Monthly extra usage pool"
    });
    let currency = extra["currency"].as_str().unwrap_or("USD").trim();
    let currency: String = currency.chars().take(8).collect::<String>().to_uppercase();
    let sums = extra["used_credits"]
        .as_f64()
        .zip(extra["monthly_limit"].as_f64());
    more["valueLabel"] = match sums {
        _ if is_off => json!("Not enabled"),
        Some((used, most)) => {
            json!(format!(
                "{} / {}",
                money(used, &currency),
                money(most, &currency)
            ))
        }
        None => Value::Null,
    };
    windows.push(more);
    windows
}

fn why(failure: ProbeFailure) -> &'static str {
    match failure {
        ProbeFailure::AuthenticationRequired => "authentication_required",
        ProbeFailure::PermissionDenied => "permission_denied",
        _ => "provider_unavailable",
    }
}

/// What an account and its sign-in are known by.
fn key_of(company: Uuid, of: &PlanAccount) -> String {
    let key = json!([
        company,
        of.row.connection_id,
        of.row.grant_id,
        of.row.grant_status,
        of.row.credential_refs_json,
        of.secret,
    ]);
    sha256_hex(&key.to_string())
}

/// What the provider says of an account whose sign-in ran out, after that was
/// renewed, and what the account is known by then.
async fn ask_again(
    state: &AppState,
    actor: &Actor,
    (company, person): (Uuid, &str),
    of: &PlanAccount,
    refused: String,
) -> Result<(String, Value), ProbeFailure> {
    let later = ProbeFailure::ProviderUnavailable;
    let renews = plan_renewal::renew(state, actor, (company, person), &of.row, refused);
    let (new, seen) = renews.await?;
    let accounts = plan_accounts(&state.store, company, person).await;
    let accounts = accounts.map_err(|_| later)?;
    let is_it = |one: &&PlanAccount| {
        one.row.connection_id == of.row.connection_id
            && one.row.grant_id == of.row.grant_id
            && one.is_connected
            // Somebody may have signed in to another account since.
            && one.secret == Some(seen)
    };
    let account = accounts.iter().find(is_it).ok_or(later)?;
    let body = raw_usage(&state.ai_account_reader, &of.provider, &new).await?;
    Ok((key_of(company, account), body))
}

async fn ask(state: &AppState, actor: &Actor, who: (Uuid, &str), of: &PlanAccount) -> Value {
    let (company, person) = who;
    let key = key_of(company, of);
    let mut told = json!({
        "provider": of.provider, "accountKey": key, "accountLabel": of.row.name,
        "source": "managed-connection", "ok": false, "windows": [],
    });
    let failed = |mut told: Value, family: &str| {
        told["errorFamily"] = json!(family);
        told["error"] = json!(AWAY);
        told
    };
    if !of.is_connected || of.secret.is_none() {
        return failed(told, "credentials_unavailable");
    }
    let mut kept = format!("{person}:{key}");
    if let Some(told) = state.plan_limits.get(&kept) {
        return told;
    }
    let told = match open_credential(state, actor, company, person, &of.row).await {
        // Why is in the log of who opened which secret.
        Err(_) => failed(told, "credentials_unavailable"),
        Ok(credential) => {
            let mut body = raw_usage(&state.ai_account_reader, &of.provider, &credential).await;
            if body == Err(ProbeFailure::AuthenticationRequired) && of.provider == "openai" {
                // The page does not wait for ever. What was begun goes on.
                let again = ask_again(state, actor, who, of, credential);
                let again = tokio::time::timeout(LONGEST_WAIT, again).await;
                body = match again.unwrap_or(Err(ProbeFailure::ProviderUnavailable)) {
                    Ok((key, body)) => {
                        told["accountKey"] = json!(key);
                        kept = format!("{person}:{key}");
                        Ok(body)
                    }
                    Err(failure) => Err(failure),
                };
            }
            match body {
                Ok(body) => {
                    let is_codex = of.provider == "openai";
                    told["windows"] = json!(if is_codex {
                        codex(&body)
                    } else {
                        claude(&body)
                    });
                    told["ok"] = json!(true);
                    told["capturedAt"] = json!(iso_millis(now()));
                    told
                }
                Err(failure) => failed(told, why(failure)),
            }
        }
    };
    state.plan_limits.keep(kept, told.clone());
    told
}

/// How much of each plan is used that this person may work with.
pub(crate) async fn all(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    person: Option<&str>,
) -> Result<Vec<Value>, ApiError> {
    let mut accounts = match person {
        Some(person) => plan_accounts(&state.store, company, person).await?,
        None => Vec::new(),
    };
    accounts.retain(|account| ["openai", "anthropic"].contains(&account.provider.as_str()));
    let Some(person) = person.filter(|_| !accounts.is_empty()) else {
        let nobody = ["anthropic", "openai"].map(|provider| {
            json!({
                "provider": provider, "ok": false, "source": "managed-connection",
                "accountKey": format!("unconnected:{company}:{provider}"),
                "errorFamily": "credentials_unavailable", "error": NOBODY, "windows": [],
            })
        });
        return Ok(nobody.into());
    };
    let asked = accounts
        .iter()
        .map(|account| ask(state, actor, (company, person), account));
    let asked: Vec<_> = asked.collect();
    Ok(futures::stream::iter(asked)
        .buffered(AT_ONCE)
        .collect()
        .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limits_of_codex_are_read() {
        let told = codex(&json!({
            "rate_limit": {
                "primary_window": { "used_percent": 0.4, "reset_at": 1_796_256_000 },
                "secondary_window": null,
            },
            "credits": { "balance": "420", "unlimited": false },
        }));
        assert_eq!(told.len(), 2);
        assert_eq!(told[0]["label"], "5h limit");
        assert_eq!(told[0]["usedPercent"], 0.4);
        assert_eq!(told[0]["resetsAt"], "2026-12-03T00:00:00.000Z");
        assert_eq!(told[1]["valueLabel"], "$4.20 remaining");
        assert!(codex(&json!({ "credits": { "unlimited": true } })).is_empty());
    }

    #[test]
    fn the_limits_of_claude_are_read() {
        let told = claude(&json!({
            "five_hour": { "utilization": 0.6, "resets_at": "2026-12-03T00:00:00Z" },
            "seven_day": { "utilization": 140 },
            "extra_usage": {
                "is_enabled": true, "utilization": 10, "used_credits": 123_456,
                "monthly_limit": 200_000, "currency": "eur",
            },
        }));
        let used: Vec<_> = told.iter().map(|window| &window["usedPercent"]).collect();
        assert_eq!(used, [&json!(1.0), &json!(100.0), &json!(10.0)]);
        assert_eq!(told[2]["valueLabel"], "€1,234.56 / €2,000.00");
        let off = claude(&json!({ "extra_usage": { "is_enabled": false, "utilization": 1 } }));
        assert_eq!(off[0]["valueLabel"], "Not enabled");
        assert_eq!(off[0]["usedPercent"], Value::Null);
    }
}
