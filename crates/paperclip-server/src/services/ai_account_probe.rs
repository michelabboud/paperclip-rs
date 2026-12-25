//! On-demand account observations for saved AI connections (W5-20
//! S4, plan D57; TS `ai-connection-usage.ts`,
//! `ai-account-identity.ts`, `openai-account-identity.ts`).
//! Credentials go to fixed provider endpoints only and never through
//! a redirect. Provider failures become a status in the body. Tokens,
//! account ids and provider error text are never returned or logged;
//! plan types, limit names and currencies pass through as answered.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// Longer, as the answer must not get lost.
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BODY_BYTES: usize = 256 * 1024;
const LABEL_MAX: usize = 254;
const ACCESS_TOKEN_MAX: usize = 32_768;
const ANTHROPIC_OAUTH_BETA: &str = "oauth-2025-04-20";
const FIVE_HOURS: i64 = 18_000;
const ONE_DAY: i64 = 86_400;
const ONE_WEEK: i64 = 604_800;

const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_RENEWAL_URL: &str = "https://auth.openai.com/oauth/token";
/// Of the Codex program, for which people signed in.
const CODEX_CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_ACCOUNTS_URL: &str = "https://chatgpt.com/backend-api/wham/accounts/check";
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
const GROK_USAGE_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const OPENROUTER_KEY_URL: &str = "https://openrouter.ai/api/v1/key";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFailure {
    AuthenticationRequired,
    PermissionDenied,
    RateLimited,
    ProviderUnavailable,
    InvalidResponse,
}

impl ProbeFailure {
    fn code(self) -> &'static str {
        match self {
            Self::AuthenticationRequired => "authentication_required",
            Self::PermissionDenied => "permission_denied",
            Self::RateLimited => "rate_limited",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::InvalidResponse => "invalid_response",
        }
    }

    /// "unavailable" needs a person; "error" may pass on its own.
    fn status(self) -> &'static str {
        match self {
            Self::AuthenticationRequired | Self::PermissionDenied => "unavailable",
            _ => "error",
        }
    }

    fn usage_message(self) -> &'static str {
        match self {
            Self::AuthenticationRequired => {
                "The provider could not authenticate this usage check. Reconnect the account."
            }
            Self::PermissionDenied => {
                "The provider denied access to usage limits for this credential. Its sign-in permissions may not include usage access."
            }
            Self::RateLimited => "The provider rate limited the usage check. Try again later.",
            Self::ProviderUnavailable => "Could not read provider usage. Try again later.",
            Self::InvalidResponse => {
                "The provider did not return usable limit data. Try again later."
            }
        }
    }

    fn identity_message(self, provider: &str) -> &'static str {
        let openai = provider == "openai";
        match self {
            Self::AuthenticationRequired => "Reconnect this account to check its account details.",
            Self::PermissionDenied if openai => {
                "OpenAI did not permit this connection to read the workspace name."
            }
            Self::PermissionDenied => {
                "Anthropic did not permit this connection to read the account email."
            }
            Self::RateLimited if openai => "OpenAI limited this account check. Try again later.",
            Self::RateLimited => "Anthropic limited this account check. Try again later.",
            Self::ProviderUnavailable => "Could not read the account details. Try again later.",
            Self::InvalidResponse if openai => "OpenAI did not return the selected workspace name.",
            Self::InvalidResponse => "Anthropic did not return an account email.",
        }
    }
}

/// One authorised read. No `Debug`: headers carry the credential.
pub struct ProbeRequest {
    pub url: &'static str,
    pub headers: Vec<(&'static str, String)>,
}

pub type ProbeFuture =
    Pin<Box<dyn Future<Output = Result<Map<String, Value>, ProbeFailure>> + Send>>;

/// Injection slot (`AiKeyVerifier` precedent): production is
/// [`HttpAiAccountReader`]; tests assign a fake on `AppState`.
pub trait AiAccountReader: Send + Sync {
    fn read(self: Arc<Self>, request: ProbeRequest) -> ProbeFuture;

    /// Exchange what a sign-in to ChatGPT is renewed with. It works once.
    fn renew(self: Arc<Self>, _refresh_token: String) -> ProbeFuture {
        Box::pin(async { Err(ProbeFailure::ProviderUnavailable) })
    }
}

pub struct HttpAiAccountReader;

/// TS readUsage: bounded JSON object, no redirects, one deadline
/// over headers and body.
async fn fetch_object(
    url: &str,
    headers: &[(&'static str, String)],
    timeout: Duration,
) -> Result<Map<String, Value>, ProbeFailure> {
    let unavailable = ProbeFailure::ProviderUnavailable;
    let mut header_map = HeaderMap::new();
    for (name, raw) in headers {
        let mut value = HeaderValue::from_str(raw).map_err(|_| unavailable)?;
        value.set_sensitive(true);
        header_map.insert(HeaderName::from_static(name), value);
    }
    let response = client(timeout)?
        .get(url)
        .headers(header_map)
        .send()
        .await
        .map_err(|_| unavailable)?;
    match response.status().as_u16() {
        200..=299 => {}
        401 => return Err(ProbeFailure::AuthenticationRequired),
        403 => return Err(ProbeFailure::PermissionDenied),
        429 => return Err(ProbeFailure::RateLimited),
        _ => return Err(unavailable),
    }
    object_of(response).await
}

fn client(timeout: Duration) -> Result<reqwest::Client, ProbeFailure> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(timeout)
        .build();
    client.map_err(|_| ProbeFailure::ProviderUnavailable)
}

/// As the Codex program does it (openai/codex, `login/src/auth/manager.rs`).
async fn exchange(url: &str, refresh_token: &str) -> Result<Map<String, Value>, ProbeFailure> {
    let unavailable = ProbeFailure::ProviderUnavailable;
    let asked = json!({
        "client_id": CODEX_CLIENT, "grant_type": "refresh_token", "refresh_token": refresh_token,
    });
    let asks = client(RENEWAL_TIMEOUT)?.post(url).json(&asked).send();
    let response = asks.await.map_err(|_| unavailable)?;
    match response.status().as_u16() {
        200..=299 => object_of(response).await,
        400 | 401 => Err(ProbeFailure::AuthenticationRequired),
        _ => Err(unavailable),
    }
}

async fn object_of(mut response: reqwest::Response) -> Result<Map<String, Value>, ProbeFailure> {
    let invalid = ProbeFailure::InvalidResponse;
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| invalid)? {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(invalid);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| invalid)
}

impl AiAccountReader for HttpAiAccountReader {
    fn read(self: Arc<Self>, request: ProbeRequest) -> ProbeFuture {
        Box::pin(async move { fetch_object(request.url, &request.headers, PROBE_TIMEOUT).await })
    }

    fn renew(self: Arc<Self>, refresh_token: String) -> ProbeFuture {
        Box::pin(async move { exchange(CODEX_RENEWAL_URL, &refresh_token).await })
    }
}

// -- JSON helpers -----------------------------------------------------------

/// JS-compatible number: whole values print without a fraction.
fn num(value: f64) -> Value {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn opt_num(value: Option<f64>) -> Value {
    value.map_or(Value::Null, num)
}

fn signed(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

fn number(value: &Value) -> Option<f64> {
    signed(value).filter(|n| *n >= 0.0)
}

fn string(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

/// Grok Cent messages are proto3 JSON: a present `{}` means zero.
fn amount(value: &Value) -> Option<f64> {
    match value.as_object() {
        Some(message) if message.is_empty() => Some(0.0),
        Some(message) => message.get("val").and_then(number),
        None => number(value),
    }
}

/// A number, or a plain decimal string (`-?\d+(\.\d+)?`).
fn balance(value: &Value) -> Option<f64> {
    let Some(text) = value.as_str() else {
        return signed(value);
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let plain = match unsigned.split_once('.') {
        Some((whole, fraction)) => digits(whole) && digits(fraction),
        None => digits(unsigned),
    };
    plain
        .then(|| text.parse::<f64>().ok())
        .flatten()
        .filter(|n| n.is_finite())
}

pub fn iso_millis(at: OffsetDateTime) -> String {
    let format = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    at.to_offset(time::UtcOffset::UTC)
        .format(&format)
        .unwrap_or_default()
}

/// Epoch seconds or an RFC 3339 string.
fn instant(value: &Value) -> Option<OffsetDateTime> {
    if let Some(text) = value.as_str() {
        return OffsetDateTime::parse(text, &Rfc3339).ok();
    }
    let millis = signed(value)? * 1000.0;
    OffsetDateTime::from_unix_timestamp_nanos((millis as i128).checked_mul(1_000_000)?).ok()
}

fn timestamp(value: &Value) -> Option<String> {
    instant(value).map(iso_millis)
}

/// A short, printable display label.
fn label(value: &Value) -> Option<&str> {
    let raw = value.as_str()?;
    let control = |c: char| c <= '\u{1f}' || c == '\u{7f}';
    (raw.encode_utf16().count() <= LABEL_MAX && !raw.contains(control))
        .then(|| raw.trim())
        .filter(|text| !text.is_empty())
}

fn encode_component(raw: &str) -> String {
    raw.bytes()
        .map(|byte| match byte {
            b if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) => {
                char::from(b).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

// -- observations -----------------------------------------------------------

#[derive(Default, Clone)]
struct Limit {
    id: String,
    label: String,
    scope: Option<String>,
    window_seconds: Option<f64>,
    /// Outer None = the field is not part of this provider's shape.
    reset_interval: Option<Option<String>>,
    resets_at: Option<String>,
    used_percent: Option<f64>,
    used: Option<f64>,
    limit: Option<f64>,
    remaining: Option<f64>,
    unit: Option<String>,
    limit_reached: Option<bool>,
    allowed: Option<bool>,
}

impl Limit {
    /// Derives the percentage and the reached flag from used/limit
    /// when the provider did not state them.
    fn finish(mut self) -> Self {
        let share = match (self.used, self.limit) {
            (Some(used), Some(limit)) if limit > 0.0 => Some(used / limit * 100.0),
            _ => None,
        };
        self.used_percent = self.used_percent.or(share);
        self.limit_reached = self.limit_reached.or(match self.used_percent {
            Some(percent) => Some(percent >= 100.0),
            None => self.used.zip(self.limit).map(|(used, limit)| used >= limit),
        });
        self
    }

    fn is_known(&self) -> bool {
        self.used_percent.is_some()
            || self.used.is_some()
            || self.limit.is_some()
            || self.limit_reached.is_some()
            || self.allowed.is_some()
    }

    fn json(&self) -> Value {
        let mut out = json!({
            "id": self.id,
            "label": self.label,
            "scope": self.scope,
            "windowDurationSeconds": opt_num(self.window_seconds),
            "resetsAt": self.resets_at,
            "usedPercent": opt_num(self.used_percent),
            "remainingPercent": opt_num(self.used_percent.map(|p| (100.0 - p).max(0.0))),
            "used": opt_num(self.used),
            "limit": opt_num(self.limit),
            "remaining": opt_num(self.remaining),
            "unit": self.unit,
            "limitReached": self.limit_reached,
            "allowed": self.allowed,
        });
        if let Some(interval) = &self.reset_interval {
            out["resetInterval"] = json!(interval);
        }
        out
    }
}

#[derive(Default)]
struct Overage {
    enabled: Option<bool>,
    available: Option<bool>,
    unlimited: Option<bool>,
    used: Option<f64>,
    limit: Option<f64>,
    remaining: Option<f64>,
    balance: Option<f64>,
    unit: Option<String>,
}

impl Overage {
    fn is_known(&self) -> bool {
        self.enabled.is_some()
            || self.available.is_some()
            || self.unlimited.is_some()
            || self.used.is_some()
            || self.limit.is_some()
            || self.remaining.is_some()
            || self.balance.is_some()
    }

    fn json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "available": self.available,
            "unlimited": self.unlimited,
            "used": opt_num(self.used),
            "limit": opt_num(self.limit),
            "remaining": opt_num(self.remaining),
            "balance": opt_num(self.balance),
            "unit": self.unit,
        })
    }
}

struct Observation {
    source: &'static str,
    plan_type: Option<String>,
    limits: Vec<Limit>,
    overage: Option<Overage>,
}

fn left(cap: Option<f64>, used: Option<f64>) -> Option<f64> {
    cap.zip(used).map(|(cap, used)| (cap - used).max(0.0))
}

fn bearer(token: &str) -> Result<(&'static str, String), ProbeFailure> {
    if token.trim().is_empty() {
        return Err(ProbeFailure::AuthenticationRequired);
    }
    Ok(("authorization", format!("Bearer {token}")))
}

/// Subscription credentials are the CLI's auth JSON.
fn parse_auth(credential: &str) -> Result<Value, ProbeFailure> {
    serde_json::from_str(credential).map_err(|_| ProbeFailure::AuthenticationRequired)
}

/// First present, non-null field (JS `a ?? b`).
fn either<'a>(first: &'a Value, second: &'a Value) -> &'a Value {
    if first.is_null() { second } else { first }
}

fn codex_group(limits: &mut Vec<Limit>, id: &str, name: &str, scope: Option<&str>, group: &Value) {
    let before = limits.len();
    let allowed = group["allowed"].as_bool();
    let reached = group["limit_reached"].as_bool();
    for (key, title) in [
        ("primary_window", "Primary"),
        ("secondary_window", "Secondary"),
    ] {
        let window = &group[key];
        if !window.is_object() {
            continue;
        }
        let used_percent = number(&window["used_percent"]);
        limits.push(
            Limit {
                id: format!("{id}.{key}"),
                label: format!("{name} · {title}"),
                scope: scope.map(str::to_owned),
                window_seconds: number(&window["limit_window_seconds"]),
                resets_at: timestamp(&window["reset_at"]),
                used_percent,
                // Admission covers the group; utilization the window.
                allowed,
                limit_reached: if used_percent.is_none() {
                    reached
                } else {
                    None
                },
                unit: Some("percent".to_owned()),
                ..Limit::default()
            }
            .finish(),
        );
    }
    if limits.len() == before && (reached.is_some() || allowed.is_some()) {
        limits.push(Limit {
            id: id.to_owned(),
            label: name.to_owned(),
            scope: scope.map(str::to_owned),
            allowed,
            limit_reached: reached,
            ..Limit::default()
        });
    }
}

fn codex_usage(body: &Value) -> Observation {
    let mut limits = Vec::new();
    codex_group(&mut limits, "codex", "Codex", None, &body["rate_limit"]);
    codex_group(
        &mut limits,
        "code_review",
        "Code review",
        Some("code_review"),
        &body["code_review_rate_limit"],
    );
    for (index, extra) in body["additional_rate_limits"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let fallback = format!("additional_{index}");
        let id = string(&extra["metered_feature"]).unwrap_or(&fallback);
        let name = string(&extra["limit_name"]).unwrap_or(id);
        codex_group(&mut limits, id, name, Some(id), &extra["rate_limit"]);
    }
    let spend = &body["spend_control"];
    if let Some(reached) = spend["reached"].as_bool() {
        let cap = &spend["individual_limit"];
        limits.push(
            Limit {
                id: "spend_control".to_owned(),
                label: "Workspace spend control".to_owned(),
                limit_reached: Some(reached),
                used_percent: number(&cap["used_percent"]),
                used: balance(&cap["used"]),
                limit: balance(&cap["limit"]),
                remaining: balance(&cap["remaining"]),
                resets_at: timestamp(&cap["reset_at"]),
                ..Limit::default()
            }
            .finish(),
        );
    }
    let credits = &body["credits"];
    let unlimited = credits["unlimited"].as_bool();
    Observation {
        source: "codex_wham",
        plan_type: string(&body["plan_type"]).map(str::to_owned),
        limits,
        overage: (!credits.is_null()).then(|| Overage {
            available: if unlimited == Some(true) {
                Some(true)
            } else {
                credits["has_credits"].as_bool()
            },
            unlimited,
            balance: balance(&credits["balance"]),
            unit: Some("credits".to_owned()),
            ..Overage::default()
        }),
    }
}

fn claude_label(id: &str) -> Option<&'static str> {
    Some(match id {
        "five_hour" => "5 hour limit",
        "seven_day" => "Weekly limit",
        "seven_day_sonnet" => "Sonnet weekly limit",
        "seven_day_opus" => "Opus weekly limit",
        "seven_day_oauth_apps" => "OAuth apps weekly limit",
        _ => return None,
    })
}

/// The model family named as a whole word (`\b(sonnet|opus)\b`).
fn model_family(name: &str) -> Option<&'static str> {
    name.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find_map(|word| {
            ["sonnet", "opus"]
                .into_iter()
                .find(|family| word.eq_ignore_ascii_case(family))
        })
}

/// One entry of the structured `limits` array, merged over a flat
/// entry only when both describe the same allowance.
fn claude_structured(limits: &mut Vec<Limit>, seen: &mut Vec<String>, index: usize, raw: &Value) {
    let Some(kind) = string(&raw["kind"]) else {
        return;
    };
    if raw.get("percent").is_none() && raw.get("resets_at").is_none() {
        return;
    }
    let scope = &raw["scope"];
    let group = string(&raw["group"]);
    let model = string(&scope["model"]["id"]).or(string(&scope["model"]["display_name"]));
    let surface = string(&scope["surface"])
        .or(string(&scope["surface"]["id"]))
        .or(string(&scope["surface"]["display_name"]));
    let account_wide = matches!(kind, "session" | "weekly_all");
    let family = model.filter(|_| surface.is_none()).and_then(model_family);
    let legacy = match (kind, family) {
        ("session", _) => "five_hour".to_owned(),
        ("weekly_all", _) => "seven_day".to_owned(),
        ("weekly_scoped", Some(family)) => format!("seven_day_{family}"),
        _ => format!("{kind}.{index}"),
    };
    let parts: Vec<String> = [("group", group), ("model", model), ("surface", surface)]
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| format!("{name}:{value}")))
        .collect();
    let base = if group.is_some() || (account_wide && !parts.is_empty()) {
        format!("{legacy}.scope.{}", encode_component(&parts.join("|")))
    } else {
        legacy.clone()
    };
    let id = if seen.contains(&base) {
        format!("{base}.{index}")
    } else {
        base.clone()
    };
    seen.push(base);

    let known = claude_label(&legacy);
    let mut name = known.map_or_else(|| kind.replace('_', " "), str::to_owned);
    // A family label already says which model it is.
    let show_model = known.is_none() || matches!(legacy.as_str(), "five_hour" | "seven_day");
    for part in [group, model.filter(|_| show_model), surface]
        .into_iter()
        .flatten()
    {
        name.push_str(" · ");
        name.push_str(part);
    }
    let previous = limits.iter().position(|entry| entry.id == id);
    let earlier = previous.map(|at| limits[at].clone()).unwrap_or_default();
    let entry = Limit {
        scope: if !parts.is_empty() {
            Some(parts.join(" · "))
        } else if account_wide {
            None
        } else {
            Some(id.clone())
        },
        id,
        label: name,
        window_seconds: if kind == "session" {
            Some(FIVE_HOURS as f64)
        } else {
            kind.starts_with("weekly_").then_some(ONE_WEEK as f64)
        },
        used_percent: number(&raw["percent"]).or(earlier.used_percent),
        resets_at: timestamp(&raw["resets_at"]).or(earlier.resets_at),
        unit: Some("percent".to_owned()),
        ..Limit::default()
    }
    .finish();
    match previous {
        Some(at) => limits[at] = entry,
        None => limits.push(entry),
    }
}

/// `{amount_minor, exponent, currency}` as (value, currency).
fn money(raw: &Value) -> Option<(f64, &str)> {
    const MAX_EXPONENT: u64 = 10;
    let minor = number(&raw["amount_minor"])?;
    let exponent = number(&raw["exponent"]).filter(|e| e.fract() == 0.0)? as u64;
    let currency = string(&raw["currency"])?;
    (exponent <= MAX_EXPONENT).then(|| (minor / 10f64.powi(exponent as i32), currency))
}

fn claude_usage(body: &Value) -> Observation {
    let mut limits = Vec::new();
    for (id, window) in body.as_object().into_iter().flatten() {
        if id == "extra_usage"
            || (window.get("utilization").is_none() && window.get("resets_at").is_none())
        {
            continue;
        }
        let account_wide = matches!(id.as_str(), "five_hour" | "seven_day");
        limits.push(
            Limit {
                id: id.clone(),
                label: claude_label(id).map_or_else(|| id.replace('_', " "), str::to_owned),
                scope: (!account_wide).then(|| id.clone()),
                window_seconds: if id == "five_hour" {
                    Some(FIVE_HOURS as f64)
                } else {
                    id.starts_with("seven_day").then_some(ONE_WEEK as f64)
                },
                resets_at: timestamp(&window["resets_at"]),
                used_percent: number(&window["utilization"]),
                unit: Some("percent".to_owned()),
                ..Limit::default()
            }
            .finish(),
        );
    }
    let mut seen = Vec::new();
    for (index, raw) in body["limits"].as_array().into_iter().flatten().enumerate() {
        claude_structured(&mut limits, &mut seen, index, raw);
    }

    let extra = &body["extra_usage"];
    let spend = &body["spend"];
    let legacy = !extra.is_null();
    if !legacy && spend.is_null() {
        return Observation {
            source: "anthropic_oauth",
            plan_type: None,
            limits,
            overage: None,
        };
    }
    let cap_money = money(&spend["limit"]);
    let used_money = money(&spend["used"]);
    let balance_money = money(&spend["balance"]);
    let unit = if legacy {
        Some("cents")
    } else {
        cap_money.or(used_money).or(balance_money).map(|(_, c)| c)
    };
    // Amounts in another currency are not comparable.
    let same_unit = |amount: Option<(f64, &str)>| {
        amount
            .filter(|(_, currency)| Some(*currency) == unit)
            .map(|(value, _)| value)
    };
    let (enabled, cap, used, percent) = if legacy {
        (
            extra["is_enabled"].as_bool(),
            number(&extra["monthly_limit"]),
            number(&extra["used_credits"]),
            number(&extra["utilization"]),
        )
    } else {
        (
            spend["enabled"].as_bool(),
            cap_money.map(|(value, _)| value),
            same_unit(used_money),
            number(&spend["percent"]),
        )
    };
    let remaining = left(cap, used);
    let off = enabled == Some(false);
    limits.push(
        Limit {
            id: "extra_usage".to_owned(),
            label: "Monthly extra usage".to_owned(),
            scope: Some("overage".to_owned()),
            used_percent: percent,
            used,
            limit: cap,
            remaining,
            unit: unit.map(str::to_owned),
            allowed: off.then_some(false),
            ..Limit::default()
        }
        .finish(),
    );
    Observation {
        source: "anthropic_oauth",
        plan_type: None,
        limits,
        overage: Some(Overage {
            enabled,
            available: (off || remaining == Some(0.0)).then_some(false),
            used,
            limit: cap,
            remaining,
            balance: same_unit(balance_money),
            unit: unit.map(str::to_owned),
            ..Overage::default()
        }),
    }
}

/// The key inside `{"<issuer>::<uuid>": {"key": …}}`.
fn grok_key(auth: &Value) -> Option<&str> {
    let entries = auth.as_object().filter(|map| map.len() == 1)?;
    let (identity, value) = entries.iter().next()?;
    let (issuer, id) = identity.rsplit_once("::")?;
    // Uuid::parse_str alone also takes the undashed form.
    let dashed = id.len() == 36 && Uuid::parse_str(id).is_ok();
    (!issuer.is_empty() && dashed)
        .then(|| string(&value["key"]))
        .flatten()
}

fn grok_usage(body: &Value) -> Observation {
    let config = &body["config"];
    let period = &config["currentPeriod"];
    let start = instant(either(&period["start"], &config["billingPeriodStart"]));
    let end = instant(either(&period["end"], &config["billingPeriodEnd"]));
    let duration = start
        .zip(end)
        .map(|(start, end)| (end - start).as_seconds_f64())
        .filter(|seconds| *seconds > 0.0);
    let used = amount(&config["used"]);
    let cap = amount(&config["monthlyLimit"]);
    let cents = || Some("cents".to_owned());
    let mut limits = vec![
        Limit {
            id: "grok_credits".to_owned(),
            label: "Grok plan credits".to_owned(),
            used_percent: number(&config["creditUsagePercent"]),
            used,
            limit: cap,
            remaining: left(cap, used),
            unit: cents(),
            resets_at: end.map(iso_millis),
            window_seconds: duration,
            ..Limit::default()
        }
        .finish(),
    ];
    let extra_used = amount(&config["onDemandUsed"]);
    let extra_cap = amount(&config["onDemandCap"]);
    let remaining = left(extra_cap, extra_used);
    let enabled = either(&body["on_demand_enabled"], &body["onDemandEnabled"]).as_bool();
    let prepaid = amount(&config["prepaidBalance"]);
    let overage =
        (enabled.is_some() || extra_used.is_some() || extra_cap.is_some() || prepaid.is_some())
            .then(|| Overage {
                enabled,
                available: (enabled == Some(false)
                    || (remaining == Some(0.0) && prepaid == Some(0.0)))
                .then_some(false),
                used: extra_used,
                limit: extra_cap,
                remaining,
                balance: prepaid,
                unit: cents(),
                ..Overage::default()
            });
    if overage.is_some() {
        limits.push(
            Limit {
                id: "grok_overage".to_owned(),
                label: "Grok on-demand credits".to_owned(),
                scope: Some("overage".to_owned()),
                used: extra_used,
                limit: extra_cap,
                remaining,
                unit: cents(),
                resets_at: timestamp(&config["billingPeriodEnd"]).or(end.map(iso_millis)),
                ..Limit::default()
            }
            .finish(),
        );
    }
    Observation {
        source: "grok_cli_billing",
        plan_type: string(either(
            &body["subscription_tier"],
            &body["subscriptionTier"],
        ))
        .map(str::to_owned),
        limits,
        overage,
    }
}

fn openrouter_usage(body: &Value) -> Observation {
    let data = &body["data"];
    let cap = number(&data["limit"]);
    let remaining = signed(&data["limit_remaining"]);
    let interval = string(&data["limit_reset"]).map(str::to_owned);
    let mut limits = vec![
        Limit {
            id: "key_credits".to_owned(),
            label: "API key credit cap".to_owned(),
            scope: Some("api_key".to_owned()),
            limit: cap,
            remaining,
            used: if cap.is_some() {
                left(cap, remaining)
            } else {
                number(&data["usage"])
            },
            unit: Some("USD".to_owned()),
            window_seconds: match interval.as_deref() {
                Some("daily") => Some(ONE_DAY as f64),
                Some("weekly") => Some(ONE_WEEK as f64),
                _ => None,
            },
            reset_interval: Some(interval),
            limit_reached: remaining.map(|left| left <= 0.0),
            ..Limit::default()
        }
        .finish(),
    ];
    let free = &data["free_model_daily_requests"];
    if free.as_object().is_some_and(|map| !map.is_empty()) {
        let remaining = number(&free["remaining"]);
        limits.push(
            Limit {
                id: "free_requests".to_owned(),
                label: "Free model daily requests".to_owned(),
                scope: Some("free_models".to_owned()),
                used: number(&free["used"]),
                limit: number(&free["limit"]),
                remaining,
                unit: Some("requests".to_owned()),
                window_seconds: Some(ONE_DAY as f64),
                limit_reached: remaining.map(|left| left == 0.0),
                ..Limit::default()
            }
            .finish(),
        );
    }
    // An uncapped key says nothing about the account's balance.
    Observation {
        source: "openrouter_key",
        plan_type: None,
        limits,
        overage: None,
    }
}

// -- probes -----------------------------------------------------------------

async fn read(
    reader: &Arc<dyn AiAccountReader>,
    url: &'static str,
    headers: Vec<(&'static str, String)>,
) -> Result<Value, ProbeFailure> {
    reader
        .clone()
        .read(ProbeRequest { url, headers })
        .await
        .map(Value::Object)
}

/// What the provider answers about the limits of a plan, as it says it.
pub(crate) async fn raw_usage(
    reader: &Arc<dyn AiAccountReader>,
    provider: &str,
    credential: &str,
) -> Result<Value, ProbeFailure> {
    if provider == "openai" {
        let auth = parse_auth(credential)?;
        let tokens = &auth["tokens"];
        let token = either(&tokens["access_token"], &auth["accessToken"]);
        let mut headers = vec![bearer(token.as_str().unwrap_or_default())?];
        if let Some(id) = string(either(&tokens["account_id"], &auth["accountId"])) {
            headers.push(("chatgpt-account-id", id.to_owned()));
        }
        return read(reader, CODEX_USAGE_URL, headers).await;
    }
    read(reader, CLAUDE_USAGE_URL, claude_headers(credential)?).await
}

fn claude_headers(credential: &str) -> Result<Vec<(&'static str, String)>, ProbeFailure> {
    Ok(vec![
        bearer(credential)?,
        ("anthropic-beta", ANTHROPIC_OAUTH_BETA.to_owned()),
    ])
}

/// Whose sign-in to Claude it is, as Anthropic says it.
pub(crate) async fn claude_profile(
    reader: &Arc<dyn AiAccountReader>,
    credential: &str,
) -> Result<Value, ProbeFailure> {
    read(reader, CLAUDE_PROFILE_URL, claude_headers(credential)?).await
}

async fn observe(
    reader: &Arc<dyn AiAccountReader>,
    provider: &str,
    credential: &str,
) -> Result<Observation, ProbeFailure> {
    let observation = match provider {
        "openai" => codex_usage(&raw_usage(reader, provider, credential).await?),
        "anthropic" => claude_usage(&raw_usage(reader, provider, credential).await?),
        "xai" => {
            let auth = parse_auth(credential)?;
            let headers = vec![
                bearer(grok_key(&auth).unwrap_or_default())?,
                ("x-xai-token-auth", "xai-grok-cli".to_owned()),
                ("accept", "application/json".to_owned()),
            ];
            grok_usage(&read(reader, GROK_USAGE_URL, headers).await?)
        }
        "openrouter" => {
            let headers = vec![bearer(credential)?];
            openrouter_usage(&read(reader, OPENROUTER_KEY_URL, headers).await?)
        }
        _ => return Err(ProbeFailure::ProviderUnavailable),
    };
    let known = observation.limits.iter().any(Limit::is_known)
        || observation.overage.as_ref().is_some_and(Overage::is_known);
    if known {
        Ok(observation)
    } else {
        Err(ProbeFailure::InvalidResponse)
    }
}

fn usage_failure(status: &str, code: &str, message: &str) -> Value {
    json!({
        "status": status,
        "checkedAt": iso_millis(OffsetDateTime::now_utc()),
        "source": null,
        "planType": null,
        "limits": [],
        "overage": null,
        "errorCode": code,
        "message": message,
    })
}

/// Usage body for an account that is not connected.
pub fn usage_disconnected() -> Value {
    usage_failure(
        "unavailable",
        "connection_unavailable",
        "Reconnect or enable this AI connection before checking usage.",
    )
}

/// Usage body for a sign-in method without usage limits.
pub fn usage_unsupported() -> Value {
    usage_failure(
        "unsupported",
        "unsupported",
        "This provider does not expose usage limits through this sign-in method.",
    )
}

/// TS probeAiConnectionUsage for a supported (provider, method).
pub async fn probe_usage(
    reader: &Arc<dyn AiAccountReader>,
    provider: &str,
    credential: &str,
) -> Value {
    match observe(reader, provider, credential).await {
        Ok(seen) => json!({
            "status": "ok",
            "checkedAt": iso_millis(OffsetDateTime::now_utc()),
            "source": seen.source,
            "planType": seen.plan_type,
            "limits": seen.limits.iter().map(Limit::json).collect::<Vec<_>>(),
            "overage": seen.overage.as_ref().map(Overage::json),
        }),
        Err(failure) => usage_failure(failure.status(), failure.code(), failure.usage_message()),
    }
}

fn identity_failure(status: &str, code: &str, message: &str) -> Value {
    json!({
        "status": status,
        "checkedAt": iso_millis(OffsetDateTime::now_utc()),
        "accountLabel": null,
        "organizationLabel": null,
        "errorCode": code,
        "message": message,
    })
}

/// Identity body for an account that is not connected.
pub fn identity_disconnected() -> Value {
    identity_failure(
        "unavailable",
        "connection_unavailable",
        "Reconnect or enable this connection to check its account details.",
    )
}

/// Identity body for a sign-in method without account details.
pub fn identity_unsupported() -> Value {
    identity_failure(
        "unavailable",
        "unsupported",
        "Account details are not available for this sign-in method.",
    )
}

/// `name@host.tld`, with no spaces, slashes or second `@`.
fn is_email(text: &str) -> bool {
    let banned = |c: char| c.is_whitespace() || matches!(c, '@' | '/' | '\\');
    text.split_once('@').is_some_and(|(user, host)| {
        !user.is_empty()
            && !text[user.len() + 1..].contains(banned)
            && !user.contains(banned)
            && host
                .rsplit_once('.')
                .is_some_and(|(name, tld)| !name.is_empty() && !tld.is_empty())
    })
}

/// (account label, organization label); None = not in the reply.
async fn identify(
    reader: &Arc<dyn AiAccountReader>,
    provider: &str,
    credential: &str,
) -> Result<Option<(Option<String>, Option<String>)>, ProbeFailure> {
    if provider == "anthropic" {
        let headers = vec![
            ("authorization", format!("Bearer {credential}")),
            ("anthropic-beta", ANTHROPIC_OAUTH_BETA.to_owned()),
        ];
        let profile = read(reader, CLAUDE_PROFILE_URL, headers).await?;
        return Ok(label(&profile["account"]["email"])
            .filter(|email| is_email(email))
            .map(|email| {
                let organization = label(&profile["organization"]["name"]);
                (Some(email.to_owned()), organization.map(str::to_owned))
            }));
    }
    let auth = parse_auth(credential)?;
    let tokens = &auth["tokens"];
    let token = either(&tokens["access_token"], &auth["accessToken"])
        .as_str()
        .filter(|token| {
            !token.is_empty()
                && token.len() <= ACCESS_TOKEN_MAX
                && !token.contains(|c: char| c <= ' ' || c == '\u{7f}')
        })
        .ok_or(ProbeFailure::AuthenticationRequired)?;
    let account_id = label(either(&tokens["account_id"], &auth["accountId"]))
        .ok_or(ProbeFailure::AuthenticationRequired)?;
    let headers = vec![
        ("authorization", format!("Bearer {token}")),
        ("chatgpt-account-id", account_id.to_owned()),
    ];
    let profile = read(reader, CODEX_ACCOUNTS_URL, headers).await?;
    // A list of accounts, or a map of {account: {account_id, …}}.
    let matches: Vec<&Value> = match &profile["accounts"] {
        Value::Array(accounts) => accounts.iter().filter(|a| a["id"] == account_id).collect(),
        Value::Object(accounts) => accounts
            .values()
            .map(|entry| &entry["account"])
            .filter(|a| a["account_id"] == account_id)
            .collect(),
        _ => Vec::new(),
    };
    let [selected] = matches.as_slice() else {
        return Ok(None);
    };
    if selected["is_deactivated"] == true {
        return Ok(None);
    }
    let unnamed_personal = selected["name"].is_null() && selected["structure"] == "personal";
    Ok(label(&selected["name"])
        .or(unnamed_personal.then_some("Personal workspace"))
        .map(|name| (None, Some(name.to_owned()))))
}

/// TS probeAiAccountIdentity for an anthropic/openai subscription.
pub async fn probe_identity(
    reader: &Arc<dyn AiAccountReader>,
    provider: &str,
    credential: &str,
) -> Value {
    let invalid = ProbeFailure::InvalidResponse;
    match identify(reader, provider, credential).await {
        Ok(Some((account, organization))) => json!({
            "status": "available",
            "checkedAt": iso_millis(OffsetDateTime::now_utc()),
            "accountLabel": account,
            "organizationLabel": organization,
        }),
        // An answered check without a name is final, not an error.
        Ok(None) => identity_failure(
            "unavailable",
            invalid.code(),
            invalid.identity_message(provider),
        ),
        Err(failure) => identity_failure(
            failure.status(),
            failure.code(),
            failure.identity_message(provider),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server that gives this answer once, and what it was asked.
    async fn serves(reply: String) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/usage", listener.local_addr().expect("addr"));
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            let is_whole = |request: &[u8]| {
                let request = String::from_utf8_lossy(request).to_lowercase();
                let Some((head, body)) = request.split_once("\r\n\r\n") else {
                    return false;
                };
                let length = head.split_once("content-length: ");
                let length = length.and_then(|(_, rest)| rest.lines().next()?.parse().ok());
                body.len() >= length.unwrap_or(0)
            };
            while !is_whole(&request) {
                let n = socket.read(&mut buf).await.expect("read");
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            // The client may hang up on an oversized body.
            let _ = socket.write_all(reply.as_bytes()).await;
            let _ = socket.shutdown().await;
            String::from_utf8_lossy(&request).to_lowercase()
        });
        (url, task)
    }

    async fn fetch(reply: String) -> (Result<Map<String, Value>, ProbeFailure>, String) {
        let (url, task) = serves(reply).await;
        let headers = [("authorization", "Bearer t".to_owned())];
        let result = fetch_object(&url, &headers, Duration::from_secs(5)).await;
        (result, task.await.expect("server"))
    }

    fn reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn ai_probe_transport_is_bounded() {
        let (body, request) = fetch(reply("200 OK", r#"{"a":1}"#)).await;
        assert_eq!(body.expect("object")["a"], 1);
        assert!(request.contains("authorization: bearer t"), "{request}");
        let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(MAX_BODY_BYTES));
        for (raw, expected) in [
            (
                reply("401 Unauthorized", ""),
                ProbeFailure::AuthenticationRequired,
            ),
            (reply("403 Forbidden", ""), ProbeFailure::PermissionDenied),
            (
                reply("429 Too Many Requests", ""),
                ProbeFailure::RateLimited,
            ),
            (
                reply("500 Internal Server Error", ""),
                ProbeFailure::ProviderUnavailable,
            ),
            (reply("200 OK", "[]"), ProbeFailure::InvalidResponse),
            (reply("200 OK", &oversized), ProbeFailure::InvalidResponse),
        ] {
            assert_eq!(fetch(raw).await.0, Err(expected));
        }
    }

    #[tokio::test]
    async fn a_sign_in_is_exchanged_once() {
        for (raw, given) in [
            (reply("200 OK", r#"{"access_token":"new"}"#), Ok("new")),
            (
                reply("400 Bad Request", "used"),
                Err(ProbeFailure::AuthenticationRequired),
            ),
            (
                reply("502 Bad Gateway", ""),
                Err(ProbeFailure::ProviderUnavailable),
            ),
        ] {
            let (url, task) = serves(raw).await;
            let told = exchange(&url, "once").await;
            let told = told.map(|told| told["access_token"].clone());
            assert_eq!(told, given.map(|token| json!(token)));
            let asked = task.await.expect("server");
            assert!(asked.starts_with("post "), "{asked}");
            for part in [
                r#""grant_type":"refresh_token""#,
                r#""refresh_token":"once""#,
            ] {
                assert!(asked.contains(part), "{asked}");
            }
        }
    }

    #[tokio::test]
    async fn ai_probe_never_follows_redirects_and_gives_up() {
        // The target would answer; it must not be asked.
        let target = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let target_url = format!("http://{}/", target.local_addr().expect("addr"));
        let raw = format!(
            "HTTP/1.1 302 Found\r\nlocation: {target_url}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        assert_eq!(fetch(raw).await.0, Err(ProbeFailure::ProviderUnavailable));
        let contacted = tokio::time::timeout(Duration::from_millis(200), target.accept()).await;
        assert!(contacted.is_err(), "redirect target was contacted");
        // Connected but never answered: the deadline ends it.
        let silent = fetch_object(&target_url, &[], Duration::from_millis(200));
        let ended = tokio::time::timeout(Duration::from_secs(5), silent).await;
        assert_eq!(
            ended.expect("deadline"),
            Err(ProbeFailure::ProviderUnavailable)
        );
    }

    type Sent = (&'static str, Vec<(&'static str, String)>);

    struct Recorder(std::sync::Mutex<Vec<Sent>>);

    impl AiAccountReader for Recorder {
        fn read(self: Arc<Self>, request: ProbeRequest) -> ProbeFuture {
            let sent = (request.url, request.headers);
            self.0.lock().expect("sent").push(sent);
            Box::pin(async { Err(ProbeFailure::RateLimited) })
        }
    }

    /// Each credential goes to its own provider, spelled out here.
    #[tokio::test]
    async fn ai_probe_sends_each_credential_to_its_provider() {
        let recorder = Arc::new(Recorder(std::sync::Mutex::default()));
        let reader: Arc<dyn AiAccountReader> = recorder.clone();
        let grok = r#"{"https://auth.x.ai::0190a1b2-0000-7000-8000-000000000001":{"key":"tok"}}"#;
        for (provider, credential) in [
            ("openai", CODEX_AUTH),
            ("anthropic", "tok"),
            ("xai", grok),
            ("openrouter", "tok"),
        ] {
            probe_usage(&reader, provider, credential).await;
        }
        for (provider, credential) in [("openai", CODEX_AUTH), ("anthropic", "tok")] {
            probe_identity(&reader, provider, credential).await;
        }
        let sent = recorder.0.lock().expect("sent");
        let urls: Vec<&str> = sent.iter().map(|(url, _)| *url).collect();
        assert_eq!(
            urls,
            [
                "https://chatgpt.com/backend-api/wham/usage",
                "https://api.anthropic.com/api/oauth/usage",
                "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
                "https://openrouter.ai/api/v1/key",
                "https://chatgpt.com/backend-api/wham/accounts/check",
                "https://api.anthropic.com/api/oauth/profile",
            ]
        );
        for (url, headers) in sent.iter() {
            let value = |name: &str| {
                let found = headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name));
                found.map(|(_, v)| v.as_str())
            };
            assert_eq!(value("authorization"), Some("Bearer tok"), "{url}");
            let account = url.contains("chatgpt.com").then_some("acc");
            assert_eq!(value("chatgpt-account-id"), account, "{url}");
        }
    }

    struct Fake(Result<Value, ProbeFailure>);

    impl AiAccountReader for Fake {
        fn read(self: Arc<Self>, _request: ProbeRequest) -> ProbeFuture {
            let result = self
                .0
                .clone()
                .map(|body| body.as_object().cloned().expect("object body"));
            Box::pin(async move { result })
        }
    }

    fn fake(body: Value) -> Arc<dyn AiAccountReader> {
        Arc::new(Fake(Ok(body)))
    }

    const CODEX_AUTH: &str = r#"{"tokens":{"access_token":"tok","account_id":"acc"}}"#;

    #[tokio::test]
    async fn ai_usage_maps_codex_windows() {
        let body = json!({
            "plan_type": "pro",
            "rate_limit": { "allowed": true, "limit_reached": false,
                "primary_window": { "used_percent": 30.0, "limit_window_seconds": 18000, "reset_at": 1_800_000_000 },
                "secondary_window": { "used_percent": 100 } },
            "additional_rate_limits": [{ "metered_feature": "spark", "rate_limit": { "limit_reached": true } }],
            "credits": { "has_credits": true, "unlimited": false, "balance": "12.50" },
        });
        let seen = probe_usage(&fake(body), "openai", CODEX_AUTH).await;
        assert_eq!(seen["status"], "ok");
        assert_eq!(seen["planType"], "pro");
        let primary = &seen["limits"][0];
        assert_eq!(primary["id"], "codex.primary_window");
        assert_eq!(primary["usedPercent"], 30);
        assert_eq!(primary["remainingPercent"], 70);
        assert_eq!(primary["resetsAt"], "2027-01-15T08:00:00.000Z");
        assert_eq!(primary["limitReached"], false);
        assert_eq!(seen["limits"][1]["limitReached"], true);
        assert_eq!(seen["limits"][2]["id"], "spark");
        assert_eq!(seen["limits"][2]["limitReached"], true);
        assert_eq!(seen["overage"]["balance"], 12.5);
        assert_eq!(seen["overage"]["available"], true);
    }

    #[tokio::test]
    async fn ai_usage_maps_claude_flat_and_structured_limits() {
        let body = json!({
            "five_hour": { "utilization": 40, "resets_at": "2026-12-23T10:00:00Z" },
            "limits": [
                { "kind": "session", "percent": 45 },
                { "kind": "weekly_scoped", "percent": 10, "scope": { "model": { "id": "claude-opus-5" } } },
                { "kind": "weekly_all", "percent": 5, "group": "team a" },
            ],
            "spend": { "enabled": true, "limit": { "amount_minor": 5000, "exponent": 2, "currency": "USD" },
                "used": { "amount_minor": 5000, "exponent": 2, "currency": "USD" } },
        });
        let seen = probe_usage(&fake(body), "anthropic", "tok").await;
        let limits = seen["limits"].as_array().expect("limits");
        let ids: Vec<&str> = limits.iter().filter_map(|l| l["id"].as_str()).collect();
        assert_eq!(
            ids,
            [
                "five_hour",
                "seven_day_opus",
                "seven_day.scope.group%3Ateam%20a",
                "extra_usage"
            ]
        );
        // Merged: the structured percent over the flat reset time.
        assert_eq!(limits[0]["usedPercent"], 45);
        assert_eq!(limits[0]["resetsAt"], "2026-12-23T10:00:00.000Z");
        assert_eq!(limits[1]["label"], "Opus weekly limit");
        assert_eq!(limits[1]["scope"], "model:claude-opus-5");
        assert_eq!(limits[3]["limitReached"], true);
        assert_eq!(limits[3]["unit"], "USD");
        assert_eq!(seen["overage"]["available"], false);
        assert_eq!(seen["overage"]["limit"], 50);
    }

    #[tokio::test]
    async fn ai_usage_maps_grok_and_openrouter() {
        let auth = r#"{"https://auth.x.ai::0190a1b2-0000-7000-8000-000000000001":{"key":"tok"}}"#;
        let body = json!({ "subscriptionTier": "heavy", "on_demand_enabled": true, "config": {
            "used": {}, "monthlyLimit": { "val": 1000 }, "creditUsagePercent": 0.5,
            "onDemandUsed": { "val": 5 }, "onDemandCap": { "val": 5 },
            "billingPeriodStart": "2026-12-01T00:00:00Z", "billingPeriodEnd": "2026-12-02T00:00:00Z" } });
        let seen = probe_usage(&fake(body), "xai", auth).await;
        assert_eq!(seen["limits"][0]["usedPercent"], 0.5);
        assert_eq!(seen["limits"][0]["used"], 0);
        assert_eq!(seen["limits"][0]["windowDurationSeconds"], 86400);
        assert_eq!(seen["limits"][1]["limitReached"], true);
        assert_eq!(seen["overage"]["available"], Value::Null);
        // The credential must be a single `<issuer>::<uuid>` entry.
        for bad in [
            "{}",
            "nope",
            r#"{"x":{"key":"tok"}}"#,
            r#"{"x::0190a1b2000070008000000000000001":{"key":"tok"}}"#,
        ] {
            let seen = probe_usage(&fake(json!({})), "xai", bad).await;
            assert_eq!(seen["errorCode"], "authentication_required", "{bad}");
        }

        let body =
            json!({ "data": { "limit": 10, "limit_remaining": -1, "limit_reset": "daily" } });
        let seen = probe_usage(&fake(body), "openrouter", "tok").await;
        let key = &seen["limits"][0];
        assert_eq!(key["used"], 11);
        assert_eq!(key["remaining"], -1);
        assert_eq!(key["limitReached"], true);
        assert_eq!(key["resetInterval"], "daily");
    }

    #[tokio::test]
    async fn ai_usage_failures_stay_in_the_body() {
        for (failure, status) in [
            (ProbeFailure::AuthenticationRequired, "unavailable"),
            (ProbeFailure::PermissionDenied, "unavailable"),
            (ProbeFailure::RateLimited, "error"),
            (ProbeFailure::ProviderUnavailable, "error"),
        ] {
            let reader: Arc<dyn AiAccountReader> = Arc::new(Fake(Err(failure)));
            let seen = probe_usage(&reader, "openrouter", "tok").await;
            assert_eq!(seen["status"], status);
            assert_eq!(seen["errorCode"], failure.code());
            assert_eq!(seen["limits"], json!([]));
        }
        // An answer that states nothing is not "ok".
        let seen = probe_usage(&fake(json!({ "data": {} })), "openrouter", "tok").await;
        assert_eq!(seen["errorCode"], "invalid_response");
    }

    #[tokio::test]
    async fn ai_identity_reads_only_the_selected_account() {
        let profile =
            json!({ "account": { "email": "a@b.co" }, "organization": { "name": "Org" } });
        let seen = probe_identity(&fake(profile), "anthropic", "tok").await;
        assert_eq!(seen["accountLabel"], "a@b.co");
        assert_eq!(seen["organizationLabel"], "Org");
        for email in ["nope", "a@b", "a@@b.co", "a b@c.co", "a@b/c.co", "a@b.co\n"] {
            let profile = json!({ "account": { "email": email } });
            let seen = probe_identity(&fake(profile), "anthropic", "tok").await;
            assert_eq!(seen["errorCode"], "invalid_response", "{email}");
            assert_eq!(seen["status"], "unavailable");
        }

        let list = json!({ "accounts": [{ "id": "acc", "name": "Team" }, { "id": "other", "name": "No" }] });
        let seen = probe_identity(&fake(list), "openai", CODEX_AUTH).await;
        assert_eq!(seen["organizationLabel"], "Team");
        let map = json!({ "accounts": { "x": { "account": { "account_id": "acc", "structure": "personal" } } } });
        let seen = probe_identity(&fake(map), "openai", CODEX_AUTH).await;
        assert_eq!(seen["organizationLabel"], "Personal workspace");
        for accounts in [
            json!([{ "id": "other", "name": "No" }]),
            json!([{ "id": "acc", "name": "A" }, { "id": "acc", "name": "B" }]),
            json!([{ "id": "acc", "name": "A", "is_deactivated": true }]),
        ] {
            let seen =
                probe_identity(&fake(json!({ "accounts": accounts })), "openai", CODEX_AUTH).await;
            assert_eq!(seen["errorCode"], "invalid_response");
        }
        let seen = probe_identity(&fake(json!({})), "openai", r#"{"tokens":{}}"#).await;
        assert_eq!(seen["errorCode"], "authentication_required");
    }
}
