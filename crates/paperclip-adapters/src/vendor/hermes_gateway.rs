//! Hermes gateway adapter (`hermes_gateway`, Phase 3 contract
//! section 12.1 — the only cloud slice in Phase 3).
//!
//! Talks to an operator-running Hermes API server over REST+SSE:
//! `POST /v1/runs` creates a run, a concurrent SSE reader on
//! `GET /v1/runs/{id}/events` forwards text output as log events,
//! and a bounded poll loop on `GET /v1/runs/{id}` is the terminal
//! authority (terminal statuses: completed/failed/error/
//! cancelled/canceled/stopped/interrupted). Deadline or
//! cancellation best-effort `POST /v1/runs/{id}/stop` before
//! settling. The base URL is operator-configured only
//! (`apiBaseUrl`, alias `url`); there is no fixed vendor endpoint.
//!
//! Auth: `Authorization: Bearer <apiKey>` (alias `token`) when
//! configured, `Idempotency-Key: <ctx.run_id>` on create, and
//! `X-Hermes-Session-Key: <derived>` unless the strategy is
//! `none`. The apiKey, extra header values, the derived session
//! key, and every ctx secret are redacted from events, errors,
//! Meta, and tails (shared redaction hold-back on the SSE stream).
//!
//! Polling is bounded by the effective timeout (config
//! `timeoutSec`, absent-default 600s, clamped 3600s by
//! `effective_timeout`) and by `ctx.cancellation`; five
//! consecutive poll failures settle as an `Http` error. SSE has
//! no reconnect loop in Phase 3: a dropped stream only
//! records `sse = "disconnected"` in the settle Meta and polling
//! continues (documented simplification vs upstream
//! `eventReconnectMs`).
//!
//! The SSRF guard, userinfo stripping, and secret push helpers
//! below are local copies of the `lib.rs` originals because the
//! contract's `pub(crate)` lift of `guard_url` is adapters-core
//! work; this lane edits no shared files. Delete the local
//! copies once the lift lands.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt as _;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, RedactHoldback, append_tail_async,
    as_object, fmt_duration, get_secs, get_string_map, merged_config, redact_secrets, sort_secrets,
};

use super::cli_common::{
    UsageFields, get_bool, get_trimmed_string, meta_value, output_session_id, token_count,
    truncate_error, usage_value, validate_model,
};

const TYPE_ID: &str = "hermes_gateway";
/// Absent-default run timeout (upstream gateway default 600s).
const DEFAULT_TIMEOUT_SEC: f64 = 600.0;
const DEFAULT_POLL_INTERVAL_MS: u64 = 1000;
const MIN_POLL_INTERVAL_MS: u64 = 100;
const MAX_POLL_INTERVAL_MS: u64 = 30_000;
/// Consecutive poll failures that settle the run as `Http`.
const MAX_CONSECUTIVE_POLL_FAILURES: u32 = 5;
/// Bound for the best-effort stop POST and the SSE drain at settle.
const STOP_AND_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const TERMINAL_STATUSES: [&str; 7] = [
    "completed",
    "failed",
    "error",
    "cancelled",
    "canceled",
    "stopped",
    "interrupted",
];
/// Config header names the adapter owns; dropped from `headers`.
const CRITICAL_HEADERS: [&str; 5] = [
    "authorization",
    "content-type",
    "accept",
    "idempotency-key",
    "x-hermes-session-key",
];
const STRATEGIES: [&str; 4] = ["issue", "agent", "run", "none"];

/// Parsed `hermes_gateway` config (contract section 12.1).
/// `api_base_url`/`api_key` are `None` when absent or blank
/// (missing base is an execute-time `Config` error, allowed at
/// construction; missing key simply sends no `Authorization`).
#[derive(Debug, Clone, PartialEq)]
struct HermesGatewayConfig {
    api_base_url: Option<String>,
    api_key: Option<String>,
    timeout_sec: Option<f64>,
    poll_interval_ms: u64,
    session_key_strategy: String,
    instructions: Option<String>,
    payload_template: Option<Value>,
    allow_private: bool,
    allow_insecure_http: bool,
    headers: BTreeMap<String, String>,
}

/// Primary key wins; the alias is consulted only when the primary
/// is absent/null/blank. A non-string primary is a `Config` error.
fn aliased_trimmed(
    obj: &Map<String, Value>,
    primary: &str,
    alias: &str,
) -> Result<Option<String>, AdapterError> {
    match get_trimmed_string(obj, primary)? {
        Some(v) => Ok(Some(v)),
        None => get_trimmed_string(obj, alias),
    }
}

fn parse_poll_interval_ms(obj: &Map<String, Value>) -> Result<u64, AdapterError> {
    match obj.get("pollIntervalMs") {
        None | Some(Value::Null) => Ok(DEFAULT_POLL_INTERVAL_MS),
        Some(v) => {
            let secs = v.as_f64().ok_or_else(|| {
                AdapterError::Config("pollIntervalMs must be a number".to_owned())
            })?;
            // Clamp in float space first (NaN becomes 0 via `as`, then
            // the integer clamp lifts it to the minimum).
            let ms = secs.clamp(MIN_POLL_INTERVAL_MS as f64, MAX_POLL_INTERVAL_MS as f64) as u64;
            Ok(ms.clamp(MIN_POLL_INTERVAL_MS, MAX_POLL_INTERVAL_MS))
        }
    }
}

fn parse_session_key_strategy(obj: &Map<String, Value>) -> Result<String, AdapterError> {
    match obj.get("sessionKeyStrategy") {
        None | Some(Value::Null) => Ok("issue".to_owned()),
        Some(Value::String(s)) => {
            let normalized = s.trim().to_ascii_lowercase();
            if STRATEGIES.contains(&normalized.as_str()) {
                Ok(normalized)
            } else {
                Err(AdapterError::Config(
                    "sessionKeyStrategy must be one of issue, agent, run, none".to_owned(),
                ))
            }
        }
        Some(_) => Err(AdapterError::Config(
            "sessionKeyStrategy must be a string".to_owned(),
        )),
    }
}

fn parse_allow_insecure_http(obj: &Map<String, Value>) -> Result<bool, AdapterError> {
    // Rust key wins when present; the upstream escape-hatch name is
    // accepted as a fallback alias.
    match obj.get("allowInsecureHttp") {
        Some(v) if !v.is_null() => get_bool(obj, "allowInsecureHttp", false),
        _ => get_bool(obj, "dangerouslyAllowInsecureRemoteHttp", false),
    }
}

impl HermesGatewayConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "hermes_gateway")?;
        let payload_template = match obj.get("payloadTemplate") {
            None | Some(Value::Null) => None,
            Some(v @ Value::Object(_)) => Some(v.clone()),
            Some(_) => {
                return Err(AdapterError::Config(
                    "payloadTemplate must be an object".to_owned(),
                ));
            }
        };
        let raw_headers = get_string_map(&obj, "headers")?;
        let headers = raw_headers
            .into_iter()
            .filter(|(k, _)| !CRITICAL_HEADERS.contains(&k.to_ascii_lowercase().as_str()))
            .collect();
        Ok(Self {
            api_base_url: aliased_trimmed(&obj, "apiBaseUrl", "url")?,
            api_key: aliased_trimmed(&obj, "apiKey", "token")?,
            timeout_sec: get_secs(&obj, "timeoutSec"),
            poll_interval_ms: parse_poll_interval_ms(&obj)?,
            session_key_strategy: parse_session_key_strategy(&obj)?,
            instructions: get_trimmed_string(&obj, "instructions")?,
            payload_template,
            allow_private: get_bool(&obj, "allowPrivate", false)?,
            allow_insecure_http: parse_allow_insecure_http(&obj)?,
            headers,
        })
    }
}

// ---------------------------------------------------------------------------
// URL construction (upstream normalizeBaseUrl/apiUrl, contract 12.1)
// ---------------------------------------------------------------------------

/// Loopback host per upstream `isLoopbackHostname`: `localhost`,
/// `::1` (either spelling), or any `127.0.0.0/8` address.
fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if bare == "localhost" || bare == "::1" || bare == "0:0:0:0:0:0:0:1" {
        return true;
    }
    matches!(bare.parse::<IpAddr>(), Ok(ip) if ip.is_loopback())
}

/// Plain-http gate: `http` is allowed only for loopback hosts or
/// when `allowInsecureHttp` is set (independent of the SSRF guard).
fn check_plain_http(url: &reqwest::Url, allow_insecure_http: bool) -> Result<(), AdapterError> {
    if url.scheme() == "http"
        && !allow_insecure_http
        && !url.host_str().is_some_and(is_loopback_host)
    {
        return Err(AdapterError::Config(format!(
            "hermes gateway apiBaseUrl uses remote plain HTTP for {:?}; use HTTPS or set allowInsecureHttp",
            url.host_str().unwrap_or("")
        )));
    }
    Ok(())
}

/// Normalize exactly as upstream `normalizeBaseUrl` (execute.ts:197):
/// strip query/fragment, strip trailing `/` from the path, and map
/// the dashboard root (`:9119` with path `""`, `/`, or `/chat`) to
/// `/api`.
fn normalize_base_url(raw: &str) -> Result<reqwest::Url, AdapterError> {
    let mut url = reqwest::Url::parse(raw).map_err(|e| {
        AdapterError::Config(format!("invalid url {:?}: {e}", strip_userinfo_str(raw)))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AdapterError::Config(format!(
            "unsupported url scheme {:?}; expected http or https",
            url.scheme()
        )));
    }
    if url.host_str().is_none() {
        return Err(AdapterError::Config(
            "hermes gateway adapter requires a URL with a host".to_owned(),
        ));
    }
    url.set_query(None);
    url.set_fragment(None);
    let trimmed = url.path().trim_end_matches('/').to_owned();
    if url.port() == Some(9119) && (trimmed.is_empty() || trimmed == "/chat") {
        url.set_path("/api");
    } else {
        url.set_path(&trimmed);
    }
    Ok(url)
}

/// `apiUrl(base, p)` (upstream execute.ts:218): trimmed base + path.
fn api_url_string(base: &reqwest::Url, path: &str) -> String {
    format!("{}{}", base.to_string().trim_end_matches('/'), path)
}

fn parse_api_url(base: &reqwest::Url, path: &str) -> Result<reqwest::Url, AdapterError> {
    let full = api_url_string(base, path);
    reqwest::Url::parse(&full).map_err(|e| {
        AdapterError::Http(format!(
            "invalid gateway url {:?}: {e}",
            strip_userinfo_str(&full)
        ))
    })
}

/// Local copies of the `lib.rs` userinfo helpers (see module docs).
fn url_without_userinfo(url: &reqwest::Url) -> reqwest::Url {
    let mut stripped = url.clone();
    let _ = stripped.set_username("");
    let _ = stripped.set_password(None);
    stripped
}

fn strip_userinfo_str(raw: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(raw) {
        return url_without_userinfo(&url).to_string();
    }
    if let Some(scheme_end) = raw.find("://") {
        let authority_start = scheme_end + 3;
        let authority_end = raw[authority_start..]
            .find(['/', '?', '#'])
            .map(|i| authority_start + i)
            .unwrap_or(raw.len());
        if let Some(at) = raw[authority_start..authority_end].rfind('@') {
            let mut out = String::with_capacity(raw.len());
            out.push_str(&raw[..authority_start]);
            out.push_str(&raw[authority_start + at + 1..]);
            return out;
        }
    }
    raw.to_owned()
}

fn push_secret(out: &mut Vec<String>, value: &str) {
    if value.len() >= 4 {
        out.push(value.to_owned());
    }
}

// ---------------------------------------------------------------------------
// SSRF guard (local copy of lib.rs guard_url/ip_is_blocked; see module docs)
// ---------------------------------------------------------------------------

fn ipv4_is_blocked(v4: Ipv4Addr) -> bool {
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_broadcast()
        || v4.is_documentation()
}

fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_blocked(v4),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || (v6.segments()[0] == 0x2001 && v6.segments()[1] == 0x0db8)
                // IPv4-mapped IPv6 (::ffff:a.b.c.d) reaches the embedded
                // IPv4 target, so it inherits the IPv4 verdict.
                || v6.to_ipv4_mapped().is_some_and(ipv4_is_blocked)
        }
    }
}

/// Cloud metadata addresses, in plain IPv4 or IPv4-mapped IPv6 form.
fn is_cloud_metadata(ip: IpAddr) -> bool {
    let v4 = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4,
            None => return false,
        },
    };
    v4 == Ipv4Addr::new(169, 254, 254, 254) || v4 == Ipv4Addr::new(169, 254, 169, 254)
}

/// Same contract as `lib.rs` `guard_url`: refuse cloud metadata
/// unconditionally, refuse blocked addresses unless `allow_private`,
/// and pin the first vetted address for domain hosts.
async fn guard_url(
    url: &reqwest::Url,
    allow_private: bool,
) -> Result<Option<(String, std::net::SocketAddr)>, AdapterError> {
    let host = url
        .host_str()
        .ok_or_else(|| AdapterError::Config("http adapter requires a URL with a host".into()))?;
    // IPv6 literals keep their brackets in `host_str` (e.g.
    // "[::ffff:a9fe:a9fe]"), so strip them before parsing as an IP.
    let bare_host = host.trim_matches(['[', ']']);
    if let Ok(ip) = bare_host.parse::<IpAddr>()
        && is_cloud_metadata(ip)
    {
        return Err(AdapterError::SsrfBlocked(format!(
            "host {host} ({ip}) is a cloud metadata address; refused unconditionally"
        )));
    }
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        if !allow_private && ip_is_blocked(ip) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} ({ip}) is a private/loopback/link-local address; set allowPrivate to permit"
            )));
        }
        return Ok(None);
    }
    if !allow_private && host.eq_ignore_ascii_case("localhost") {
        return Err(AdapterError::SsrfBlocked(
            "host localhost resolves to a loopback address; set allowPrivate to permit".into(),
        ));
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| AdapterError::Http(format!("failed to resolve host {host}: {e}")))?
        .collect();
    for addr in &resolved {
        if is_cloud_metadata(addr.ip()) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} resolves to cloud metadata address {}; refused unconditionally",
                addr.ip()
            )));
        }
        if !allow_private && ip_is_blocked(addr.ip()) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} resolves to blocked address {}; set allowPrivate to permit",
                addr.ip()
            )));
        }
    }
    match resolved.first() {
        Some(addr) => Ok(Some((host.to_owned(), *addr))),
        None => Err(AdapterError::Http(format!(
            "failed to resolve host {host}: no addresses"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Session key, create body, headers, secrets
// ---------------------------------------------------------------------------

/// Derived session key (upstream `resolveSessionKey`, execute.ts:227,
/// adapted: Rust ctx has no issue id, so `issue` derives the `run:`
/// segment exactly like `run` — contract section 12.1).
fn derive_session_key(strategy: &str, ctx: &ExecCtx) -> Option<String> {
    let company = ctx.company_id;
    let agent = ctx.agent_id;
    match strategy {
        "none" => None,
        "agent" => Some(format!("paperclip:company:{company}:agent:{agent}")),
        _ => Some(format!(
            "paperclip:company:{company}:agent:{agent}:run:{}",
            ctx.run_id
        )),
    }
}

/// Create body: `payloadTemplate` clone with adapter-owned fields
/// overwriting (`input` always; `session_id` unless strategy is
/// `none`; `instructions` when configured).
fn build_create_body(cfg: &HermesGatewayConfig, prompt: &str, session_key: Option<&str>) -> Value {
    let mut obj = match &cfg.payload_template {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    obj.insert("input".to_owned(), json!(prompt));
    if let Some(key) = session_key {
        obj.insert("session_id".to_owned(), json!(key));
    }
    if let Some(instructions) = &cfg.instructions {
        obj.insert("instructions".to_owned(), json!(instructions));
    }
    Value::Object(obj)
}

/// Apply extra (non-critical) headers, then adapter-owned ones:
/// `Authorization` when a key is configured, `Accept`,
/// `Idempotency-Key` when `idempotency_key` is `Some` (create
/// only), and `X-Hermes-Session-Key` unless strategy `none`.
fn apply_headers(
    mut request: reqwest::RequestBuilder,
    cfg: &HermesGatewayConfig,
    accept: &str,
    idempotency_key: Option<&str>,
    session_key: Option<&str>,
) -> reqwest::RequestBuilder {
    for (k, v) in &cfg.headers {
        request = request.header(k, v);
    }
    if let Some(api_key) = cfg.api_key.as_deref().filter(|s| !s.is_empty()) {
        request = request.header("Authorization", format!("Bearer {api_key}"));
    }
    request = request.header("Accept", accept);
    if let Some(key) = idempotency_key {
        request = request.header("Idempotency-Key", key);
    }
    if let Some(key) = session_key {
        request = request.header("X-Hermes-Session-Key", key);
    }
    request
}

/// Redaction secret set: ctx secrets (env + secret-ish config
/// values) plus the resolved apiKey, every extra header value, the
/// derived session key, and any URL userinfo password.
fn collect_secrets(
    ctx: &ExecCtx,
    cfg: &HermesGatewayConfig,
    base_url: &reqwest::Url,
    session_key: Option<&str>,
) -> Vec<String> {
    let mut secrets = ctx.secret_values();
    if let Some(api_key) = cfg.api_key.as_deref() {
        push_secret(&mut secrets, api_key);
    }
    for v in cfg.headers.values() {
        push_secret(&mut secrets, v);
    }
    if let Some(key) = session_key {
        push_secret(&mut secrets, key);
    }
    if let Some(password) = base_url.password() {
        push_secret(&mut secrets, password);
    }
    sort_secrets(&mut secrets);
    secrets
}

// ---------------------------------------------------------------------------
// Terminal-payload extraction (upstream execute.ts:484-751, pinned here)
// ---------------------------------------------------------------------------

fn non_empty_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        _ => None,
    }
}

/// Create-response run id (upstream `extractRunId` :484):
/// `run_id`, then `runId`, then `id`; trimmed non-empty only.
fn extract_run_id(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    ["run_id", "runId", "id"]
        .iter()
        .find_map(|k| non_empty_str(obj, k).map(str::to_owned))
}

/// Poll status (upstream `extractStatus` :547): `status` string,
/// trimmed and lowercased.
fn extract_status(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    non_empty_str(obj, "status").map(|s| s.to_ascii_lowercase())
}

fn is_terminal_status(status: &str) -> bool {
    TERMINAL_STATUSES.contains(&status)
}

/// First positive token count among fallback keys in one object.
/// Zero, negative, fractional, and non-number values are absent
/// (upstream `parseUsage` treats `<= 0` as no usage).
fn tok_first_positive(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(token_count))
        .filter(|v| *v > 0)
}

/// Cost (upstream `parseCostUsd` :725): `cost_usd`/`costUsd` at the
/// top level, then under `usage`; number or numeric string, finite
/// and non-negative.
fn extract_cost_usd(payload: &Value) -> Option<f64> {
    let obj = payload.as_object()?;
    let usage = obj.get("usage").and_then(Value::as_object);
    let candidates = [
        obj.get("cost_usd"),
        obj.get("costUsd"),
        usage.and_then(|u| u.get("cost_usd")),
        usage.and_then(|u| u.get("costUsd")),
    ];
    for candidate in candidates.into_iter().flatten() {
        let parsed = match candidate {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        };
        if let Some(cost) = parsed.filter(|c| c.is_finite() && *c >= 0.0) {
            return Some(cost);
        }
    }
    None
}

/// Terminal model (upstream `extractModel` :737): top-level `model`,
/// then `usage.model`; only charset-valid values survive.
fn extract_model(payload: &Value) -> Option<String> {
    let obj = payload.as_object()?;
    let raw = non_empty_str(obj, "model").or_else(|| {
        obj.get("usage")
            .and_then(Value::as_object)
            .and_then(|u| non_empty_str(u, "model"))
    })?;
    validate_model(raw).ok().map(|()| raw.to_owned())
}

/// Terminal session id (upstream `extractSessionId` :732):
/// `session_id`, then `sessionId`, then `data.session_id`;
/// validated via [`output_session_id`] (invalid ids are dropped).
fn extract_terminal_session_id(payload: &Value) -> Option<String> {
    let obj = payload.as_object()?;
    let raw = non_empty_str(obj, "session_id")
        .or_else(|| non_empty_str(obj, "sessionId"))
        .or_else(|| {
            obj.get("data")
                .and_then(Value::as_object)
                .and_then(|d| non_empty_str(d, "session_id"))
        })?;
    output_session_id(raw)
}

/// Usage from the terminal payload (upstream `parseUsage` :710):
/// source is the `usage` object when present, else the payload
/// itself; input keys `input_tokens`/`inputTokens`/`input`, output
/// `output_tokens`/`outputTokens`/`output`, cached
/// `cached_input_tokens`/`cachedInputTokens`. Returns `None` when
/// no token or cost field is present.
fn extract_usage(payload: &Value, model: Option<String>, complete: bool) -> Option<UsageFields> {
    let obj = payload.as_object()?;
    let source = obj.get("usage").and_then(Value::as_object).unwrap_or(obj);
    let input = tok_first_positive(source, &["input_tokens", "inputTokens", "input"]);
    let output = tok_first_positive(source, &["output_tokens", "outputTokens", "output"]);
    let cached = tok_first_positive(source, &["cached_input_tokens", "cachedInputTokens"]);
    let cost = extract_cost_usd(payload);
    if input.is_none() && output.is_none() && cached.is_none() && cost.is_none() {
        return None;
    }
    Some(UsageFields {
        provider: "hermes".to_owned(),
        model,
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        reasoning_tokens: None,
        cost_usd: cost,
        complete,
    })
}

/// Direct output text (upstream `extractOutput` :552): `output`,
/// `result`, `text`, `summary`, `message`, recursing into `data`
/// then `payload` objects.
fn extract_output(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    for key in ["output", "result", "text", "summary", "message"] {
        if let Some(s) = non_empty_str(obj, key) {
            return Some(s.to_owned());
        }
    }
    for key in ["data", "payload"] {
        if let Some(nested) = obj.get(key)
            && let Some(s) = extract_output(nested)
        {
            return Some(s);
        }
    }
    None
}

/// Terminal error text (upstream `extractErrorMessage` :742,
/// contract 12.1): `error` string, nested `error.message`/
/// `error.detail`, `message`, `detail`, then direct output.
fn extract_error_message(payload: &Value) -> Option<String> {
    let obj = payload.as_object()?;
    if let Some(s) = non_empty_str(obj, "error") {
        return Some(s.to_owned());
    }
    if let Some(err_obj) = obj.get("error").and_then(Value::as_object) {
        for key in ["message", "detail"] {
            if let Some(s) = non_empty_str(err_obj, key) {
                return Some(s.to_owned());
            }
        }
    }
    for key in ["message", "detail"] {
        if let Some(s) = non_empty_str(obj, key) {
            return Some(s.to_owned());
        }
    }
    extract_output(payload)
}

// ---------------------------------------------------------------------------
// SSE stream parsing (upstream parseSseFramesForTest, execute.ts:502)
// ---------------------------------------------------------------------------

/// Drain complete `\n\n`-terminated frames from `buffer`, returning
/// each frame's joined `data:` payload. CRLF is normalized first;
/// comment (`:`) lines and non-data fields are ignored. The partial
/// tail stays in `buffer`.
fn extract_sse_frames(buffer: &mut String) -> Vec<String> {
    *buffer = buffer.replace("\r\n", "\n");
    let mut datas = Vec::new();
    while let Some(idx) = buffer.find("\n\n") {
        let frame: String = buffer.drain(..idx + 2).collect();
        let mut data_lines: Vec<String> = Vec::new();
        for line in frame.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_owned());
            }
        }
        if !data_lines.is_empty() {
            datas.push(data_lines.join("\n"));
        }
    }
    datas
}

/// Log text for one SSE `data:` payload (contract 12.1): JSON
/// objects contribute the first non-empty string among
/// `text`/`message`/`data` (plus upstream `delta`/`text_delta`);
/// JSON without such a field is silent; non-JSON data is emitted
/// verbatim. Redaction happens in the reader's hold-back.
fn sse_data_text(data: &str) -> Option<String> {
    match serde_json::from_str::<Value>(data) {
        Ok(Value::Object(obj)) => ["text", "message", "data", "delta", "text_delta"]
            .iter()
            .find_map(|k| match obj.get(*k) {
                Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
                _ => None,
            }),
        Ok(_) => None,
        Err(_) => {
            if data.trim().is_empty() {
                None
            } else {
                Some(data.to_owned())
            }
        }
    }
}

/// Flush the reader hold-back into the tail (and, unless sending
/// has already failed, as a final `Log` event).
async fn flush_sse_holdback(
    holdback: &mut RedactHoldback,
    tail: &Arc<Mutex<String>>,
    events: &mpsc::Sender<AdapterEvent>,
    send_failed: bool,
) {
    let chunk = holdback.flush();
    if chunk.is_empty() {
        return;
    }
    append_tail_async(tail, &chunk).await;
    if !send_failed {
        let _ = events
            .send(AdapterEvent::Log {
                stream: "stdout",
                chunk,
            })
            .await;
    }
}

/// SSE reader task: GET the events stream once (no reconnect loop,
/// contract 12.1), forwarding text payloads as redacted `Log`
/// events into the shared tail. Returns `true` when the stream
/// disconnected (transport error or non-2xx) so the settle Meta
/// can record `sse = "disconnected"`; clean EOF/shutdown is
/// `false`. Shutdown flushes the hold-back before returning.
#[allow(clippy::too_many_arguments)]
async fn run_sse_reader(
    client: reqwest::Client,
    request_url: reqwest::Url,
    cfg: HermesGatewayConfig,
    session_key: Option<String>,
    events: mpsc::Sender<AdapterEvent>,
    tail: Arc<Mutex<String>>,
    secrets: Vec<String>,
    shutdown: CancellationToken,
) -> bool {
    let request = apply_headers(
        client.get(request_url),
        &cfg,
        "text/event-stream",
        None,
        session_key.as_deref(),
    );
    let response = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return false,
        res = request.send() => match res {
            Ok(resp) => resp,
            Err(_) => return true,
        },
    };
    if !response.status().is_success() {
        return true;
    }
    let mut holdback = RedactHoldback::new(secrets);
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut send_failed = false;
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                flush_sse_holdback(&mut holdback, &tail, &events, send_failed).await;
                return false;
            }
            chunk = stream.next() => {
                match chunk {
                    None => {
                        flush_sse_holdback(&mut holdback, &tail, &events, send_failed).await;
                        return false;
                    }
                    Some(Err(_)) => {
                        flush_sse_holdback(&mut holdback, &tail, &events, send_failed).await;
                        return true;
                    }
                    Some(Ok(bytes)) => {
                        buffer.push_str(&String::from_utf8_lossy(&bytes));
                        for data in extract_sse_frames(&mut buffer) {
                            let Some(text) = sse_data_text(&data) else {
                                continue;
                            };
                            let out = holdback.push(&text);
                            if out.is_empty() || send_failed {
                                if !out.is_empty() {
                                    append_tail_async(&tail, &out).await;
                                }
                                continue;
                            }
                            append_tail_async(&tail, &out).await;
                            if events
                                .send(AdapterEvent::Log {
                                    stream: "stdout",
                                    chunk: out,
                                })
                                .await
                                .is_err()
                            {
                                send_failed = true;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Stop the SSE task via its shutdown token and await it with the
/// same 2s bound as `run_child` readers; aborts on timeout.
/// Returns the reader's disconnected flag (timeout/panic count
/// as disconnected).
async fn finish_sse_reader(
    shutdown: CancellationToken,
    mut handle: tokio::task::JoinHandle<bool>,
) -> bool {
    shutdown.cancel();
    match tokio::time::timeout(STOP_AND_DRAIN_TIMEOUT, &mut handle).await {
        Ok(Ok(disconnected)) => disconnected,
        Ok(Err(_)) => true,
        Err(_) => {
            handle.abort();
            true
        }
    }
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

/// Typed adapter for an operator-running Hermes gateway
/// (`hermes_gateway`, contract section 12.1).
#[derive(Debug, Clone)]
pub struct HermesGatewayAdapter {
    config: Value,
}

impl HermesGatewayAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = HermesGatewayConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    /// Merged config + normalized base URL. Missing base is a
    /// `Config` error here (allowed at construction); the
    /// plain-http rule is enforced before any connection.
    fn resolved(&self, ctx: &ExecCtx) -> Result<(HermesGatewayConfig, reqwest::Url), AdapterError> {
        let cfg = HermesGatewayConfig::parse(&merged_config(&self.config, &ctx.config))?;
        let raw = cfg
            .api_base_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AdapterError::Config("hermes gateway adapter requires apiBaseUrl".to_owned())
            })?;
        let url = normalize_base_url(raw)?;
        check_plain_http(&url, cfg.allow_insecure_http)?;
        Ok((cfg, url))
    }
}

#[async_trait]
impl Adapter for HermesGatewayAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    /// Shape-only probe (mirror `HttpAdapter::probe`): merged-config
    /// parse, scheme, and the plain-http rule; no network contact
    /// and no SSRF guard (execute always guards).
    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let (_, base_url) = self.resolved(ctx)?;
        Ok(ProbeOk::with_details(
            "hermes gateway configured".to_owned(),
            json!({
                "url": url_without_userinfo(&base_url).to_string(),
                "adapterType": TYPE_ID,
            }),
        ))
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<crate::ExecResult, AdapterError> {
        let (cfg, base_url) = self.resolved(ctx)?;
        // SSRF guard first: a blocked target is refused before
        // Dispatched and before any connection is attempted.
        let pinned = guard_url(&base_url, cfg.allow_private).await?;
        let timeout_dur = ctx.effective_timeout(cfg.timeout_sec.or(Some(DEFAULT_TIMEOUT_SEC)));
        let deadline = timeout_dur.map(|d| tokio::time::Instant::now() + d);

        let mut client_builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some((host, vetted_addr)) = pinned {
            client_builder = client_builder.resolve(&host, vetted_addr);
        }
        if let Some(timeout) = timeout_dur {
            client_builder = client_builder.timeout(timeout);
        }
        let client = client_builder
            .build()
            .map_err(|e| AdapterError::Http(format!("failed to build http client: {e}")))?;

        let session_key = derive_session_key(&cfg.session_key_strategy, ctx);
        let secrets = collect_secrets(ctx, &cfg, &base_url, session_key.as_deref());
        let meta_command = url_without_userinfo(&base_url)
            .to_string()
            .trim_end_matches('/')
            .to_owned();

        // --- Create (one attempt) ---
        let create_url = parse_api_url(&base_url, "/v1/runs")?;
        let run_id_header = ctx.run_id.to_string();
        let create_body = build_create_body(&cfg, &ctx.prompt, session_key.as_deref());
        let create_req = apply_headers(
            client.post(create_url.clone()),
            &cfg,
            "application/json",
            Some(&run_id_header),
            session_key.as_deref(),
        )
        .json(&create_body);
        let response = tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => {
                return Ok(crate::ExecResult {
                    error: Some("cancelled".to_owned()),
                    ..crate::ExecResult::default()
                });
            }
            res = create_req.send() => res.map_err(|e| {
                AdapterError::Http(redact_secrets(
                    &format!(
                        "request to {} failed: {e}",
                        url_without_userinfo(&create_url)
                    ),
                    &secrets,
                ))
            })?,
        };
        let status = response.status();
        let status_code = status.as_u16() as i32;
        if !status.is_success() {
            let text = tokio::select! {
                biased;
                _ = ctx.cancellation.cancelled() => {
                    return Ok(crate::ExecResult {
                        error: Some("cancelled".to_owned()),
                        ..crate::ExecResult::default()
                    });
                }
                body = response.text() => body.unwrap_or_default(),
            };
            let tail = Arc::new(Mutex::new(String::new()));
            append_tail_async(&tail, &redact_secrets(&text, &secrets)).await;
            return Ok(crate::ExecResult {
                exit_code: Some(status_code),
                signal: None,
                timed_out: false,
                error: Some(format!("http status {status_code}")),
                stdout_tail: tail.lock().await.clone(),
                stderr_tail: String::new(),
            });
        }
        let _ = events.send(AdapterEvent::Dispatched).await;
        let created: Value = tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => {
                return Ok(crate::ExecResult {
                    error: Some("cancelled".to_owned()),
                    ..crate::ExecResult::default()
                });
            }
            res = response.json::<Value>() => res.map_err(|e| {
                AdapterError::Http(redact_secrets(
                    &format!("reading create response failed: {e}"),
                    &secrets,
                ))
            })?,
        };
        let Some(raw_run_id) = extract_run_id(&created) else {
            return Ok(crate::ExecResult {
                exit_code: Some(1),
                signal: None,
                timed_out: false,
                error: Some("hermes /v1/runs response did not include run_id".to_owned()),
                stdout_tail: String::new(),
                stderr_tail: String::new(),
            });
        };
        let Some(run_id) = output_session_id(&raw_run_id) else {
            return Ok(crate::ExecResult {
                exit_code: Some(1),
                signal: None,
                timed_out: false,
                error: Some("hermes /v1/runs response invalid run_id".to_owned()),
                stdout_tail: String::new(),
                stderr_tail: String::new(),
            });
        };
        let poll_url = parse_api_url(&base_url, &format!("/v1/runs/{run_id}"))?;
        let events_url = parse_api_url(&base_url, &format!("/v1/runs/{run_id}/events"))?;

        // --- Concurrent SSE reader (poll-only fallback on drop) ---
        let sse_tail = Arc::new(Mutex::new(String::new()));
        let sse_shutdown = CancellationToken::new();
        let sse_handle = tokio::spawn(run_sse_reader(
            client.clone(),
            events_url,
            cfg.clone(),
            session_key.clone(),
            events.clone(),
            Arc::clone(&sse_tail),
            secrets.clone(),
            sse_shutdown.clone(),
        ));

        // --- Poll loop: terminal authority, bounded by deadline ---
        enum PollSettle {
            Terminal { status: String, payload: Value },
            TimedOut,
            Cancelled,
            PollFailed(String),
        }
        let poll_interval = Duration::from_millis(cfg.poll_interval_ms);
        let mut failures: u32 = 0;
        let settle: PollSettle = loop {
            let deadline_sleep = async move {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => futures::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                _ = ctx.cancellation.cancelled() => break PollSettle::Cancelled,
                _ = deadline_sleep => break PollSettle::TimedOut,
                _ = tokio::time::sleep(poll_interval) => {}
            }
            let poll_req = apply_headers(
                client.get(poll_url.clone()),
                &cfg,
                "application/json",
                None,
                session_key.as_deref(),
            );
            let poll_res = tokio::select! {
                biased;
                _ = ctx.cancellation.cancelled() => break PollSettle::Cancelled,
                res = poll_req.send() => res,
            };
            match poll_res {
                Err(e) => {
                    failures += 1;
                    if failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                        break PollSettle::PollFailed(format!(
                            "hermes poll failed after {MAX_CONSECUTIVE_POLL_FAILURES} consecutive failures: {e}"
                        ));
                    }
                }
                Ok(resp) if !resp.status().is_success() => {
                    failures += 1;
                    if failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                        break PollSettle::PollFailed(format!(
                            "hermes poll failed after {MAX_CONSECUTIVE_POLL_FAILURES} consecutive failures: http status {}",
                            resp.status()
                        ));
                    }
                }
                Ok(resp) => {
                    let body = tokio::select! {
                        biased;
                        _ = ctx.cancellation.cancelled() => break PollSettle::Cancelled,
                        res = resp.text() => res,
                    };
                    match body {
                        Err(e) => {
                            failures += 1;
                            if failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                                break PollSettle::PollFailed(format!(
                                    "hermes poll failed after {MAX_CONSECUTIVE_POLL_FAILURES} consecutive failures: {e}"
                                ));
                            }
                        }
                        Ok(text) => {
                            failures = 0;
                            let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                            if let Some(status) = extract_status(&payload)
                                && is_terminal_status(&status)
                            {
                                break PollSettle::Terminal { status, payload };
                            }
                        }
                    }
                }
            }
        };

        // --- Settle (Meta first, then Usage) ---
        let settle_timed_out = matches!(settle, PollSettle::TimedOut);
        match settle {
            PollSettle::Terminal { status, payload } => {
                let disconnected = finish_sse_reader(sse_shutdown, sse_handle).await;
                let model = extract_model(&payload);
                let complete = status == "completed";
                let usage = extract_usage(&payload, model.clone(), complete);
                let session_id = extract_terminal_session_id(&payload);
                let mut extras = vec![
                    ("hermesRunId".to_owned(), json!(run_id)),
                    ("strategy".to_owned(), json!(cfg.session_key_strategy)),
                ];
                if disconnected {
                    extras.push(("sse".to_owned(), json!("disconnected")));
                }
                let _ = events
                    .send(AdapterEvent::Meta(meta_value(
                        TYPE_ID,
                        &meta_command,
                        &ctx.cwd,
                        session_id.as_deref(),
                        model.as_deref(),
                        &extras,
                    )))
                    .await;
                if let Some(usage) = &usage {
                    let _ = events.send(AdapterEvent::Usage(usage_value(usage))).await;
                }
                let (exit_code, error) = if complete {
                    (Some(0), None)
                } else {
                    let text = extract_error_message(&payload)
                        .unwrap_or_else(|| format!("hermes run {status}"));
                    (
                        Some(1),
                        Some(truncate_error(&redact_secrets(&text, &secrets))),
                    )
                };
                Ok(crate::ExecResult {
                    exit_code,
                    signal: None,
                    timed_out: false,
                    error,
                    stdout_tail: redact_secrets(&sse_tail.lock().await.clone(), &secrets),
                    stderr_tail: String::new(),
                })
            }
            PollSettle::TimedOut | PollSettle::Cancelled => {
                let timed_out = settle_timed_out;
                best_effort_stop(&client, &base_url, &cfg, session_key.as_deref(), &run_id).await;
                let disconnected = finish_sse_reader(sse_shutdown, sse_handle).await;
                let mut extras = vec![
                    ("hermesRunId".to_owned(), json!(run_id)),
                    ("strategy".to_owned(), json!(cfg.session_key_strategy)),
                ];
                if disconnected {
                    extras.push(("sse".to_owned(), json!("disconnected")));
                }
                let _ = events
                    .send(AdapterEvent::Meta(meta_value(
                        TYPE_ID,
                        &meta_command,
                        &ctx.cwd,
                        None,
                        None,
                        &extras,
                    )))
                    .await;
                Ok(crate::ExecResult {
                    exit_code: None,
                    signal: None,
                    timed_out,
                    error: Some(if timed_out {
                        format!("timed out after {}", fmt_duration(timeout_dur))
                    } else {
                        "cancelled".to_owned()
                    }),
                    stdout_tail: redact_secrets(&sse_tail.lock().await.clone(), &secrets),
                    stderr_tail: String::new(),
                })
            }
            PollSettle::PollFailed(message) => {
                let _ = finish_sse_reader(sse_shutdown, sse_handle).await;
                Err(AdapterError::Http(redact_secrets(&message, &secrets)))
            }
        }
    }
}

/// Best-effort stop POST on deadline/cancellation: failures are
/// ignored and the request is raced against a short timeout so
/// settling cannot hang.
async fn best_effort_stop(
    client: &reqwest::Client,
    base_url: &reqwest::Url,
    cfg: &HermesGatewayConfig,
    session_key: Option<&str>,
    run_id: &str,
) {
    let Ok(url) = parse_api_url(base_url, &format!("/v1/runs/{run_id}/stop")) else {
        return;
    };
    let request = apply_headers(client.post(url), cfg, "application/json", None, session_key);
    let _ = tokio::time::timeout(STOP_AND_DRAIN_TIMEOUT, request.send()).await;
}

// ---------------------------------------------------------------------------
// Tests (pure logic; stub-HTTP execute scenarios live in the
// integration lane's tests/hermes_gateway.rs)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use uuid::Uuid;

    fn ctx_with(strategy: &str) -> ExecCtx {
        let mut ctx = ExecCtx::new(
            Uuid::nil(),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            json!({ "sessionKeyStrategy": strategy }),
            PathBuf::from("/tmp"),
        );
        ctx.run_id = Uuid::from_u128(1);
        ctx
    }

    #[test]
    fn normalize_table_dashboard_and_api_bases() {
        let cases: [(&str, &str); 7] = [
            ("http://127.0.0.1:9119", "http://127.0.0.1:9119/api/v1/runs"),
            (
                "http://127.0.0.1:9119/",
                "http://127.0.0.1:9119/api/v1/runs",
            ),
            (
                "http://127.0.0.1:9119/chat",
                "http://127.0.0.1:9119/api/v1/runs",
            ),
            (
                "http://127.0.0.1:9119/chat/",
                "http://127.0.0.1:9119/api/v1/runs",
            ),
            (
                "http://127.0.0.1:9119/api",
                "http://127.0.0.1:9119/api/v1/runs",
            ),
            ("http://127.0.0.1:8642", "http://127.0.0.1:8642/v1/runs"),
            (
                "http://127.0.0.1:8642/api/?x=1#frag",
                "http://127.0.0.1:8642/api/v1/runs",
            ),
        ];
        for (raw, expected) in cases {
            let base = normalize_base_url(raw).unwrap();
            assert_eq!(api_url_string(&base, "/v1/runs"), expected, "raw={raw}");
        }
        assert!(normalize_base_url("ftp://127.0.0.1:8642").is_err());
        assert!(normalize_base_url("not a url").is_err());
    }

    #[test]
    fn plain_http_remote_rejected_loopback_allowed() {
        let remote = normalize_base_url("http://example.com:8642").unwrap();
        assert!(check_plain_http(&remote, false).is_err());
        assert!(check_plain_http(&remote, true).is_ok());
        for host in [
            "http://localhost:8642",
            "http://127.0.0.1:8642",
            "http://[::1]:8642",
        ] {
            let url = normalize_base_url(host).unwrap();
            assert!(check_plain_http(&url, false).is_ok(), "host={host}");
        }
        let secure = normalize_base_url("https://example.com:8642").unwrap();
        assert!(check_plain_http(&secure, false).is_ok());
        assert!(is_loopback_host("127.0.0.2"));
        assert!(!is_loopback_host("10.0.0.1"));
        assert!(!is_loopback_host("example.com"));
    }

    #[test]
    fn session_key_derivation_per_strategy() {
        let run = Uuid::from_u128(1).to_string();
        let agent = Uuid::from_u128(2).to_string();
        let company = Uuid::from_u128(3).to_string();
        assert_eq!(
            derive_session_key("issue", &ctx_with("issue")).as_deref(),
            Some(format!("paperclip:company:{company}:agent:{agent}:run:{run}").as_str())
        );
        assert_eq!(
            derive_session_key("run", &ctx_with("run")),
            derive_session_key("issue", &ctx_with("issue"))
        );
        assert_eq!(
            derive_session_key("agent", &ctx_with("agent")).as_deref(),
            Some(format!("paperclip:company:{company}:agent:{agent}").as_str())
        );
        assert_eq!(derive_session_key("none", &ctx_with("none")), None);
    }

    #[test]
    fn config_aliases_defaults_and_validation() {
        // Alias fallback + primary-wins for base URL and key.
        let cfg = HermesGatewayConfig::parse(&json!({
            "url": "http://127.0.0.1:8642", "token": "tok-1234"
        }))
        .unwrap();
        assert_eq!(cfg.api_base_url.as_deref(), Some("http://127.0.0.1:8642"));
        assert_eq!(cfg.api_key.as_deref(), Some("tok-1234"));
        let cfg = HermesGatewayConfig::parse(&json!({
            "apiBaseUrl": "http://a.example", "url": "http://b.example",
            "apiKey": "primary", "token": "alias"
        }))
        .unwrap();
        assert_eq!(cfg.api_base_url.as_deref(), Some("http://a.example"));
        assert_eq!(cfg.api_key.as_deref(), Some("primary"));
        // Defaults.
        let cfg = HermesGatewayConfig::parse(&json!({})).unwrap();
        assert_eq!(cfg.poll_interval_ms, 1000);
        assert_eq!(cfg.session_key_strategy, "issue");
        assert!(!cfg.allow_private && !cfg.allow_insecure_http);
        // Poll clamp + type errors.
        let cfg = HermesGatewayConfig::parse(&json!({"pollIntervalMs": 50})).unwrap();
        assert_eq!(cfg.poll_interval_ms, 100);
        let cfg = HermesGatewayConfig::parse(&json!({"pollIntervalMs": 99999})).unwrap();
        assert_eq!(cfg.poll_interval_ms, 30000);
        assert!(HermesGatewayConfig::parse(&json!({"pollIntervalMs": "1000"})).is_err());
        // Strategy validation.
        assert!(HermesGatewayConfig::parse(&json!({"sessionKeyStrategy": "bogus"})).is_err());
        assert!(HermesGatewayConfig::parse(&json!({"sessionKeyStrategy": 3})).is_err());
        let cfg = HermesGatewayConfig::parse(&json!({"sessionKeyStrategy": " Agent "})).unwrap();
        assert_eq!(cfg.session_key_strategy, "agent");
        // payloadTemplate must be an object; allowPrivate a bool.
        assert!(HermesGatewayConfig::parse(&json!({"payloadTemplate": "x"})).is_err());
        assert!(HermesGatewayConfig::parse(&json!({"allowPrivate": "yes"})).is_err());
        // Critical headers dropped (case-insensitive), others kept.
        let cfg = HermesGatewayConfig::parse(&json!({
            "headers": {"Authorization": "x", "accept": "y", "X-Custom": "z"}
        }))
        .unwrap();
        assert_eq!(cfg.headers.len(), 1);
        assert_eq!(cfg.headers.get("X-Custom").map(String::as_str), Some("z"));
        // Missing base parses at construction, fails at resolved().
        let adapter = HermesGatewayAdapter::new(json!({})).unwrap();
        assert!(adapter.resolved(&ctx_with("issue")).is_err());
    }

    #[test]
    fn create_body_adapter_fields_overwrite_template() {
        let cfg = HermesGatewayConfig::parse(&json!({
            "payloadTemplate": {"input": "template", "session_id": "tpl", "extra": 1},
            "instructions": "be careful"
        }))
        .unwrap();
        let body = build_create_body(&cfg, "the prompt", Some("derived"));
        assert_eq!(body["input"], json!("the prompt"));
        assert_eq!(body["session_id"], json!("derived"));
        assert_eq!(body["instructions"], json!("be careful"));
        assert_eq!(body["extra"], json!(1));
        // Strategy none: no adapter session_id; template value survives.
        let body = build_create_body(&cfg, "p", None);
        assert_eq!(body["session_id"], json!("tpl"));
    }

    #[test]
    fn extraction_chains_run_id_status_usage_cost() {
        assert_eq!(
            extract_run_id(&json!({"id": "abc"})).as_deref(),
            Some("abc")
        );
        assert_eq!(
            extract_run_id(&json!({"runId": "r2", "id": "r3"})).as_deref(),
            Some("r2")
        );
        assert_eq!(extract_run_id(&json!({"run_id": "  "})), None);
        assert_eq!(
            extract_status(&json!({"status": " Completed "})).as_deref(),
            Some("completed")
        );
        // Nested usage source wins; camelCase fallbacks; string cost.
        let payload = json!({
            "status": "completed", "model": "hermes-1",
            "usage": {"inputTokens": 10, "output": 5, "cachedInputTokens": 2, "costUsd": "0.25"}
        });
        let usage = extract_usage(&payload, extract_model(&payload), true).unwrap();
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
        assert_eq!(usage.cached_input_tokens, Some(2));
        assert_eq!(usage.cost_usd, Some(0.25));
        assert_eq!(usage.provider, "hermes");
        assert_eq!(usage.model.as_deref(), Some("hermes-1"));
        assert!(usage.complete);
        // Top-level source when usage absent; cost at top level.
        let payload = json!({"input_tokens": 7, "cost_usd": 1.5});
        let usage = extract_usage(&payload, None, false).unwrap();
        assert_eq!(usage.input_tokens, Some(7));
        assert_eq!(usage.cost_usd, Some(1.5));
        // Zero/fractional/negative tokens and no cost => no Usage.
        let payload =
            json!({"usage": {"input_tokens": 0, "output_tokens": -3, "cached_input_tokens": 1.5}});
        assert!(extract_usage(&payload, None, true).is_none());
        // Invalid model charset dropped.
        assert_eq!(extract_model(&json!({"model": "bad model!"})), None);
        assert_eq!(
            extract_model(&json!({"usage": {"model": "ok-1"}})).as_deref(),
            Some("ok-1")
        );
        // Terminal session id validation.
        assert_eq!(
            extract_terminal_session_id(&json!({"sessionId": "sess-1"})).as_deref(),
            Some("sess-1")
        );
        assert_eq!(
            extract_terminal_session_id(&json!({"session_id": "bad id!"})),
            None
        );
    }

    #[test]
    fn terminal_error_text_chain() {
        assert_eq!(
            extract_error_message(&json!({"error": "boom"})).as_deref(),
            Some("boom")
        );
        assert_eq!(
            extract_error_message(&json!({"error": {"message": "nested"}})).as_deref(),
            Some("nested")
        );
        assert_eq!(
            extract_error_message(&json!({"message": "m"})).as_deref(),
            Some("m")
        );
        assert_eq!(
            extract_error_message(&json!({"data": {"output": "o"}})).as_deref(),
            Some("o")
        );
        assert_eq!(extract_error_message(&json!({"status": "failed"})), None);
    }

    #[test]
    fn sse_frames_and_data_text() {
        let mut buffer = String::from(
            "event: message\ndata: {\"text\":\"hi\"}\n\ndata: plain\n\ndata: {\"x\":1",
        );
        let frames = extract_sse_frames(&mut buffer);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], "{\"text\":\"hi\"}");
        assert_eq!(frames[1], "plain");
        assert!(buffer.contains("data: {\"x\":1"));
        // CRLF normalization.
        let mut crlf = String::from("data: a\r\n\r\n");
        assert_eq!(extract_sse_frames(&mut crlf), vec!["a".to_owned()]);
        // Text extraction priority + fallbacks.
        assert_eq!(
            sse_data_text("{\"message\":\"m\",\"text\":\"t\"}").as_deref(),
            Some("t")
        );
        assert_eq!(sse_data_text("{\"data\":\"d\"}").as_deref(), Some("d"));
        assert_eq!(sse_data_text("{\"delta\":\"dl\"}").as_deref(), Some("dl"));
        assert_eq!(sse_data_text("{\"other\":1}"), None);
        assert_eq!(sse_data_text("raw text").as_deref(), Some("raw text"));
        assert_eq!(sse_data_text("123"), None);
    }

    #[tokio::test]
    async fn guard_url_refuses_ipv4_mapped_blocked_and_metadata() {
        // IPv4-mapped IPv6 inherits the embedded IPv4 verdict. Probed
        // bypass: ::ffff:169.254.169.254 had blocked=false.
        for mapped in [
            "::ffff:169.254.169.254", // cloud metadata (link-local)
            "::ffff:169.254.254.254",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.1",
            "::ffff:172.16.0.1",
            "::ffff:0.0.0.0",
        ] {
            let ip: IpAddr = mapped.parse().unwrap();
            assert!(ip_is_blocked(ip), "{mapped} must be blocked");
        }
        assert!(!ip_is_blocked("::ffff:8.8.8.8".parse().unwrap()));

        // Metadata mapped literals are refused unconditionally.
        let metadata = normalize_base_url("https://[::ffff:169.254.169.254]/").unwrap();
        for allow_private in [false, true] {
            let err = guard_url(&metadata, allow_private).await.unwrap_err();
            assert!(
                matches!(err, AdapterError::SsrfBlocked(_)),
                "allow_private={allow_private}: {err:?}"
            );
            assert!(err.to_string().contains("metadata"), "{err}");
        }
        // Other blocked mapped literals need allowPrivate=false.
        let private = normalize_base_url("https://[::ffff:10.0.0.1]/").unwrap();
        assert!(matches!(
            guard_url(&private, false).await.unwrap_err(),
            AdapterError::SsrfBlocked(_)
        ));
        assert!(guard_url(&private, true).await.is_ok());
    }
}
