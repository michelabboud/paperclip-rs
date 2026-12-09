//! Cursor cloud HTTP adapter (`cursor_cloud`, Phase 5 contract
//! section 7).
//!
//! Speaks the runner driver's HTTP wire
//! (`packages/paperclip-runner/src/drivers/cursor-cloud/cloud-client.ts`):
//! create/resume a run, stream its SSE events as log lines, then poll
//! the run until a terminal status settles the execution. This is
//! NOT the legacy `@cursor/sdk` adapter and the local `cursor` CLI
//! adapter (`vendor/cursor.rs`) is untouched.
//!
//! Operator credentials come from config `apiKey` or the
//! `CURSOR_API_KEY` ctx env fallback; the key is never echoed into
//! events, tails, or errors (every emitted string is scrubbed). The
//! base URL is SSRF-guarded: https only (http for loopback stubs),
//! no userinfo/query/fragment, path `/`, and domain hosts are
//! resolved once, vetted, and pinned at execute time. `ctx.env` is
//! never forwarded to the cloud.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, TAIL_CAP_BYTES, as_object, get_secs,
    merged_config, redact_secrets, sort_secrets,
};

use super::cli_common::{
    UsageFields, get_bool, get_trimmed_string, token_count, truncate_error, usage_value,
};

const TYPE_ID: &str = "cursor_cloud";
const DEFAULT_BASE_URL: &str = "https://api.cursor.com";

/// Wire limits from upstream `cloud-client.ts:302-307`.
const MAX_REQUEST_BYTES: usize = 2_097_152;
const MAX_RESPONSE_BYTES: usize = 4_194_304;
const MAX_SSE_FRAME_BYTES: usize = 1_048_576;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const DNS_TIMEOUT: Duration = Duration::from_secs(10);
const ERROR_EXCERPT_CHARS: usize = 512;
const INVALID_RESPONSE: &str = "cursor_cloud invalid response";

const NON_TERMINAL_STATUSES: [&str; 3] = ["CREATING", "RUNNING", "WAITING_FOR_BACKGROUND_WORK"];

// ---------------------------------------------------------------------------
// Config (contract section 7.1)
// ---------------------------------------------------------------------------

/// Parsed `cursor_cloud` config. `api_key` may be `None` here: the
/// `CURSOR_API_KEY` env fallback is resolved per-execute in
/// [`CursorCloudAdapter::resolved`], and only there is a missing key
/// a `Config` error.
#[derive(Debug, Clone, PartialEq)]
struct CursorCloudConfig {
    api_key: Option<String>,
    base_url: String,
    model: Option<String>,
    agent_id: Option<String>,
    auto_create_pr: bool,
    env: Option<Value>,
    repos: Option<Value>,
    mcp_servers: Option<Value>,
    env_vars: Option<Value>,
    timeout_sec: Option<f64>,
}

fn is_header_safe(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
}

/// A single URL path segment safe to interpolate into a request path:
/// non-empty, at most 256 chars, first char alphanumeric, then
/// alphanumerics or `.`/`_`/`-`.
fn is_id_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_matches(['[', ']']);
    if bare.eq_ignore_ascii_case("localhost") {
        return true;
    }
    matches!(bare.parse::<IpAddr>(), Ok(ip) if ip.is_loopback())
}

/// Validate a base URL exactly like upstream `cloud-client.ts:295-298`
/// and return its origin serialization (no trailing slash): https,
/// or http only for loopback hosts; no userinfo, query, or fragment;
/// path must be `/`. Error messages never echo the raw URL.
fn validate_base_url(raw: &str) -> Result<String, AdapterError> {
    let url = reqwest::Url::parse(raw)
        .map_err(|_| AdapterError::Config("cursor_cloud baseUrl is invalid".to_owned()))?;
    let scheme_ok = url.scheme() == "https"
        || (url.scheme() == "http" && url.host_str().is_some_and(is_loopback_host));
    if !scheme_ok {
        return Err(AdapterError::Config(
            "cursor_cloud baseUrl must use https (http only for loopback)".to_owned(),
        ));
    }
    if url.host_str().is_none() {
        return Err(AdapterError::Config(
            "cursor_cloud baseUrl is invalid".to_owned(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AdapterError::Config(
            "cursor_cloud baseUrl must not contain userinfo".to_owned(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(AdapterError::Config(
            "cursor_cloud baseUrl must not contain a query or fragment".to_owned(),
        ));
    }
    if url.path() != "/" {
        return Err(AdapterError::Config(
            "cursor_cloud baseUrl path must be /".to_owned(),
        ));
    }
    Ok(url.origin().ascii_serialization())
}

/// Strict `agentId`: absent/null yields `None`; a present value must
/// be a non-empty trimmed string that is a safe path segment.
fn get_agent_id(obj: &Map<String, Value>) -> Result<Option<String>, AdapterError> {
    match obj.get("agentId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || !is_id_segment(trimmed) {
                return Err(AdapterError::Config(
                    "agentId must be a non-empty string".into(),
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(AdapterError::Config("agentId must be a string".into())),
    }
}

/// Pass-through array config (`repos`, `mcpServers`): absent/null
/// yields `None`; a present value must be an array, sent verbatim.
fn get_array_passthrough(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<Value>, AdapterError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(_)) => Ok(obj.get(key).cloned()),
        Some(_) => Err(AdapterError::Config(format!("{key} must be an array"))),
    }
}

impl CursorCloudConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "cursor_cloud")?;
        let api_key = get_trimmed_string(&obj, "apiKey")?;
        if let Some(key) = &api_key
            && !is_header_safe(key)
        {
            return Err(AdapterError::Config("apiKey is invalid".into()));
        }
        let base_raw =
            get_trimmed_string(&obj, "baseUrl")?.unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        let base_url = validate_base_url(&base_raw)?;
        let env = match obj.get("env") {
            None | Some(Value::Null) => None,
            Some(Value::Object(_)) => obj.get("env").cloned(),
            Some(_) => {
                return Err(AdapterError::Config("env must be an object".into()));
            }
        };
        let env_vars = match obj.get("envVars") {
            None | Some(Value::Null) => None,
            Some(Value::Object(map)) => {
                if map.values().any(|v| !v.is_string()) {
                    return Err(AdapterError::Config(
                        "envVars values must be strings".into(),
                    ));
                }
                obj.get("envVars").cloned()
            }
            Some(_) => {
                return Err(AdapterError::Config("envVars must be an object".into()));
            }
        };
        Ok(Self {
            api_key,
            base_url,
            model: get_trimmed_string(&obj, "model")?,
            agent_id: get_agent_id(&obj)?,
            auto_create_pr: get_bool(&obj, "autoCreatePR", false)?,
            env,
            repos: get_array_passthrough(&obj, "repos")?,
            mcp_servers: get_array_passthrough(&obj, "mcpServers")?,
            env_vars,
            timeout_sec: get_secs(&obj, "timeoutSec"),
        })
    }
}

// ---------------------------------------------------------------------------
// SSRF guard (local copy; `lib.rs::guard_url` is crate-private to
// the HTTP substrate). Loopback literals (the test stub) pass
// unguarded; any other IP literal must be public; domain hosts are
// resolved once, every address vetted, and the first address pinned
// via reqwest `resolve` so the connection cannot re-resolve to a
// blocked address after the check.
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

fn ipv6_is_blocked(v6: Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return ipv4_is_blocked(mapped);
    }
    let first = v6.segments()[0];
    v6.is_loopback()
        || v6.is_unicast_link_local()
        || v6.is_multicast()
        || v6.is_unspecified()
        || (first & 0xfe00) == 0xfc00
}

fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_blocked(v4),
        IpAddr::V6(v6) => ipv6_is_blocked(v6),
    }
}

async fn guard_base_url(url: &reqwest::Url) -> Result<Option<(String, SocketAddr)>, AdapterError> {
    let host = url
        .host_str()
        .ok_or_else(|| AdapterError::Config("cursor_cloud baseUrl is invalid".to_owned()))?;
    let bare = host.trim_matches(['[', ']']);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if ip.is_loopback() {
            return Ok(None);
        }
        if ip_is_blocked(ip) {
            return Err(AdapterError::SsrfBlocked(format!(
                "cursor_cloud baseUrl host {ip} is a blocked address"
            )));
        }
        return Ok(None);
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    let lookup = tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, port)));
    let resolved: Vec<SocketAddr> = match lookup.await {
        Ok(Ok(addrs)) => addrs.collect(),
        Ok(Err(e)) => {
            return Err(AdapterError::Http(format!(
                "cursor_cloud failed to resolve host {host}: {e}"
            )));
        }
        Err(_) => {
            return Err(AdapterError::Http(format!(
                "cursor_cloud failed to resolve host {host}: timed out"
            )));
        }
    };
    for addr in &resolved {
        if ip_is_blocked(addr.ip()) {
            return Err(AdapterError::SsrfBlocked(format!(
                "cursor_cloud baseUrl host {host} resolves to blocked address {}",
                addr.ip()
            )));
        }
    }
    match resolved.first() {
        Some(addr) => Ok(Some((host.to_owned(), *addr))),
        None => Err(AdapterError::Http(format!(
            "cursor_cloud failed to resolve host {host}: no addresses"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Secrets and tails
// ---------------------------------------------------------------------------

/// Redaction set: ctx secrets plus the resolved API key and every
/// `envVars` value (>= 4 bytes, longest first via `sort_secrets`).
/// `ctx.secret_values` already collects the key when it travelled in
/// ctx config or env; pushing it again is deduped by the sort.
fn collect_secrets(ctx: &ExecCtx, cfg: &CursorCloudConfig, api_key: &str) -> Vec<String> {
    let mut secrets = ctx.secret_values();
    if api_key.len() >= 4 {
        secrets.push(api_key.to_owned());
    }
    if let Some(Value::Object(map)) = &cfg.env_vars {
        for value in map.values() {
            if let Some(s) = value.as_str()
                && s.len() >= 4
            {
                secrets.push(s.to_owned());
            }
        }
    }
    sort_secrets(&mut secrets);
    secrets
}

/// Append to a result tail, keeping only the last `TAIL_CAP_BYTES`
/// on a char boundary.
fn push_tail(tail: &mut String, chunk: &str) {
    tail.push_str(chunk);
    if tail.len() > TAIL_CAP_BYTES {
        let mut cut = tail.len() - TAIL_CAP_BYTES;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail.drain(..cut);
    }
}

fn excerpt(text: &str, secrets: &[String]) -> String {
    let redacted = redact_secrets(text, secrets);
    redacted.chars().take(ERROR_EXCERPT_CHARS).collect()
}

// ---------------------------------------------------------------------------
// HTTP client (contract section 7.2)
// ---------------------------------------------------------------------------

/// Failure of one JSON call. Raw excerpts and transport strings are
/// unscrubbed at this layer; the caller scrubs before anything is
/// emitted or returned.
enum CallError {
    Http { status: u16, body_excerpt: String },
    Transport(String),
    TooLarge,
    Invalid,
}

#[derive(Debug, Clone, PartialEq)]
struct RunInfo {
    id: String,
    status: String,
    result: Option<String>,
}

fn non_empty_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        _ => None,
    }
}

/// Parse a run object with required core fields only (`id`,
/// `status`); echoed `agentId`/`id` are checked against expectations
/// when present (upstream `parseRun`, `cloud-client.ts:211-221`).
/// Unknown fields are ignored.
fn parse_run(
    value: &Value,
    expected_agent: Option<&str>,
    expected_run: Option<&str>,
) -> Option<RunInfo> {
    let obj = value.as_object()?;
    let id = non_empty_str(obj, "id")?;
    if !is_id_segment(id) || expected_run.is_some_and(|want| want != id) {
        return None;
    }
    if let Some(agent) = non_empty_str(obj, "agentId") {
        if !is_id_segment(agent) || expected_agent.is_some_and(|want| want != agent) {
            return None;
        }
    } else if obj.contains_key("agentId") {
        return None;
    }
    let status = non_empty_str(obj, "status")?;
    let result = match obj.get("result") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };
    Some(RunInfo {
        id: id.to_owned(),
        status: status.to_owned(),
        result,
    })
}

/// Usage from a `GET /v1/agents/{id}/usage` response: `totalUsage`
/// token counts only, cost always omitted (upstream `cost: null`).
/// Any missing or non-integer count invalidates the whole payload —
/// numbers are never fabricated.
fn usage_from_value(value: &Value, model: Option<String>) -> Option<UsageFields> {
    let total = value.as_object()?.get("totalUsage")?.as_object()?;
    Some(UsageFields {
        provider: TYPE_ID.to_owned(),
        model,
        input_tokens: token_count(total.get("inputTokens")?),
        output_tokens: token_count(total.get("outputTokens")?),
        cache_read_input_tokens: token_count(total.get("cacheReadTokens")?),
        cache_creation_input_tokens: token_count(total.get("cacheWriteTokens")?),
        ..UsageFields::default()
    })
    .map(|mut fields| {
        fields.complete = true;
        fields
    })
}

struct CursorCloudClient {
    http: reqwest::Client,
    base: String,
    api_key: String,
}

impl CursorCloudClient {
    fn build(
        base_url: &reqwest::Url,
        pinned: Option<(String, SocketAddr)>,
        api_key: &str,
    ) -> Result<Self, AdapterError> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(REQUEST_TIMEOUT);
        if let Some((host, addr)) = pinned {
            builder = builder.resolve(&host, addr);
        }
        let http = builder.build().map_err(|e| {
            AdapterError::Http(format!("cursor_cloud failed to build http client: {e}"))
        })?;
        Ok(Self {
            http,
            base: base_url.origin().ascii_serialization(),
            api_key: api_key.to_owned(),
        })
    }

    fn url(&self, path: &str) -> reqwest::Url {
        // Paths use validated id segments only, so parsing cannot fail
        // in practice; fall back to the bare origin on surprise.
        reqwest::Url::parse(&format!("{}{path}", self.base))
            .unwrap_or_else(|_| reqwest::Url::parse(&self.base).expect("validated base URL"))
    }

    /// One JSON call (contract section 7.2). The request body is
    /// size-checked before sending; the response body is read under
    /// the 4 MiB cap — over-cap is `TooLarge`, never truncated
    /// success. Non-2xx (redirects included, policy `none`) carries
    /// the status plus a bounded body excerpt. Malformed JSON or
    /// invalid UTF-8 is `Invalid`.
    async fn json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
    ) -> Result<Value, CallError> {
        let mut request = match method {
            "GET" => self.http.get(self.url(path)),
            "POST" => self.http.post(self.url(path)),
            _ => return Err(CallError::Transport("unsupported method".to_owned())),
        };
        request = request
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Accept", "application/json");
        if let Some(body) = body {
            let serialized = serde_json::to_string(body).map_err(|_| CallError::Invalid)?;
            if serialized.len() > MAX_REQUEST_BYTES {
                return Err(CallError::TooLarge);
            }
            request = request
                .header("Content-Type", "application/json")
                .body(serialized);
        }
        if let Some(key) = idempotency_key {
            request = request.header("Idempotency-Key", key);
        }
        let response = request
            .send()
            .await
            .map_err(|e| CallError::Transport(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let bytes = read_bounded(response, 64 * 1024).await.unwrap_or_default();
            return Err(CallError::Http {
                status: status.as_u16(),
                body_excerpt: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        let bytes = read_bounded(response, MAX_RESPONSE_BYTES).await?;
        let text = String::from_utf8(bytes).map_err(|_| CallError::Invalid)?;
        serde_json::from_str(&text).map_err(|_| CallError::Invalid)
    }
}

/// Read a response body under a byte cap; `TooLarge` past the cap,
/// `Transport` on a stream error.
async fn read_bounded(response: reqwest::Response, cap: usize) -> Result<Vec<u8>, CallError> {
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| CallError::Transport(e.to_string()))?;
        if out.len() + chunk.len() > cap {
            return Err(CallError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// SSE streaming (contract section 7.3 step 3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamOutcome {
    Done,
    Disconnected,
    Cancelled,
    TimedOut,
}

/// Earliest SSE frame boundary (`\n\n` or `\n\r\n`) in `buffer`,
/// as `(index, separator_len)`.
fn find_frame_end(buffer: &[u8]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for (pattern, len) in [(&b"\n\n"[..], 2usize), (&b"\n\r\n"[..], 3usize)] {
        if let Some(pos) = buffer.windows(len).position(|window| window == pattern)
            && best.is_none_or(|(at, _)| pos < at)
        {
            best = Some((pos, len));
        }
    }
    best
}

/// Emit one SSE frame as a scrubbed `cursor_cloud.event` log line.
/// Returns the event name so the caller can stop on `done`.
async fn emit_sse_frame(
    frame: &[u8],
    events: &mpsc::Sender<AdapterEvent>,
    stdout_tail: &mut String,
    secrets: &[String],
) -> Option<String> {
    let text = String::from_utf8_lossy(frame);
    let mut event_name: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(value) = line.strip_prefix("event:") {
            event_name = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("data:") {
            data_lines.push(value.strip_prefix(' ').unwrap_or(value));
        }
        // `id:` lines are ignored (no reconnect/replay in this
        // slice) and `:` comments are dropped.
    }
    if event_name.is_none() && data_lines.is_empty() {
        return None;
    }
    let event = event_name.unwrap_or_else(|| "message".to_owned());
    let joined = data_lines.join("\n");
    let data: Value = serde_json::from_str(&joined).unwrap_or(Value::String(joined));
    let chunk = redact_secrets(
        &json!({
            "type": "cursor_cloud.event",
            "event": event,
            "data": data,
        })
        .to_string(),
        secrets,
    );
    push_tail(stdout_tail, &chunk);
    let _ = events
        .send(AdapterEvent::Log {
            stream: "stdout",
            chunk,
        })
        .await;
    Some(event)
}

/// Stream one run (single attempt, no reconnect) until `done`, EOF,
/// transport error, cancellation, or the execute deadline. Every
/// failure mode except cancel/timeout is `Disconnected`: the poll
/// loop's run status is authoritative (contract step 3).
struct StreamParams<'a> {
    ctx: &'a ExecCtx,
    deadline: Option<tokio::time::Instant>,
    events: &'a mpsc::Sender<AdapterEvent>,
    stdout_tail: &'a mut String,
    secrets: &'a [String],
}

async fn stream_run(
    client: &CursorCloudClient,
    agent_id: &str,
    run_id: &str,
    params: &mut StreamParams<'_>,
) -> StreamOutcome {
    let StreamParams {
        ctx,
        deadline,
        events,
        stdout_tail,
        secrets,
    } = params;
    let deadline = *deadline;
    let path = format!("/v1/agents/{agent_id}/runs/{run_id}/stream");
    let request = client
        .http
        .get(client.url(&path))
        .header("Authorization", format!("Bearer {}", client.api_key))
        .header("Accept", "text/event-stream");
    let response = tokio::select! {
        biased;
        _ = ctx.cancellation.cancelled() => return StreamOutcome::Cancelled,
        _ = sleep_until(deadline) => return StreamOutcome::TimedOut,
        res = request.send() => match res {
            Ok(resp) => resp,
            Err(_) => return StreamOutcome::Disconnected,
        },
    };
    if !response.status().is_success() {
        return StreamOutcome::Disconnected;
    }
    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => return StreamOutcome::Cancelled,
            _ = sleep_until(deadline) => return StreamOutcome::TimedOut,
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else {
            // EOF: flush a trailing unterminated frame, then let
            // polling settle the run.
            if !buffer.is_empty() {
                let leftover = std::mem::take(&mut buffer);
                emit_sse_frame(&leftover, events, stdout_tail, secrets).await;
            }
            return StreamOutcome::Disconnected;
        };
        let Ok(bytes) = chunk else {
            return StreamOutcome::Disconnected;
        };
        buffer.extend_from_slice(&bytes);
        while let Some((at, sep_len)) = find_frame_end(&buffer) {
            let frame: Vec<u8> = buffer.drain(..at + sep_len).collect();
            if let Some(event) = emit_sse_frame(&frame, events, stdout_tail, secrets).await
                && event == "done"
            {
                return StreamOutcome::Done;
            }
        }
        if buffer.len() > MAX_SSE_FRAME_BYTES {
            return StreamOutcome::Disconnected;
        }
    }
}

/// Sleep until `deadline`; pending forever when there is none.
async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => futures::future::pending::<()>().await,
    }
}

// ---------------------------------------------------------------------------
// Execute helpers
// ---------------------------------------------------------------------------

fn settle(
    exit_code: i32,
    error: Option<String>,
    timed_out: bool,
    stdout_tail: &str,
    stderr_tail: &str,
) -> crate::ExecResult {
    crate::ExecResult {
        exit_code: Some(exit_code),
        signal: None,
        timed_out,
        error,
        stdout_tail: stdout_tail.to_owned(),
        stderr_tail: stderr_tail.to_owned(),
    }
}

/// Scrubbed execution-error text for a failed call (contract step 2).
fn call_error_message(error: &CallError, secrets: &[String]) -> String {
    match error {
        CallError::Http {
            status,
            body_excerpt,
        } => {
            let detail = excerpt(body_excerpt, secrets);
            if detail.is_empty() {
                format!("cursor_cloud http status {status}")
            } else {
                format!("cursor_cloud http status {status}: {detail}")
            }
        }
        CallError::Transport(message) => {
            format!("cursor_cloud request failed: {}", excerpt(message, secrets))
        }
        CallError::TooLarge => "cursor_cloud response too large".to_owned(),
        CallError::Invalid => INVALID_RESPONSE.to_owned(),
    }
}

/// Start body for create (no `agentId`) vs resume (contract step 2).
/// `ctx.env` is never consulted: cloud egress is explicit config
/// only.
fn build_start_body(cfg: &CursorCloudConfig, prompt: &str, resume: bool) -> Value {
    let mut body = Map::new();
    body.insert("prompt".to_owned(), json!({ "text": prompt }));
    if let Some(model) = &cfg.model {
        body.insert("model".to_owned(), json!({ "id": model }));
    }
    if resume {
        body.insert("mode".to_owned(), json!("agent"));
    } else {
        if let Some(env) = &cfg.env {
            body.insert("env".to_owned(), env.clone());
        }
        if let Some(repos) = &cfg.repos {
            body.insert("repos".to_owned(), repos.clone());
        }
        if cfg.auto_create_pr {
            body.insert("autoCreatePR".to_owned(), json!(true));
        }
    }
    if let Some(mcp_servers) = &cfg.mcp_servers {
        body.insert("mcpServers".to_owned(), mcp_servers.clone());
    }
    if let Some(env_vars) = &cfg.env_vars {
        body.insert("envVars".to_owned(), env_vars.clone());
    }
    Value::Object(body)
}

/// Best-effort remote cancel on cancellation/timeout: no
/// idempotency key, failures ignored, bounded so settling cannot
/// hang (contract step 5).
async fn best_effort_cancel(client: &CursorCloudClient, agent_id: &str, run_id: &str) {
    let path = format!("/v1/agents/{agent_id}/runs/{run_id}/cancel");
    let _ = tokio::time::timeout(CANCEL_TIMEOUT, client.json("POST", &path, None, None)).await;
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

/// Typed adapter for Cursor cloud (`cursor_cloud`, contract
/// section 7).
#[derive(Debug, Clone)]
pub struct CursorCloudAdapter {
    config: Value,
}

impl CursorCloudAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = CursorCloudConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    /// Merged config with the API key resolved (`apiKey`, else
    /// `CURSOR_API_KEY` from ctx env) and the validated base URL.
    /// A missing or blank key is a `Config` error.
    fn resolved(
        &self,
        ctx: &ExecCtx,
    ) -> Result<(CursorCloudConfig, reqwest::Url, String), AdapterError> {
        let cfg = CursorCloudConfig::parse(&merged_config(&self.config, &ctx.config))?;
        let api_key = cfg
            .api_key
            .clone()
            .filter(|key| !key.is_empty())
            .or_else(|| {
                ctx.env
                    .get("CURSOR_API_KEY")
                    .map(|key| key.trim().to_owned())
                    .filter(|key| !key.is_empty())
            })
            .ok_or_else(|| {
                AdapterError::Config("cursor_cloud CURSOR_API_KEY is required".to_owned())
            })?;
        if !is_header_safe(&api_key) {
            return Err(AdapterError::Config("apiKey is invalid".into()));
        }
        let url = reqwest::Url::parse(&cfg.base_url)
            .map_err(|_| AdapterError::Config("cursor_cloud baseUrl is invalid".into()))?;
        Ok((cfg, url, api_key))
    }
}

#[async_trait]
impl Adapter for CursorCloudAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    /// Shape-only probe (contract step 6): config parses and the
    /// API key resolves. No network call, no DNS.
    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let (cfg, _, _) = self.resolved(ctx)?;
        Ok(ProbeOk::with_details(
            "cursor cloud configured".to_owned(),
            json!({
                "baseUrl": cfg.base_url,
                "adapterType": TYPE_ID,
            }),
        ))
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<crate::ExecResult, AdapterError> {
        let (cfg, base_url, api_key) = self.resolved(ctx)?;
        if ctx.prompt.trim().is_empty() {
            return Err(AdapterError::Config(
                "cursor_cloud prompt is required".to_owned(),
            ));
        }
        // SSRF guard before any connection (loopback literals pass;
        // domains are vetted and pinned).
        let pinned = guard_base_url(&base_url).await?;
        let secrets = collect_secrets(ctx, &cfg, &api_key);
        let client = CursorCloudClient::build(&base_url, pinned, &api_key)?;
        let deadline = ctx
            .effective_timeout(cfg.timeout_sec)
            .map(|duration| tokio::time::Instant::now() + duration);
        let mut stdout_tail = String::new();
        let mut stderr_tail = String::new();

        // --- Start (steps 1-2) ---
        let resume = cfg.agent_id.is_some();
        let (path, expected_agent) = match &cfg.agent_id {
            Some(agent_id) => (
                format!("/v1/agents/{agent_id}/runs"),
                Some(agent_id.clone()),
            ),
            None => ("/v1/agents".to_owned(), None),
        };
        let body = build_start_body(&cfg, &ctx.prompt, resume);
        let idempotency_key = ctx.run_id.to_string();
        let started = tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => {
                return Ok(settle(1, Some("cancelled".to_owned()), false, &stdout_tail, &stderr_tail));
            }
            _ = sleep_until(deadline) => {
                return Ok(settle(1, Some("timed out".to_owned()), true, &stdout_tail, &stderr_tail));
            }
            res = client.json("POST", &path, Some(&body), Some(&idempotency_key)) => res,
        };
        let started = match started {
            Ok(value) => value,
            Err(error) => {
                let message = truncate_error(&call_error_message(&error, &secrets));
                return Ok(settle(1, Some(message), false, &stdout_tail, &stderr_tail));
            }
        };
        let (agent_id, run) = if resume {
            let expected = expected_agent.expect("resume agent id");
            match started
                .get("run")
                .and_then(|run| parse_run(run, Some(&expected), None))
            {
                Some(run) => (expected, run),
                None => {
                    return Ok(settle(
                        1,
                        Some(INVALID_RESPONSE.to_owned()),
                        false,
                        &stdout_tail,
                        &stderr_tail,
                    ));
                }
            }
        } else {
            let agent_id = started
                .get("agent")
                .and_then(|agent| agent.as_object())
                .and_then(|obj| non_empty_str(obj, "id"))
                .filter(|id| is_id_segment(id))
                .map(str::to_owned);
            let run = agent_id.as_deref().and_then(|expected| {
                started
                    .get("run")
                    .and_then(|run| parse_run(run, Some(expected), None))
            });
            match (agent_id, run) {
                (Some(agent_id), Some(run)) => (agent_id, run),
                _ => {
                    return Ok(settle(
                        1,
                        Some(INVALID_RESPONSE.to_owned()),
                        false,
                        &stdout_tail,
                        &stderr_tail,
                    ));
                }
            }
        };
        let run_id = run.id.clone();
        let _ = events
            .send(AdapterEvent::Meta(json!({
                "adapterType": TYPE_ID,
                "agentId": agent_id,
                "runId": run_id,
            })))
            .await;
        let _ = events.send(AdapterEvent::Dispatched).await;

        // --- Stream (step 3); failure falls through to polling ---
        match stream_run(
            &client,
            &agent_id,
            &run_id,
            &mut StreamParams {
                ctx,
                deadline,
                events: &events,
                stdout_tail: &mut stdout_tail,
                secrets: &secrets,
            },
        )
        .await
        {
            StreamOutcome::Cancelled => {
                best_effort_cancel(&client, &agent_id, &run_id).await;
                return Ok(settle(
                    1,
                    Some("cancelled".to_owned()),
                    false,
                    &stdout_tail,
                    &stderr_tail,
                ));
            }
            StreamOutcome::TimedOut => {
                best_effort_cancel(&client, &agent_id, &run_id).await;
                return Ok(settle(
                    1,
                    Some("timed out".to_owned()),
                    true,
                    &stdout_tail,
                    &stderr_tail,
                ));
            }
            StreamOutcome::Done | StreamOutcome::Disconnected => {}
        }

        // --- Poll (step 4): run status is authoritative ---
        let run_path = format!("/v1/agents/{agent_id}/runs/{run_id}");
        let mut first_poll = true;
        loop {
            if !first_poll {
                tokio::select! {
                    biased;
                    _ = ctx.cancellation.cancelled() => {
                        best_effort_cancel(&client, &agent_id, &run_id).await;
                        return Ok(settle(1, Some("cancelled".to_owned()), false, &stdout_tail, &stderr_tail));
                    }
                    _ = sleep_until(deadline) => {
                        best_effort_cancel(&client, &agent_id, &run_id).await;
                        return Ok(settle(1, Some("timed out".to_owned()), true, &stdout_tail, &stderr_tail));
                    }
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
            }
            first_poll = false;
            let polled = tokio::select! {
                biased;
                _ = ctx.cancellation.cancelled() => {
                    best_effort_cancel(&client, &agent_id, &run_id).await;
                    return Ok(settle(1, Some("cancelled".to_owned()), false, &stdout_tail, &stderr_tail));
                }
                _ = sleep_until(deadline) => {
                    best_effort_cancel(&client, &agent_id, &run_id).await;
                    return Ok(settle(1, Some("timed out".to_owned()), true, &stdout_tail, &stderr_tail));
                }
                res = client.json("GET", &run_path, None, None) => res,
            };
            let current = match polled {
                Ok(value) => match parse_run(&value, Some(&agent_id), Some(&run_id)) {
                    Some(run) => run,
                    None => {
                        return Ok(settle(
                            1,
                            Some(INVALID_RESPONSE.to_owned()),
                            false,
                            &stdout_tail,
                            &stderr_tail,
                        ));
                    }
                },
                // A malformed or over-cap poll body will not heal by
                // retrying; settle. Transport/HTTP failures retry
                // until the deadline or cancellation.
                Err(CallError::Invalid) => {
                    return Ok(settle(
                        1,
                        Some(INVALID_RESPONSE.to_owned()),
                        false,
                        &stdout_tail,
                        &stderr_tail,
                    ));
                }
                Err(CallError::TooLarge) => {
                    return Ok(settle(
                        1,
                        Some("cursor_cloud response too large".to_owned()),
                        false,
                        &stdout_tail,
                        &stderr_tail,
                    ));
                }
                Err(CallError::Http { .. } | CallError::Transport(_)) => continue,
            };
            match current.status.as_str() {
                "FINISHED" => {
                    if let Some(result) = &current.result
                        && !result.is_empty()
                    {
                        let chunk = redact_secrets(result, &secrets);
                        push_tail(&mut stdout_tail, &chunk);
                        let _ = events
                            .send(AdapterEvent::Log {
                                stream: "stdout",
                                chunk,
                            })
                            .await;
                    }
                    // Best-effort usage: failure never fabricates
                    // numbers and never fails a finished run.
                    let usage_path = format!("/v1/agents/{agent_id}/usage?runId={run_id}");
                    match client.json("GET", &usage_path, None, None).await {
                        Ok(value) => match usage_from_value(&value, cfg.model.clone()) {
                            Some(usage) => {
                                let _ = events.send(AdapterEvent::Usage(usage_value(&usage))).await;
                            }
                            None => {
                                let line = "cursor_cloud usage unavailable: invalid response";
                                push_tail(&mut stderr_tail, line);
                                let _ = events
                                    .send(AdapterEvent::Log {
                                        stream: "stderr",
                                        chunk: line.to_owned(),
                                    })
                                    .await;
                            }
                        },
                        Err(error) => {
                            let detail = match &error {
                                CallError::Http { status, .. } => {
                                    format!("http status {status}")
                                }
                                CallError::Transport(_) => "request failed".to_owned(),
                                CallError::TooLarge => "response too large".to_owned(),
                                CallError::Invalid => "invalid response".to_owned(),
                            };
                            let line = format!("cursor_cloud usage unavailable: {detail}");
                            push_tail(&mut stderr_tail, &line);
                            let _ = events
                                .send(AdapterEvent::Log {
                                    stream: "stderr",
                                    chunk: line,
                                })
                                .await;
                        }
                    }
                    return Ok(settle(0, None, false, &stdout_tail, &stderr_tail));
                }
                "ERROR" | "EXPIRED" => {
                    let mut message = format!("cursor_cloud run {}", current.status);
                    if let Some(result) = &current.result
                        && !result.is_empty()
                    {
                        message.push_str(": ");
                        message.push_str(&excerpt(result, &secrets));
                    }
                    let message = truncate_error(&message);
                    return Ok(settle(1, Some(message), false, &stdout_tail, &stderr_tail));
                }
                "CANCELLED" | "CANCELED" => {
                    return Ok(settle(
                        1,
                        Some("cancelled".to_owned()),
                        false,
                        &stdout_tail,
                        &stderr_tail,
                    ));
                }
                status if NON_TERMINAL_STATUSES.contains(&status) => continue,
                _ => {
                    return Ok(settle(
                        1,
                        Some(INVALID_RESPONSE.to_owned()),
                        false,
                        &stdout_tail,
                        &stderr_tail,
                    ));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests: loopback stub HTTP server on 127.0.0.1:0 only (std-thread
// pattern); no real network, DNS, or vendor API.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use uuid::Uuid;

    const AGENT: &str = "bc-11111111-1111-1111-1111-111111111111";
    const RUN: &str = "run-22222222-2222-2222-2222-222222222222";
    const KEY: &str = "test-secret-key-1234";

    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Recorded {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    struct StubResp {
        status: u16,
        content_type: String,
        body: String,
        delay: Duration,
    }

    impl StubResp {
        fn json(status: u16, body: Value) -> Self {
            Self {
                status,
                content_type: "application/json".to_owned(),
                body: body.to_string(),
                delay: Duration::ZERO,
            }
        }

        fn raw(status: u16, content_type: &str, body: &str) -> Self {
            Self {
                status,
                content_type: content_type.to_owned(),
                body: body.to_owned(),
                delay: Duration::ZERO,
            }
        }

        fn sse_delayed(body: &str, delay: Duration) -> Self {
            Self {
                status: 200,
                content_type: "text/event-stream".to_owned(),
                body: body.to_owned(),
                delay,
            }
        }
    }

    fn run_json(status: &str, result: Option<&str>) -> Value {
        let mut run = json!({
            "id": RUN,
            "agentId": AGENT,
            "status": status,
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:01Z",
        });
        if let Some(result) = result {
            run["result"] = json!(result);
        }
        run
    }

    fn handle_conn(
        mut stream: std::net::TcpStream,
        handler: Arc<dyn Fn(&Recorded) -> StubResp + Send + Sync>,
        recorded: Arc<Mutex<Vec<Recorded>>>,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    if buf.len() > 64 * 1024 {
                        return;
                    }
                }
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_owned();
        let path = parts.next().unwrap_or_default().to_owned();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim().to_owned();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name.trim().to_owned(), value));
            }
        }
        let mut body_bytes = buf[header_end..].to_vec();
        while body_bytes.len() < content_length {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => body_bytes.extend_from_slice(&chunk[..n]),
            }
        }
        body_bytes.truncate(content_length);
        let record = Recorded {
            method,
            path,
            headers,
            body: String::from_utf8_lossy(&body_bytes).into_owned(),
        };
        recorded.lock().expect("recorded lock").push(record.clone());
        let resp = handler(&record);
        if !resp.delay.is_zero() {
            std::thread::sleep(resp.delay);
        }
        let status_text = match resp.status {
            200 => "OK",
            401 => "Unauthorized",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let response = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            resp.status,
            status_text,
            resp.content_type,
            resp.body.len(),
            resp.body
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }

    fn spawn_stub<F>(handler: F) -> (String, Arc<Mutex<Vec<Recorded>>>)
    where
        F: Fn(&Recorded) -> StubResp + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback stub");
        let addr = listener.local_addr().expect("stub addr");
        let handler = Arc::new(handler);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_for_accept = Arc::clone(&recorded);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let handler = Arc::clone(&handler);
                let recorded = Arc::clone(&recorded_for_accept);
                std::thread::spawn(move || handle_conn(stream, handler, recorded));
            }
        });
        (format!("http://{addr}"), recorded)
    }

    fn test_ctx(run_id: Uuid) -> ExecCtx {
        let mut ctx = ExecCtx::new(
            run_id,
            Uuid::new_v4(),
            Uuid::new_v4(),
            json!({}),
            std::path::PathBuf::from("."),
        );
        ctx.prompt = "do the thing".to_owned();
        ctx.env.insert("CURSOR_API_KEY".to_owned(), KEY.to_owned());
        ctx
    }

    async fn run_execute(
        adapter: CursorCloudAdapter,
        ctx: ExecCtx,
    ) -> (crate::ExecResult, Vec<AdapterEvent>) {
        let (sender, mut receiver) = mpsc::channel::<AdapterEvent>(128);
        let collector = tokio::spawn(async move {
            let mut collected = Vec::new();
            while let Some(event) = receiver.recv().await {
                collected.push(event);
            }
            collected
        });
        let result = adapter.execute(&ctx, sender).await.expect("execute");
        let events = tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .expect("collector finishes")
            .expect("collector task");
        (result, events)
    }

    fn log_text(events: &[AdapterEvent], stream: &str) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                AdapterEvent::Log { stream: s, chunk } if *s == stream => Some(chunk.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn create_stream_poll_finished_with_usage() {
        let (base, recorded) = spawn_stub(|req| {
            if req.method == "POST" && req.path == "/v1/agents" {
                StubResp::json(
                    200,
                    json!({
                        "agent": { "id": AGENT, "status": "ACTIVE" },
                        "run": run_json("RUNNING", None),
                    }),
                )
            } else if req.method == "GET" && req.path.ends_with("/stream") {
                StubResp::raw(
                    200,
                    "text/event-stream",
                    "event: message\ndata: {\"hello\": 1}\n\nevent: done\ndata: {}\n\n",
                )
            } else if req.method == "GET" && req.path.contains("/usage") {
                StubResp::json(
                    200,
                    json!({
                        "totalUsage": {
                            "inputTokens": 11,
                            "outputTokens": 7,
                            "cacheReadTokens": 3,
                            "cacheWriteTokens": 2,
                            "totalTokens": 23,
                        },
                        "runs": [],
                    }),
                )
            } else if req.method == "GET" {
                StubResp::json(200, run_json("FINISHED", Some("done-result")))
            } else {
                StubResp::json(500, json!({}))
            }
        });
        let run_uuid = Uuid::new_v4();
        let adapter =
            CursorCloudAdapter::new(json!({ "baseUrl": base, "model": "m1" })).expect("adapter");
        let (result, events) = run_execute(adapter, test_ctx(run_uuid)).await;

        assert_eq!(result.exit_code, Some(0), "{result:?}");
        assert_eq!(result.error, None);
        let meta_at = events
            .iter()
            .position(|e| matches!(e, AdapterEvent::Meta(_)))
            .expect("meta event");
        let dispatched_at = events
            .iter()
            .position(|e| matches!(e, AdapterEvent::Dispatched))
            .expect("dispatched event");
        assert!(meta_at < dispatched_at, "Meta must precede Dispatched");
        if let AdapterEvent::Meta(value) = &events[meta_at] {
            assert_eq!(value["adapterType"], "cursor_cloud");
            assert_eq!(value["agentId"], AGENT);
            assert_eq!(value["runId"], RUN);
        }
        let usage = events.iter().find_map(|e| match e {
            AdapterEvent::Usage(value) => Some(value.clone()),
            _ => None,
        });
        let usage = usage.expect("usage event");
        assert_eq!(usage["provider"], "cursor_cloud");
        assert_eq!(usage["inputTokens"], 11);
        assert_eq!(usage["outputTokens"], 7);
        assert_eq!(usage["cacheReadInputTokens"], 3);
        assert_eq!(usage["cacheCreationInputTokens"], 2);
        assert_eq!(usage["costUsd"], Value::Null);
        assert_eq!(usage["complete"], true);

        let stdout = log_text(&events, "stdout");
        assert!(stdout.contains("cursor_cloud.event"), "{stdout}");
        assert!(stdout.contains("\"hello\""), "{stdout}");
        assert!(stdout.contains("done-result"), "{stdout}");

        let recorded = recorded.lock().expect("recorded lock");
        let create = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == "/v1/agents")
            .expect("create request");
        assert_eq!(
            create.header("authorization"),
            Some(format!("Bearer {KEY}").as_str())
        );
        assert_eq!(
            create.header("idempotency-key"),
            Some(run_uuid.to_string().as_str())
        );
        let body: Value = serde_json::from_str(&create.body).expect("create body json");
        assert_eq!(body["prompt"]["text"], "do the thing");
        assert_eq!(body["model"]["id"], "m1");
        assert!(
            recorded.iter().any(|r| r.path.contains("/usage?runId=")),
            "usage poll with runId query"
        );
        let visible = format!("{events:?}{result:?}");
        assert!(!visible.contains(KEY), "api key must never appear");
    }

    #[tokio::test]
    async fn resume_posts_runs_only_and_stream_eof_falls_through_to_poll() {
        let (base, recorded) = spawn_stub(|req| {
            if req.method == "POST" && req.path.ends_with("/runs") {
                StubResp::json(200, json!({ "run": run_json("RUNNING", None) }))
            } else if req.method == "GET" && req.path.ends_with("/stream") {
                // EOF without a done event: polling must still settle.
                StubResp::raw(200, "text/event-stream", "event: message\ndata: hi\n\n")
            } else if req.method == "GET" && req.path.contains("/usage") {
                StubResp::json(500, json!({ "error": "no usage" }))
            } else if req.method == "GET" {
                StubResp::json(200, run_json("FINISHED", Some("")))
            } else {
                StubResp::json(500, json!({}))
            }
        });
        let adapter = CursorCloudAdapter::new(json!({
            "baseUrl": base,
            "apiKey": KEY,
            "agentId": AGENT,
        }))
        .expect("adapter");
        let mut ctx = test_ctx(Uuid::new_v4());
        ctx.env.clear();
        let (result, events) = run_execute(adapter, ctx).await;

        assert_eq!(result.exit_code, Some(0), "{result:?}");
        assert_eq!(result.error, None);
        assert!(
            events.iter().all(|e| !matches!(e, AdapterEvent::Usage(_))),
            "usage failure must not fabricate a Usage event"
        );
        assert!(log_text(&events, "stderr").contains("usage unavailable"));
        let recorded = recorded.lock().expect("recorded lock");
        assert!(
            !recorded
                .iter()
                .any(|r| r.method == "POST" && r.path == "/v1/agents"),
            "resume must not create an agent"
        );
        let resume = recorded
            .iter()
            .find(|r| r.method == "POST" && r.path == format!("/v1/agents/{AGENT}/runs"))
            .expect("resume request");
        let body: Value = serde_json::from_str(&resume.body).expect("resume body json");
        assert_eq!(body["mode"], "agent");
        assert_eq!(body["prompt"]["text"], "do the thing");
        assert!(!format!("{events:?}{result:?}").contains(KEY));
    }

    #[tokio::test]
    async fn cancel_mid_stream_posts_remote_cancel() {
        let (base, recorded) = spawn_stub(|req| {
            if req.method == "POST" && req.path == "/v1/agents" {
                StubResp::json(
                    200,
                    json!({
                        "agent": { "id": AGENT, "status": "ACTIVE" },
                        "run": run_json("RUNNING", None),
                    }),
                )
            } else if req.method == "GET" && req.path.ends_with("/stream") {
                StubResp::sse_delayed("event: done\ndata: {}\n\n", Duration::from_secs(3))
            } else if req.method == "POST" && req.path.ends_with("/cancel") {
                StubResp::json(200, json!({ "id": RUN }))
            } else if req.method == "GET" {
                StubResp::json(200, run_json("RUNNING", None))
            } else {
                StubResp::json(500, json!({}))
            }
        });
        let adapter = CursorCloudAdapter::new(json!({ "baseUrl": base })).expect("adapter");
        let ctx = test_ctx(Uuid::new_v4());
        let (sender, mut receiver) = mpsc::channel::<AdapterEvent>(64);
        let collector = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
        let token = ctx.cancellation.clone();
        let handle = tokio::spawn(async move { adapter.execute(&ctx, sender).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("execute settles")
            .expect("execute task")
            .expect("execute");
        let _ = tokio::time::timeout(Duration::from_secs(5), collector).await;

        assert_eq!(result.exit_code, Some(1), "{result:?}");
        assert_eq!(result.error.as_deref(), Some("cancelled"));
        assert!(!result.timed_out);
        let recorded = recorded.lock().expect("recorded lock");
        assert!(
            recorded
                .iter()
                .any(|r| r.method == "POST"
                    && r.path == format!("/v1/agents/{AGENT}/runs/{RUN}/cancel")),
            "remote cancel must be posted: {:?}",
            recorded
                .iter()
                .map(|r| (r.method.clone(), r.path.clone()))
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn timeout_settles_timed_out_and_cancels_remote_run() {
        let (base, recorded) = spawn_stub(|req| {
            if req.method == "POST" && req.path == "/v1/agents" {
                StubResp::json(
                    200,
                    json!({
                        "agent": { "id": AGENT, "status": "ACTIVE" },
                        "run": run_json("RUNNING", None),
                    }),
                )
            } else if req.method == "GET" && req.path.ends_with("/stream") {
                StubResp::raw(200, "text/event-stream", "event: message\ndata: x\n\n")
            } else if req.method == "POST" && req.path.ends_with("/cancel") {
                StubResp::json(200, json!({ "id": RUN }))
            } else if req.method == "GET" {
                StubResp::json(200, run_json("RUNNING", None))
            } else {
                StubResp::json(500, json!({}))
            }
        });
        let adapter = CursorCloudAdapter::new(json!({
            "baseUrl": base,
            "timeoutSec": 1,
        }))
        .expect("adapter");
        let (result, _) = run_execute(adapter, test_ctx(Uuid::new_v4())).await;

        assert_eq!(result.exit_code, Some(1), "{result:?}");
        assert_eq!(result.error.as_deref(), Some("timed out"));
        assert!(result.timed_out);
        let recorded = recorded.lock().expect("recorded lock");
        assert!(
            recorded
                .iter()
                .any(|r| r.method == "POST"
                    && r.path == format!("/v1/agents/{AGENT}/runs/{RUN}/cancel")),
            "timeout must attempt remote cancel"
        );
    }

    #[tokio::test]
    async fn run_error_status_settles_exit_1_with_result_excerpt() {
        let (base, _recorded) = spawn_stub(|req| {
            if req.method == "POST" && req.path == "/v1/agents" {
                StubResp::json(
                    200,
                    json!({
                        "agent": { "id": AGENT, "status": "ACTIVE" },
                        "run": run_json("RUNNING", None),
                    }),
                )
            } else if req.method == "GET" && req.path.ends_with("/stream") {
                StubResp::raw(200, "text/event-stream", "event: done\ndata: {}\n\n")
            } else if req.method == "GET" {
                StubResp::json(200, run_json("ERROR", Some("boom went wrong")))
            } else {
                StubResp::json(500, json!({}))
            }
        });
        let adapter = CursorCloudAdapter::new(json!({ "baseUrl": base })).expect("adapter");
        let (result, _) = run_execute(adapter, test_ctx(Uuid::new_v4())).await;

        assert_eq!(result.exit_code, Some(1), "{result:?}");
        let error = result.error.expect("error");
        assert!(error.contains("cursor_cloud run ERROR"), "{error}");
        assert!(error.contains("boom went wrong"), "{error}");
        assert!(!result.timed_out);
    }

    #[tokio::test]
    async fn malformed_create_body_is_invalid_response() {
        let (base, _recorded) =
            spawn_stub(|_req| StubResp::raw(200, "application/json", "not-json{"));
        let adapter = CursorCloudAdapter::new(json!({ "baseUrl": base })).expect("adapter");
        let (result, _) = run_execute(adapter, test_ctx(Uuid::new_v4())).await;

        assert_eq!(result.exit_code, Some(1), "{result:?}");
        assert_eq!(result.error.as_deref(), Some(INVALID_RESPONSE));
    }

    #[tokio::test]
    async fn http_error_excerpt_is_scrubbed_of_api_key() {
        let (base, _recorded) =
            spawn_stub(|_req| StubResp::json(401, json!({ "error": format!("bad key {KEY}") })));
        let adapter = CursorCloudAdapter::new(json!({ "baseUrl": base })).expect("adapter");
        let (result, events) = run_execute(adapter, test_ctx(Uuid::new_v4())).await;

        assert_eq!(result.exit_code, Some(1), "{result:?}");
        let error = result.error.expect("error");
        assert!(error.contains("401"), "{error}");
        assert!(!error.contains(KEY), "error must be scrubbed: {error}");
        assert!(error.contains("***"), "{error}");
        assert!(!format!("{events:?}").contains(KEY));
    }

    #[test]
    fn base_url_http_non_loopback_is_config_error() {
        let err = CursorCloudAdapter::new(json!({
            "apiKey": KEY,
            "baseUrl": "http://example.com",
        }))
        .expect_err("http non-loopback must be rejected");
        assert!(matches!(err, AdapterError::Config(_)), "{err:?}");
        assert!(!format!("{err}").contains(KEY));
    }

    #[tokio::test]
    async fn probe_is_shape_only_without_network() {
        // Unreachable loopback port: probe still succeeds quickly,
        // which proves it made no network call.
        let adapter = CursorCloudAdapter::new(json!({
            "apiKey": KEY,
            "baseUrl": "http://127.0.0.1:9",
        }))
        .expect("adapter");
        let started = std::time::Instant::now();
        let ok = adapter
            .probe(&test_ctx(Uuid::new_v4()))
            .await
            .expect("probe");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!format!("{:?}", ok.details).contains(KEY));

        let keyless = CursorCloudAdapter::new(json!({})).expect("adapter without key");
        let mut ctx = test_ctx(Uuid::new_v4());
        ctx.env.clear();
        let err = keyless.probe(&ctx).await.expect_err("missing key fails");
        assert!(
            format!("{err}").contains("cursor_cloud CURSOR_API_KEY is required"),
            "{err}"
        );
    }
}
