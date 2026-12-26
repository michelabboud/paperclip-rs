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

use super::heartbeat;
use super::model_prices::{PRICES_OF, is_listed, price};
use super::text_provider::Used;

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
/// What a run is said to have used is of earlier ones, too.
const WHOLE_SESSION: &str = "session";
/// It used more than it is said to.
const LAST_REQUEST: &str = "last_request";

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

/// What a program tells of a whole session.
const COUNTS: [&str; 4] = [
    "inputTokens",
    "cachedInputTokens",
    "outputTokens",
    "cacheCreationInputTokens",
];

/// Take off what earlier runs used, when a program told of its whole session
/// (Codex up to 0.180 at least; TS books it again with each run). `resumed` is
/// the session that this run went on with.
pub(crate) async fn only_of_this(
    store: &Store,
    (company, agent, run): (Uuid, Uuid, Uuid),
    resumed: Option<&str>,
    usage: &mut Value,
) {
    let Some(totals) = usage.get("sessionTotals").cloned() else {
        return;
    };
    let Some(session) = totals["session"].as_str() else {
        return;
    };
    let before = match store.session_totals((company, agent, run), session).await {
        Ok(before) => before,
        Err(err) => {
            tracing::error!(%run, %err, "what a session used before is not known");
            None
        }
    };
    let Some(before) = before else {
        // Also when it has another name now, as it can begin with all of that.
        if resumed.is_some() {
            usage["usageBasis"] = json!(WHOLE_SESSION);
        }
        return;
    };
    // Not every version tells all of them.
    let both = COUNTS.iter().filter_map(|key| {
        let (now, before) = (totals[*key].as_i64(), before[*key].as_i64());
        Some((*key, now?.checked_sub(before?)?))
    });
    let both: Vec<_> = both.collect();
    // Less than before is a count that began again.
    if both.iter().any(|(_, more)| *more < 0) {
        return;
    }
    for key in COUNTS {
        let more = both.iter().find(|(known, _)| *known == key);
        match more {
            Some((_, more)) => usage[key] = json!(more),
            None if totals[key].is_null() => {}
            None => usage[key] = Value::Null,
        }
    }
}

/// What the list prices of its maker come to for a run whose program did not say
/// what it cost (TS `priceCodexReceipt`, `priceAnthropicReceipt`,
/// `estimateLostReceipt`). Of one that was stopped it is the least it can be.
/// Only for what the maker bills for by use: others have prices of their own.
/// With it comes what it rests on.
fn estimate(usage: &Value) -> Option<(i64, String)> {
    let provider = usage["provider"].as_str()?;
    let of_models = [&usage["usageByModel"], &usage["models"]];
    let is_one_model = of_models
        .iter()
        .all(|list| list.as_array().is_none_or(Vec::is_empty));
    if usage["billingType"] != METERED || usage["biller"] != provider || !is_one_model {
        return None;
    }
    if usage["usageBasis"] == WHOLE_SESSION {
        return None;
    }
    let count = |key: &str| usage[key].as_i64().filter(|count| *count >= 0);
    // From the cache it costs a tenth or less.
    let from_cache = count("cachedInputTokens")?;
    let written = count("cacheCreationInputTokens");
    // What is written to its cache costs twice as much, so that it has to be known.
    if provider == "anthropic" && written.is_none() {
        return None;
    }
    let (input, output) = (count("inputTokens")?, count("outputTokens")?);
    let all = input.checked_add(from_cache)?;
    if all == 0 && output == 0 {
        return None;
    }
    let used = Used {
        input: Some(all),
        output: Some(output),
        from_cache,
        to_cache: written.unwrap_or(0),
    };
    let model = usage["model"].as_str()?;
    let sum = price(provider, model, used)?;
    let (sum, tier) = match usage["serviceTier"].as_str() {
        None | Some("standard" | "default") => (sum, "standard"),
        Some("fast" | "priority") if provider == "openai" => (sum.checked_mul(2)?, "fast"),
        Some(_) => return None,
    };
    let mut why = format!("The list prices of the provider for {tier} use; not an invoice");
    if !is_listed(provider, model) {
        why.push_str(". This model is not in the list, so that the most of its family is taken");
    }
    if usage["usageBasis"] == LAST_REQUEST {
        why.push_str(". Only the last request is known, so that it was more");
    } else if usage["complete"] == false {
        why.push_str(". The run did not end by itself, so that it can have been more");
    }
    Some((sum, why))
}

fn dollars(sub_cents: i64) -> String {
    let (dollars, rest) = (sub_cents / 1_000_000_000, sub_cents % 1_000_000_000);
    format!("{dollars}.{rest:09}")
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
        usage["costUsdExact"] = json!(dollars(sum));
    }
    // Only the server says these.
    usage["costStatus"] = Value::Null;
    usage["pricingProvenance"] = Value::Null;
    let said = ["costUsd", "costUsdExact", "amountSubCents", "costCents"];
    if said.iter().all(|key| usage[*key].is_null())
        && let Some((sum, why)) = estimate(&usage)
    {
        usage["costUsdExact"] = json!(dollars(sum));
        usage["costStatus"] = json!("estimated");
        usage["pricingProvenance"] = json!({
            "source": "rate_card",
            "version": PRICES_OF,
            "evidence": why,
        });
    } else if usage["usageBasis"] == WHOLE_SESSION && reported_sub_cents(&usage).is_none() {
        // That is known, so no budget waits for somebody to price it.
        usage["pricingProvenance"] = json!({
            "source": UNKNOWN,
            "evidence": "The program told of its whole session, and what of it was used before \
                         is not known",
        });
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
    if matches!(booked, Ok(true)) {
        match store.company_of_run(run).await {
            Ok(Some(company)) => judge(store, company).await,
            Ok(None) => {}
            Err(err) => tracing::error!(%run, %err, "whose budgets a run counts for is not known"),
        }
    }
    booked
}

/// Warn, pause and let go on by what the budgets of a company say now. What
/// fails is done within a minute; no run begins past a limit until then.
pub(crate) async fn judge(store: &Store, company: Uuid) {
    match store.judge_budgets(company, now()).await {
        Ok(stopped) => {
            for run in stopped {
                heartbeat::signal_cancel(&run);
            }
        }
        Err(err) => tracing::error!(%company, %err, "the budgets of a company could not be judged"),
    }
}

/// Whether what a run says it cost is money that somebody asks for. A plan has
/// it, too.
pub(crate) fn is_paid_by_use(usage: Value, billed_to: (&str, &Env)) -> bool {
    complete(usage, billed_to, None)["billingType"] != INCLUDED
}

/// Count what a run that still works said it cost so far. The budgets are
/// judged by it within a minute.
pub(crate) async fn count_so_far(store: &Store, run: Uuid, usage: &Value) {
    // Of a whole session, earlier runs are in it.
    if usage["usageBasis"] == WHOLE_SESSION || !usage["sessionTotals"].is_null() {
        return;
    }
    let Some(sum) = reported_sub_cents(usage).filter(|sum| *sum > 0) else {
        return;
    };
    if let Err(err) = store.note_cost_so_far(run, sum).await {
        tracing::warn!(%run, %err, "what a run cost so far was not kept");
    }
}

/// The same for all, as a month ends without anything being booked.
async fn judge_all(store: &Store, shutdown: &CancellationToken) {
    if let Err(err) = store.let_go_of_leftovers().await {
        tracing::error!(%err, "what is held for runs that are over could not be freed");
    }
    match store.costs_left_behind(now()).await {
        Ok(left) => {
            for (run, sum, place) in left {
                // Its program is still ending, and says more than that.
                if heartbeat::is_seen_to(run) {
                    continue;
                }
                let usage = json!({
                    "billingType": METERED, "costUsdExact": dollars(sum), "complete": false,
                    "ledgerScope": place,
                });
                keep_and_book(store, run, &usage).await;
            }
        }
        Err(err) => tracing::error!(%err, "could not look what costs are left behind"),
    }
    match store.companies_with_budgets().await {
        Ok(companies) => {
            for company in companies {
                if shutdown.is_cancelled() {
                    return;
                }
                judge(store, company).await;
            }
        }
        Err(err) => tracing::error!(%err, "could not look who has a budget"),
    }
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

/// Book what was left and judge the budgets, until the server stops.
pub async fn watch(store: Store, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let runs = store.runs_to_book(now()).await.unwrap_or_else(|err| {
            tracing::error!(%err, "could not look which runs are not booked");
            Vec::new()
        });
        for run in runs {
            if shutdown.is_cancelled() {
                return;
            }
            // Told already.
            let _ = book(&store, run).await;
        }
        judge_all(&store, &shutdown).await;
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
    fn what_nobody_priced_is_estimated_when_its_maker_bills_for_it() {
        let paid = env(&[("OPENAI_API_KEY", "x"), ("ANTHROPIC_API_KEY", "x")]);
        let codex = |model: &str| {
            json!({
                "provider": "openai", "model": model, "inputTokens": 1_000,
                "cachedInputTokens": 200, "outputTokens": 100, "costUsd": null,
            })
        };
        let told = complete(codex("gpt-6-sol"), ("codex_local", &paid), None);
        // 1,000 x $2, 200 x $0.2 and 100 x $10, each for a million.
        assert_eq!(told["costUsdExact"], "0.003040000", "{told}");
        assert_eq!(told["costStatus"], "estimated");
        let mut fast = codex("gpt-6-sol");
        fast["serviceTier"] = json!("fast");
        let told = complete(fast, ("codex_local", &paid), None);
        assert_eq!(told["costUsdExact"], "0.006080000", "{told}");
        let why = told["pricingProvenance"]["evidence"].as_str().unwrap();
        assert!(why.contains("fast use"), "{why}");
        let mut last = codex("gpt-6-sol");
        last["usageBasis"] = json!(LAST_REQUEST);
        let told = complete(last, ("codex_local", &paid), None);
        assert_eq!(told["costUsdExact"], "0.003040000", "{told}");
        let why = told["pricingProvenance"]["evidence"].as_str().unwrap();
        assert!(why.contains("it was more"), "{why}");
        // What cannot be known: earlier runs are in it, how fast it was, what came
        // from the cache, and which model did what.
        for (key, value) in [
            ("usageBasis", json!("session")),
            ("serviceTier", json!("flex")),
            ("cachedInputTokens", Value::Null),
            ("models", json!(["gpt-6-sol", "gpt-6-luna"])),
        ] {
            let mut odd = codex("gpt-6-sol");
            odd[key] = value;
            let told = complete(odd, ("codex_local", &paid), None);
            assert!(told["costUsdExact"].is_null(), "{key} {told}");
            // Nobody has to price what cannot be known.
            let is_known = key == "usageBasis";
            assert_eq!(told["pricingProvenance"].is_object(), is_known, "{key}");
        }
        // A plan, a model without a price, and somebody between.
        let other = env(&[("OPENAI_API_KEY", "x"), ("OPENAI_BASE_URL", "http://mine")]);
        for (model, env) in [
            ("gpt-6-sol", &env(&[])),
            ("gpt-9", &paid),
            ("gpt-6-sol", &other),
        ] {
            let told = complete(codex(model), ("codex_local", env), None);
            assert!(told["costUsdExact"].is_null(), "{told}");
            assert!(told["costStatus"].is_null(), "{told}");
        }
        // Claude says it itself, unless it was stopped.
        let mut stopped = json!({
            "provider": "anthropic", "model": "claude-opus-5-5", "inputTokens": 700,
            "cacheReadInputTokens": 200, "outputTokens": 100, "costUsd": null,
        });
        let told = complete(stopped.clone(), ("claude_local", &paid), None);
        assert!(told["costUsdExact"].is_null(), "{told}");
        stopped["cacheCreationInputTokens"] = json!(300);
        let told = complete(stopped.clone(), ("claude_local", &paid), None);
        // 400 x $4, 200 x $0.2, 300 x $8 and 100 x $20.
        assert_eq!(told["costUsdExact"], "0.006040000", "{told}");
        stopped["model"] = json!("claude-opus-9");
        stopped["complete"] = json!(false);
        let told = complete(stopped.clone(), ("claude_local", &paid), None);
        let why = told["pricingProvenance"]["evidence"].as_str().unwrap();
        assert!(why.contains("family") && why.contains("more"), "{why}");
        stopped["costUsd"] = json!(1);
        stopped["costStatus"] = json!("estimated");
        let told = complete(stopped, ("claude_local", &paid), None);
        assert!(told["costStatus"].is_null() && told["costUsdExact"].is_null());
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
