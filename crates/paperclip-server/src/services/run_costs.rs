//! Who is billed for a run, and that what it cost is booked in the end (P70;
//! TS `services/run-cost-accounting.ts` and the `resolve…BillingType` of the
//! adapters).

use std::collections::BTreeMap;
use std::time::Duration;

use paperclip_db::run_costs::{INCLUDED, reported_sub_cents};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Issue, now};
use serde_json::{Value, json};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How often it is looked for runs that could not be booked, or were left so by
/// a server that stopped.
const EVERY: Duration = Duration::from_secs(60);
/// How often it is tried to keep what a run used. The waits between make about
/// half a minute; a try can wait for the database itself.
const TRIES: u32 = 20;
const FIRST_WAIT: Duration = Duration::from_millis(50);
const LONGEST_WAIT: Duration = Duration::from_secs(2);
/// Paid by what is used.
const METERED: &str = "metered_api";
const UNKNOWN: &str = "unknown";

type Env = BTreeMap<String, String>;

fn has(env: &Env, key: &str) -> bool {
    env.get(key).is_some_and(|value| !value.trim().is_empty())
}

fn is_on(env: &Env, key: &str) -> bool {
    let is_yes = |value: &String| {
        let yes = ["1", "true", "yes", "on"];
        yes.iter().any(|yes| value.trim().eq_ignore_ascii_case(yes))
    };
    env.get(key).is_some_and(is_yes)
}

/// Clouds that Claude works through, each paid by use, and who sends the bill.
const CLOUDS: [(&str, &str); 7] = [
    ("CLAUDE_CODE_USE_BEDROCK", "aws_bedrock"),
    ("CLAUDE_CODE_USE_MANTLE", "aws_bedrock"),
    ("CLAUDE_CODE_USE_ANTHROPIC_AWS", "aws"),
    ("CLAUDE_CODE_USE_VERTEX", "google"),
    ("CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD", "google"),
    ("CLAUDE_CODE_USE_FOUNDRY", "azure"),
    ("CLAUDE_CODE_USE_GATEWAY", UNKNOWN),
];

/// Whether Claude is sent to somebody else than Anthropic.
fn is_elsewhere(env: &Env) -> bool {
    let address = env.get("ANTHROPIC_BASE_URL").map(|address| address.trim());
    let Some(address) = address.filter(|address| !address.is_empty()) else {
        return false;
    };
    let address = reqwest::Url::parse(address).ok();
    address.as_ref().and_then(reqwest::Url::host_str) != Some("api.anthropic.com")
}

/// Whether requests of Claude are signed in by a header of their own.
fn has_own_header(env: &Env) -> bool {
    let headers = env.get("ANTHROPIC_CUSTOM_HEADERS");
    let headers = headers.map(|headers| headers.to_ascii_lowercase());
    headers.is_some_and(|headers| {
        ["authorization", "x-api-key"]
            .iter()
            .any(|name| headers.contains(name))
    })
}

/// How Claude is paid. It is the plan only when nothing says otherwise: a run
/// that is taken for one costs nothing, so that no budget ever stops it.
fn billed_for_claude(env: &Env) -> (&'static str, &'static str) {
    if let Some((_, who)) = CLOUDS.iter().find(|(key, _)| is_on(env, key)) {
        return (METERED, *who);
    }
    if has(env, "ANTHROPIC_BEDROCK_BASE_URL") {
        return (METERED, "aws_bedrock");
    }
    // Somebody between, who can want money for it.
    let is_elsewhere = is_elsewhere(env);
    if has(env, "ANTHROPIC_AUTH_TOKEN") || has_own_header(env) {
        return (UNKNOWN, UNKNOWN);
    }
    if has(env, "ANTHROPIC_API_KEY") {
        return (METERED, if is_elsewhere { UNKNOWN } else { "anthropic" });
    }
    if is_elsewhere {
        return (UNKNOWN, UNKNOWN);
    }
    let accounts = ["ANTHROPIC_PROFILE", "ANTHROPIC_FEDERATION_RULE_ID"];
    let has_account = accounts.iter().any(|key| has(env, key));
    if has_account && !has(env, "CLAUDE_CODE_OAUTH_TOKEN") {
        return (METERED, "anthropic");
    }
    (INCLUDED, "anthropic")
}

/// Who bills for a program that speaks as OpenAI does, unless that is OpenAI
/// itself (TS `inferOpenAiCompatibleBiller`). Somebody else has other prices.
fn other_than_openai(env: &Env) -> Option<&'static str> {
    if has(env, "OPENROUTER_API_KEY") {
        return Some("openrouter");
    }
    let keys = ["OPENAI_BASE_URL", "OPENAI_API_BASE", "OPENAI_API_BASE_URL"];
    let address = keys.iter().find(|key| has(env, key))?;
    let address = reqwest::Url::parse(env[*address].trim()).ok();
    let address = address.filter(|address| address.scheme() == "https");
    match address.as_ref().and_then(reqwest::Url::host_str) {
        Some("openrouter.ai") => Some("openrouter"),
        Some("api.openai.com") => None,
        _ => Some(UNKNOWN),
    }
}

/// Whether a key for this provider is there. Its name alone says nothing about
/// who pays.
fn has_key_of(provider: &str, env: &Env) -> bool {
    let keys: &[&str] = match provider {
        "openai" => &["OPENAI_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "deepseek" => &["DEEPSEEK_API_KEY"],
        "google" => &["GOOGLE_GENERATIVE_AI_API_KEY", "GEMINI_API_KEY"],
        "xai" => &["XAI_API_KEY"],
        "groq" => &["GROQ_API_KEY"],
        "opencode" => &["OPENCODE_API_KEY"],
        _ => &[],
    };
    keys.iter().any(|key| has(env, key))
}

/// How a run is paid, and to whom.
fn billed(adapter: &str, env: &Env, provider: &str) -> (&'static str, String) {
    let by_key = |keys: &[&str]| match keys.iter().any(|key| has(env, key)) {
        true => METERED,
        false => INCLUDED,
    };
    let (how, who) = match adapter {
        "claude_local" => billed_for_claude(env),
        "codex_local" => {
            let how = by_key(&["OPENAI_API_KEY", "CODEX_API_KEY"]);
            match other_than_openai(env) {
                Some("openrouter") => (METERED, "openrouter"),
                _ if how == INCLUDED => (how, "chatgpt"),
                other => (how, other.unwrap_or("openai")),
            }
        }
        "gemini_local" => (by_key(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]), "google"),
        "cursor" => {
            let how = by_key(&["CURSOR_API_KEY", "OPENAI_API_KEY"]);
            match other_than_openai(env) {
                Some("openrouter") => (METERED, "openrouter"),
                _ => (how, "cursor"),
            }
        }
        "cursor_cloud" => (METERED, "cursor"),
        "grok_local" => match by_key(&["XAI_API_KEY"]) {
            METERED => (METERED, "xai"),
            how => (how, "grok"),
        },
        "kimi_local" => (by_key(&["KIMI_MODEL_API_KEY"]), "moonshot"),
        "opencode_local" => {
            let how = if has_key_of(provider, env) {
                METERED
            } else {
                UNKNOWN
            };
            let other = other_than_openai(env).filter(|_| provider == "openai");
            (how, other.unwrap_or(provider))
        }
        _ => (UNKNOWN, provider),
    };
    (how, who.to_owned())
}

/// How it is written in the books (TS `normalizeLedgerBillingType`).
fn in_books(said: &str) -> &'static str {
    match said {
        "api" | METERED => METERED,
        "subscription" | INCLUDED => INCLUDED,
        "subscription_overage" => "subscription_overage",
        "credits" => "credits",
        "fixed" => "fixed",
        _ => UNKNOWN,
    }
}

/// Add to what an adapter reported who is billed for it and where it worked.
pub(crate) fn complete(
    mut usage: Value,
    (adapter, env): (&str, &Env),
    issue: Option<&Issue>,
) -> Value {
    if !usage.is_object() {
        return usage;
    }
    let word = |usage: &Value, key: &str| {
        let word = usage[key].as_str().map(str::trim);
        word.filter(|word| !word.is_empty()).map(str::to_owned)
    };
    let provider = word(&usage, "provider").unwrap_or_else(|| UNKNOWN.to_owned());
    let (mut how, who) = billed(adapter, env, &provider);
    // A key that is not in the environment, as from signing in to the console.
    if how == INCLUDED && word(&usage, "apiKeySource").is_some() {
        how = METERED;
    }
    let how = word(&usage, "billingType").map_or(how, |said| in_books(&said));
    usage["billingType"] = json!(how);
    if word(&usage, "biller").is_none() {
        usage["biller"] = json!(who);
    }
    // One name for the same.
    if usage["cachedInputTokens"].is_null() && !usage["cacheReadInputTokens"].is_null() {
        usage["cachedInputTokens"] = usage["cacheReadInputTokens"].clone();
    }
    if usage["costUsd"].is_null()
        && usage["costUsdExact"].is_null()
        && let Some(sum) = reported_sub_cents(&usage)
    {
        let (dollars, rest) = (sum / 1_000_000_000, sum % 1_000_000_000);
        usage["costUsdExact"] = json!(format!("{dollars}.{rest:09}"));
    }
    usage["ledgerScope"] = json!({
        "issueId": issue.map(|issue| issue.id),
        "projectId": issue.and_then(|issue| issue.project_id),
    });
    usage
}

/// Book a run that is over. When that fails it is tried again later.
pub(crate) async fn book(store: &Store, run: Uuid) -> Result<bool, StoreError> {
    let booked = store.book_run(run).await;
    if let Err(err) = &booked {
        tracing::error!(%run, %err, "what a run cost could not be booked");
        if let Err(err) = store.note_not_booked(run, &err.to_string()).await {
            tracing::error!(%run, %err, "nor could it be noted");
        }
    }
    booked
}

/// Book a run that this server has ended, or tried to: others can have ended
/// it before, who did not know what it cost.
pub(crate) async fn keep_and_book(store: &Store, run: Uuid, usage: &Value) {
    let mut wait = FIRST_WAIT;
    for left in (0..TRIES).rev() {
        match store.keep_usage(run, usage).await {
            Ok(()) => break,
            // Nobody else knows what it used.
            Err(StoreError::Database(err)) if left > 0 => {
                tracing::warn!(%run, %err, ?wait, "what a run used is saved again");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(LONGEST_WAIT);
            }
            Err(err) => {
                tracing::error!(%run, %err, "what a run used could not be saved");
                break;
            }
        }
    }
    // What fails is told there.
    let _ = book(store, run).await;
}

/// Book what was left, until the server stops.
pub async fn watch(store: Store, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let runs = match store.runs_to_book(now()).await {
            Ok(runs) => runs,
            Err(err) => {
                tracing::error!(%err, "could not look which runs are not booked");
                continue;
            }
        };
        for run in runs {
            if shutdown.is_cancelled() {
                return;
            }
            // Told already.
            let _ = book(&store, run).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(all: &[(&str, &str)]) -> Env {
        let all = all.iter();
        all.map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_plan_is_told_from_what_is_paid_by_use() {
        let key = ("OPENAI_API_KEY", "x");
        for (adapter, said, how, who) in [
            ("claude_local", vec![], INCLUDED, "anthropic"),
            (
                "claude_local",
                vec![("ANTHROPIC_API_KEY", " ")],
                INCLUDED,
                "anthropic",
            ),
            (
                "claude_local",
                vec![("ANTHROPIC_API_KEY", "x")],
                METERED,
                "anthropic",
            ),
            (
                "claude_local",
                vec![("CLAUDE_CODE_USE_BEDROCK", "1")],
                METERED,
                "aws_bedrock",
            ),
            (
                "claude_local",
                vec![("ANTHROPIC_AUTH_TOKEN", "x")],
                UNKNOWN,
                UNKNOWN,
            ),
            ("codex_local", vec![], INCLUDED, "chatgpt"),
            ("codex_local", vec![key], METERED, "openai"),
            (
                "codex_local",
                vec![("OPENROUTER_API_KEY", "x")],
                METERED,
                "openrouter",
            ),
            (
                "codex_local",
                vec![key, ("OPENAI_BASE_URL", "http://mine")],
                METERED,
                UNKNOWN,
            ),
            (
                "codex_local",
                vec![key, ("OPENAI_BASE_URL", "https://api.openai.com/v1")],
                METERED,
                "openai",
            ),
            ("gemini_local", vec![], INCLUDED, "google"),
            ("grok_local", vec![("XAI_API_KEY", "x")], METERED, "xai"),
            ("opencode_local", vec![], UNKNOWN, "openai"),
            ("opencode_local", vec![key], METERED, "openai"),
            ("process", vec![key], UNKNOWN, "openai"),
        ] {
            let told = billed(adapter, &env(&said), "openai");
            assert_eq!(told, (how, who.to_owned()), "{adapter} {said:?}");
        }
    }

    #[test]
    fn claude_is_on_a_plan_only_when_nothing_says_otherwise() {
        for (said, how, who) in [
            (vec![("CLAUDE_CODE_USE_FOUNDRY", "1")], METERED, "azure"),
            (vec![("CLAUDE_CODE_USE_VERTEX", " Yes ")], METERED, "google"),
            (
                vec![("CLAUDE_CODE_USE_MANTLE", "ON")],
                METERED,
                "aws_bedrock",
            ),
            (
                vec![("CLAUDE_CODE_USE_ANTHROPIC_AWS", "TRUE")],
                METERED,
                "aws",
            ),
            (vec![("CLAUDE_CODE_USE_GATEWAY", "1")], METERED, UNKNOWN),
            (
                vec![("CLAUDE_CODE_USE_FOUNDRY", "0")],
                INCLUDED,
                "anthropic",
            ),
            (
                vec![("ANTHROPIC_BASE_URL", "http://mine")],
                UNKNOWN,
                UNKNOWN,
            ),
            (vec![("ANTHROPIC_BASE_URL", "mine")], UNKNOWN, UNKNOWN),
            (
                vec![
                    ("ANTHROPIC_BASE_URL", "http://mine"),
                    ("ANTHROPIC_API_KEY", "x"),
                ],
                METERED,
                UNKNOWN,
            ),
            (
                vec![("ANTHROPIC_BASE_URL", "https://api.anthropic.com/")],
                INCLUDED,
                "anthropic",
            ),
            (
                vec![("ANTHROPIC_CUSTOM_HEADERS", "X-Api-Key: x")],
                UNKNOWN,
                UNKNOWN,
            ),
            (
                vec![("ANTHROPIC_CUSTOM_HEADERS", "X-Team: a")],
                INCLUDED,
                "anthropic",
            ),
            (vec![("ANTHROPIC_PROFILE", "work")], METERED, "anthropic"),
            (
                vec![
                    ("ANTHROPIC_PROFILE", "work"),
                    ("CLAUDE_CODE_OAUTH_TOKEN", "x"),
                ],
                INCLUDED,
                "anthropic",
            ),
        ] {
            assert_eq!(billed_for_claude(&env(&said)), (how, who), "{said:?}");
        }
    }

    #[test]
    fn a_key_that_only_the_program_knows_is_paid_by_use() {
        let said = json!({ "provider": "anthropic", "costUsd": 1, "apiKeySource": "apiKeyHelper" });
        let told = complete(said, ("claude_local", &env(&[])), None);
        assert_eq!(told["billingType"], METERED);
    }

    #[test]
    fn what_is_reported_is_kept_and_completed() {
        let none = env(&[]);
        let said = json!({
            "provider": "anthropic", "cacheReadInputTokens": 3, "costUsd": null,
            "amountSubCents": 1_250_000_001_i64,
        });
        let told = complete(said, ("claude_local", &none), None);
        assert_eq!(told["billingType"], INCLUDED);
        assert_eq!(told["biller"], "anthropic");
        assert_eq!(told["cachedInputTokens"], 3);
        assert_eq!(told["costUsdExact"], "1.250000001");
        assert_eq!(told["ledgerScope"]["issueId"], Value::Null);
        let own = json!({ "billingType": "api", "biller": "me", "costUsd": 1 });
        let told = complete(own, ("claude_local", &none), None);
        assert_eq!(
            (&told["billingType"], &told["biller"]),
            (&json!(METERED), &json!("me"))
        );
        assert!(told["costUsdExact"].is_null());
        assert_eq!(complete(json!(3), ("process", &none), None), json!(3));
    }
}
