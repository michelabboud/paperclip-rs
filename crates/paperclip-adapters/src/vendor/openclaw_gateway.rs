//! OpenClaw gateway adapter (`openclaw_gateway`, Phase 4 contract
//! section 6 — bounded WebSocket slice only).
//!
//! Talks to an operator-running OpenClaw gateway over one WebSocket:
//! await the server `connect.challenge` nonce, send the protocol-4
//! `connect` request (with Ed25519 device auth unless
//! `disableDeviceAuth` is set), emit `Dispatched`, send `agent`,
//! stream `agent` events for this run into `Log` events, then settle
//! from `agent.wait`. Nothing is spawned; there is no bypass gate.
//!
//! Device auth mirrors upstream `execute.ts:579-624`: `deviceId` is
//! the lowercase hex SHA-256 of the raw Ed25519 public key, the v3
//! payload joins its fields with `|`, and the signature is Ed25519
//! over that payload, base64url-encoded without padding. The private
//! key is the operator-configured PKCS8 PEM (`devicePrivateKeyPem`);
//! ephemeral keypair generation and the auto-pair second-connection
//! flow are deferred (contract section 6.4), so an absent key with
//! device auth enabled is a `Config` error, never an implicit
//! ephemeral identity.
//!
//! URL handling reuses the hermes_gateway guard patterns (local
//! copies, same rationale: `guard_url` in `lib.rs` is private to the
//! adapters crate root): `ws://`/`wss://` only, plain `ws://` to a
//! non-loopback host is a `Config` error, cloud-metadata addresses
//! are refused unconditionally, and private/loopback domain targets
//! need `allowPrivate`. Literal loopback hosts are the normal local
//! gateway case and are permitted without `allowPrivate`.
//!
//! Retries apply only pre-dispatch (connect/handshake phase, at most
//! two attempts); once `Dispatched` fires or the `agent` request is
//! sent there is no retry, because a retry could double-run remotely.
//! Cancellation closes the socket and settles as cancelled; the
//! remote run may continue (upstream has no remote cancel).

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::pkcs8::DecodePrivateKey;
use ed25519_dalek::{Signer, SigningKey};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_util::sync::CancellationToken;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, RedactHoldback, append_tail_async,
    as_object, fmt_duration, get_secs, get_string_map, merged_config, redact_secrets, sort_secrets,
};

use super::cli_common::{
    UsageFields, get_bool, get_trimmed_string, meta_value, token_count, truncate_error,
    usage_value, validate_model,
};

pub const TYPE_ID: &str = "openclaw_gateway";

const PROTOCOL_VERSION: i64 = 4;
const DEFAULT_CLIENT_ID: &str = "gateway-client";
const DEFAULT_CLIENT_MODE: &str = "backend";
const DEFAULT_CLIENT_VERSION: &str = "paperclip";
const DEFAULT_ROLE: &str = "operator";
const DEFAULT_SCOPES: [&str; 1] = ["operator.admin"];
const DEFAULT_SESSION_KEY: &str = "default";
const DEFAULT_PROVIDER: &str = "openclaw";
/// Connect phase cap (upstream `execute.ts:1086`).
const CONNECT_TIMEOUT_CAP: Duration = Duration::from_secs(15);
/// Total pre-dispatch attempts (initial attempt plus one retry).
const MAX_ATTEMPTS: u32 = 2;
/// First retry backoff; grows linearly with the attempt number.
const RETRY_BACKOFF_BASE: Duration = Duration::from_millis(250);
/// Upstream `maxPayload` for the gateway socket (25 MiB).
const MAX_PAYLOAD_BYTES: usize = 25 * 1024 * 1024;
/// Bounded wait for the reader task to finish after the writer closes.
const READER_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Fields of the protocol-v3 device-auth payload (upstream
/// `buildDeviceAuthPayloadV3`, `execute.ts:601`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeviceAuthFields {
    pub device_id: String,
    pub client_id: String,
    pub client_mode: String,
    pub role: String,
    pub scopes: Vec<String>,
    pub signed_at_ms: i64,
    pub token: Option<String>,
    pub nonce: String,
    pub platform: String,
    pub device_family: Option<String>,
}

/// `deviceId`: lowercase hex of SHA-256 over the raw Ed25519 public
/// key (upstream `execute.ts:624`).
pub(crate) fn device_id_from_public_key(raw_public_key: &[u8]) -> String {
    let digest = Sha256::digest(raw_public_key);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Protocol-v3 device-auth payload: the upstream `|`-joined field
/// string (`execute.ts:601`). Field order and content mirror upstream
/// exactly: version, device id, client id, client mode, role,
/// comma-joined scopes, signed-at milliseconds, token (empty when
/// absent), nonce, platform, device family (both trimmed, empty when
/// absent).
pub(crate) fn v3_auth_payload(fields: &DeviceAuthFields) -> String {
    [
        "v3".to_owned(),
        fields.device_id.clone(),
        fields.client_id.clone(),
        fields.client_mode.clone(),
        fields.role.clone(),
        fields.scopes.join(","),
        fields.signed_at_ms.to_string(),
        fields.token.clone().unwrap_or_default(),
        fields.nonce.clone(),
        fields.platform.trim().to_owned(),
        fields
            .device_family
            .clone()
            .unwrap_or_default()
            .trim()
            .to_owned(),
    ]
    .join("|")
}

/// Node `process.platform` spelling for this host (`darwin`/`win32`).
fn platform_str() -> String {
    match std::env::consts::OS {
        "macos" => "darwin".to_owned(),
        "windows" => "win32".to_owned(),
        other => other.to_owned(),
    }
}

fn base64url_no_pad(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Parse a PKCS8 PEM Ed25519 private key. The error never echoes key
/// material.
fn parse_signing_key(pem: &str) -> Result<SigningKey, AdapterError> {
    SigningKey::from_pkcs8_pem(pem).map_err(|_| {
        AdapterError::Config(
            "devicePrivateKeyPem is not a valid PKCS8 Ed25519 private key".to_owned(),
        )
    })
}

/// Resolved device identity derived from the configured key.
struct DeviceIdentity {
    device_id: String,
    public_key_raw: Vec<u8>,
    signing_key: SigningKey,
}

fn device_identity_from_pem(pem: &str) -> Result<DeviceIdentity, AdapterError> {
    let signing_key = parse_signing_key(pem)?;
    let verifying = signing_key.verifying_key();
    let public_key_raw = verifying.to_bytes().to_vec();
    let device_id = device_id_from_public_key(&public_key_raw);
    Ok(DeviceIdentity {
        device_id,
        public_key_raw,
        signing_key,
    })
}

// ---------------------------------------------------------------------------
// Config (contract section 6.1)
// ---------------------------------------------------------------------------

/// Parsed `openclaw_gateway` config. `url` is `None` when absent or
/// blank (missing URL is an execute/probe-time `Config` error,
/// allowed at construction, mirroring the other vendor lanes).
///
/// `Debug` is manual and redacting (Phase 8 contract section 9,
/// S7 OpenClaw Debug): the PEM signing key, auth/device tokens, and
/// password must never reach logs via `{:?}`.
#[derive(Clone, PartialEq)]
struct OpenClawConfig {
    url: Option<String>,
    device_private_key_pem: Option<String>,
    disable_device_auth: bool,
    session_key: Option<String>,
    timeout_sec: Option<f64>,
    wait_timeout_ms: Option<u64>,
    allow_private: bool,
    headers: BTreeMap<String, String>,
    auth_token: Option<String>,
    password: Option<String>,
    device_token: Option<String>,
    client_id: String,
    client_mode: String,
    client_version: String,
    role: String,
    scopes: Vec<String>,
    device_family: Option<String>,
    agent_id: Option<String>,
    payload_template: Option<Map<String, Value>>,
}

/// `Some("***REDACTED***")` when a credential value is present,
/// `None` otherwise — presence stays visible, material never does.
fn redacted_present(value: &Option<String>) -> Option<&'static str> {
    value.as_ref().map(|_| "***REDACTED***")
}

impl std::fmt::Debug for OpenClawConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Header values under credential-shaped names (auth token /
        // authorization headers this lane resolves) are redacted;
        // header names and benign values stay visible.
        let headers: BTreeMap<&str, &str> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let lower = name.to_ascii_lowercase();
                let shown = if lower.contains("token") || lower.contains("auth") {
                    "***REDACTED***"
                } else {
                    value.as_str()
                };
                (name.as_str(), shown)
            })
            .collect();
        f.debug_struct("OpenClawConfig")
            .field("url", &self.url)
            .field(
                "device_private_key_pem",
                &redacted_present(&self.device_private_key_pem),
            )
            .field("disable_device_auth", &self.disable_device_auth)
            .field("session_key", &self.session_key)
            .field("timeout_sec", &self.timeout_sec)
            .field("wait_timeout_ms", &self.wait_timeout_ms)
            .field("allow_private", &self.allow_private)
            .field("headers", &headers)
            .field("auth_token", &redacted_present(&self.auth_token))
            .field("password", &redacted_present(&self.password))
            .field("device_token", &redacted_present(&self.device_token))
            .field("client_id", &self.client_id)
            .field("client_mode", &self.client_mode)
            .field("client_version", &self.client_version)
            .field("role", &self.role)
            .field("scopes", &self.scopes)
            .field("device_family", &self.device_family)
            .field("agent_id", &self.agent_id)
            .field("payload_template", &self.payload_template)
            .finish()
    }
}

impl OpenClawConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "openclaw_gateway")?;
        let url = get_trimmed_string(&obj, "url")?;
        if let Some(raw) = &url {
            let _ = validate_gateway_url(raw)?;
        }
        // PEM text is trimmed at the edges only (inner newlines kept).
        let device_private_key_pem = get_trimmed_string(&obj, "devicePrivateKeyPem")?;
        let disable_device_auth = get_bool(&obj, "disableDeviceAuth", false)?;
        match (&device_private_key_pem, disable_device_auth) {
            (Some(_), true) => {
                return Err(AdapterError::Config(
                    "set exactly one of devicePrivateKeyPem or disableDeviceAuth".to_owned(),
                ));
            }
            (None, false) => {
                return Err(AdapterError::Config(
                    "openclaw gateway requires devicePrivateKeyPem or disableDeviceAuth=true"
                        .to_owned(),
                ));
            }
            _ => {}
        }
        if let Some(pem) = &device_private_key_pem {
            let _ = parse_signing_key(pem)?;
        }
        let headers = get_string_map(&obj, "headers")?;
        for (name, value) in &headers {
            validate_header(name, value)?;
        }
        let auth_token = resolve_config_auth_token(&obj, &headers)?;
        let payload_template = match obj.get("payloadTemplate") {
            None | Some(Value::Null) => None,
            Some(Value::Object(m)) => Some(m.clone()),
            Some(_) => {
                return Err(AdapterError::Config(
                    "payloadTemplate must be an object".to_owned(),
                ));
            }
        };
        Ok(Self {
            url,
            device_private_key_pem,
            disable_device_auth,
            session_key: get_trimmed_string(&obj, "sessionKey")?,
            timeout_sec: get_secs(&obj, "timeoutSec"),
            wait_timeout_ms: parse_wait_timeout_ms(&obj),
            allow_private: get_bool(&obj, "allowPrivate", false)?,
            headers,
            auth_token,
            password: get_trimmed_string(&obj, "password")?,
            device_token: get_trimmed_string(&obj, "deviceToken")?,
            client_id: trimmed_or(&obj, "clientId", DEFAULT_CLIENT_ID)?,
            client_mode: trimmed_or(&obj, "clientMode", DEFAULT_CLIENT_MODE)?,
            client_version: trimmed_or(&obj, "clientVersion", DEFAULT_CLIENT_VERSION)?,
            role: trimmed_or(&obj, "role", DEFAULT_ROLE)?,
            scopes: parse_scopes(&obj),
            device_family: get_trimmed_string(&obj, "deviceFamily")?,
            agent_id: get_trimmed_string(&obj, "agentId")?,
            payload_template,
        })
    }

    fn session_key(&self) -> &str {
        self.session_key.as_deref().unwrap_or(DEFAULT_SESSION_KEY)
    }

    /// Upstream `connectTimeoutMs`: the overall timeout capped at
    /// 15s (contract section 6.1). With no overall timeout the 15s
    /// cap still applies to the connect phase.
    fn connect_cap(&self, deadline: Option<tokio::time::Instant>) -> Duration {
        let remaining = deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
        match remaining {
            Some(r) => r.min(CONNECT_TIMEOUT_CAP),
            None => CONNECT_TIMEOUT_CAP,
        }
    }

    /// Overall timeout in milliseconds for `agent.wait` params.
    fn wait_timeout_ms(&self, timeout_dur: Option<Duration>) -> u64 {
        if let Some(ms) = self.wait_timeout_ms {
            return ms;
        }
        match timeout_dur {
            Some(d) => {
                let ms = d.as_millis();
                if ms > 0 { ms as u64 } else { 30_000 }
            }
            None => 30_000,
        }
    }
}

fn trimmed_or(obj: &Map<String, Value>, key: &str, default: &str) -> Result<String, AdapterError> {
    Ok(get_trimmed_string(obj, key)?.unwrap_or_else(|| default.to_owned()))
}

fn validate_header(name: &str, value: &str) -> Result<(), AdapterError> {
    tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| AdapterError::Config(format!("invalid header name {name:?}")))?;
    tokio_tungstenite::tungstenite::http::HeaderValue::from_bytes(value.as_bytes())
        .map_err(|_| AdapterError::Config(format!("invalid value for header {name:?}")))?;
    Ok(())
}

/// Upstream `parseOptionalPositiveInteger` for `waitTimeoutMs`:
/// numbers floor to at least 1, numeric strings parse, everything
/// else is absent.
fn parse_wait_timeout_ms(obj: &Map<String, Value>) -> Option<u64> {
    match obj.get("waitTimeoutMs") {
        Some(Value::Number(n)) => {
            let v = n.as_f64()?;
            if v.is_finite() {
                Some(v.max(1.0).floor() as u64)
            } else {
                None
            }
        }
        Some(Value::String(s)) => {
            let parsed: i64 = s.trim().parse().ok()?;
            Some(parsed.max(1) as u64)
        }
        _ => None,
    }
}

/// Upstream `normalizeScopes`: string array (trimmed, non-empty) or
/// comma string; empty/absent falls back to the default scopes.
fn parse_scopes(obj: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    match obj.get("scopes") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    let t = s.trim();
                    if !t.is_empty() {
                        out.push(t.to_owned());
                    }
                }
            }
        }
        Some(Value::String(s)) => {
            for part in s.split(',') {
                let t = part.trim();
                if !t.is_empty() {
                    out.push(t.to_owned());
                }
            }
        }
        _ => {}
    }
    if out.is_empty() {
        DEFAULT_SCOPES.iter().map(|s| s.to_string()).collect()
    } else {
        out
    }
}

fn header_lookup<'a>(headers: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// Upstream `resolveAuthToken` minus the environment fallback (the
/// Rust lanes never read process env for adapter config): explicit
/// `authToken`/`token`, then the `x-openclaw-token` header, then the
/// bearer token from `x-openclaw-auth`/`authorization`.
fn resolve_config_auth_token(
    obj: &Map<String, Value>,
    headers: &BTreeMap<String, String>,
) -> Result<Option<String>, AdapterError> {
    if let Some(t) = get_trimmed_string(obj, "authToken")? {
        return Ok(Some(t));
    }
    if let Some(t) = get_trimmed_string(obj, "token")? {
        return Ok(Some(t));
    }
    if let Some(h) = header_lookup(headers, "x-openclaw-token") {
        let t = h.trim();
        if !t.is_empty() {
            return Ok(Some(t.to_owned()));
        }
    }
    let auth_header = header_lookup(headers, "x-openclaw-auth")
        .or_else(|| header_lookup(headers, "authorization"));
    if let Some(raw) = auth_header {
        let t = raw.trim();
        if !t.is_empty() {
            let bearer = t
                .strip_prefix("Bearer ")
                .or_else(|| t.strip_prefix("bearer "));
            let token = bearer.unwrap_or(t).trim();
            if !token.is_empty() {
                return Ok(Some(token.to_owned()));
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// URL handling + SSRF guard (hermes_gateway patterns; local copies)
// ---------------------------------------------------------------------------

/// Loopback host: `localhost`, `::1` (either spelling), or any
/// `127.0.0.0/8` address (upstream `isLoopbackHost` extended like
/// hermes_gateway).
fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if bare == "localhost" || bare == "::1" || bare == "0:0:0:0:0:0:0:1" {
        return true;
    }
    matches!(bare.parse::<IpAddr>(), Ok(ip) if ip.is_loopback())
}

fn is_localhost_name(host: &str) -> bool {
    host.trim_matches(['[', ']'])
        .eq_ignore_ascii_case("localhost")
}

/// Validate the configured gateway URL (contract section 6.1):
/// parseable, `ws`/`wss` scheme, host present, and plain `ws://`
/// only to loopback hosts. `wss://` is supported via the pinned
/// `rustls-tls-webpki-roots` feature, so no scheme is silently
/// downgraded.
fn validate_gateway_url(raw: &str) -> Result<reqwest::Url, AdapterError> {
    let url = reqwest::Url::parse(raw).map_err(|e| {
        AdapterError::Config(format!(
            "invalid openclaw gateway url {:?}: {e}",
            strip_userinfo_str(raw)
        ))
    })?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(AdapterError::Config(format!(
            "unsupported openclaw gateway url scheme {:?}; expected ws or wss",
            url.scheme()
        )));
    }
    let Some(host) = url.host_str() else {
        return Err(AdapterError::Config(
            "openclaw gateway adapter requires a URL with a host".to_owned(),
        ));
    };
    if url.scheme() == "ws" && !is_loopback_host(host) {
        return Err(AdapterError::Config(format!(
            "openclaw gateway url uses remote plain ws:// for {host:?}; use wss:// for non-loopback hosts"
        )));
    }
    Ok(url)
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
                || v6.to_ipv4_mapped().is_some_and(ipv4_is_blocked)
        }
    }
}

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
    let host = url.host_str().ok_or_else(|| {
        AdapterError::Config("openclaw gateway requires a URL with a host".into())
    })?;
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
        .unwrap_or(if url.scheme() == "wss" { 443 } else { 80 });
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

/// Gateway SSRF guard: literal loopback hosts and `localhost` are the
/// intended local-gateway targets and pass without `allowPrivate`
/// (cloud metadata still always refused); every other host goes
/// through the copied `guard_url` above.
async fn guard_gateway_url(
    url: &reqwest::Url,
    allow_private: bool,
) -> Result<Option<(String, std::net::SocketAddr)>, AdapterError> {
    let host = url.host_str().ok_or_else(|| {
        AdapterError::Config("openclaw gateway requires a URL with a host".into())
    })?;
    let bare = host.trim_matches(['[', ']']);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if is_cloud_metadata(ip) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} ({ip}) is a cloud metadata address; refused unconditionally"
            )));
        }
        if ip.is_loopback() {
            return Ok(None);
        }
    }
    if is_localhost_name(host) {
        return Ok(None);
    }
    guard_url(url, allow_private).await
}

fn url_port(url: &reqwest::Url) -> u16 {
    url.port_or_known_default()
        .unwrap_or(if url.scheme() == "wss" { 443 } else { 80 })
}

// ---------------------------------------------------------------------------
// Wire params (upstream `buildAgentParams` :507 + connect :1279)
// ---------------------------------------------------------------------------

fn non_empty_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        _ => None,
    }
}

/// `agent` request params (upstream `buildAgentParams`): the
/// configured payload template spread first with root `text`/
/// `paperclip` keys removed, then `message` = prompt verbatim,
/// `sessionKey`, `idempotencyKey` = run id, configured `agentId`
/// when the template carries none, and `timeout` = wait timeout
/// when the template timeout is not a number.
fn build_agent_params(
    cfg: &OpenClawConfig,
    prompt: &str,
    run_id: &str,
    wait_timeout_ms: u64,
) -> Value {
    let mut obj = cfg.payload_template.clone().unwrap_or_default();
    obj.remove("text");
    obj.remove("paperclip");
    obj.insert("message".to_owned(), json!(prompt));
    obj.insert("sessionKey".to_owned(), json!(cfg.session_key()));
    obj.insert("idempotencyKey".to_owned(), json!(run_id));
    if let Some(agent_id) = &cfg.agent_id
        && non_empty_str(&obj, "agentId").is_none()
    {
        obj.insert("agentId".to_owned(), json!(agent_id));
    }
    if !obj.get("timeout").is_some_and(Value::is_number) {
        obj.insert("timeout".to_owned(), json!(wait_timeout_ms));
    }
    Value::Object(obj)
}

/// `connect` request params (upstream `execute.ts:1279` region):
/// protocol 4, client block, role, scopes, optional auth block, and
/// the device object when device auth is enabled.
fn build_connect_params(
    cfg: &OpenClawConfig,
    identity: Option<&DeviceIdentity>,
    nonce: &str,
    signed_at_ms: i64,
    platform: &str,
) -> Value {
    let mut client = Map::new();
    client.insert("id".to_owned(), json!(cfg.client_id));
    client.insert("version".to_owned(), json!(cfg.client_version));
    client.insert("platform".to_owned(), json!(platform));
    if let Some(family) = &cfg.device_family {
        client.insert("deviceFamily".to_owned(), json!(family));
    }
    client.insert("mode".to_owned(), json!(cfg.client_mode));
    let mut params = Map::new();
    params.insert("minProtocol".to_owned(), json!(PROTOCOL_VERSION));
    params.insert("maxProtocol".to_owned(), json!(PROTOCOL_VERSION));
    params.insert("client".to_owned(), Value::Object(client));
    params.insert("role".to_owned(), json!(cfg.role));
    params.insert(
        "scopes".to_owned(),
        Value::Array(cfg.scopes.iter().map(|s| json!(s)).collect()),
    );
    if cfg.auth_token.is_some() || cfg.device_token.is_some() || cfg.password.is_some() {
        let mut auth = Map::new();
        if let Some(t) = &cfg.auth_token {
            auth.insert("token".to_owned(), json!(t));
        }
        if let Some(t) = &cfg.device_token {
            auth.insert("deviceToken".to_owned(), json!(t));
        }
        if let Some(p) = &cfg.password {
            auth.insert("password".to_owned(), json!(p));
        }
        params.insert("auth".to_owned(), Value::Object(auth));
    }
    if let Some(identity) = identity {
        let fields = DeviceAuthFields {
            device_id: identity.device_id.clone(),
            client_id: cfg.client_id.clone(),
            client_mode: cfg.client_mode.clone(),
            role: cfg.role.clone(),
            scopes: cfg.scopes.clone(),
            signed_at_ms,
            token: cfg.auth_token.clone(),
            nonce: nonce.to_owned(),
            platform: platform.to_owned(),
            device_family: cfg.device_family.clone(),
        };
        let payload = v3_auth_payload(&fields);
        let signature = identity.signing_key.sign(payload.as_bytes());
        let mut device = Map::new();
        device.insert("id".to_owned(), json!(identity.device_id));
        device.insert(
            "publicKey".to_owned(),
            json!(base64url_no_pad(&identity.public_key_raw)),
        );
        device.insert(
            "signature".to_owned(),
            json!(base64url_no_pad(&signature.to_bytes())),
        );
        device.insert("signedAt".to_owned(), json!(signed_at_ms));
        device.insert("nonce".to_owned(), json!(nonce));
        params.insert("device".to_owned(), Value::Object(device));
    }
    Value::Object(params)
}

/// Upstream `readAssistantChunk` (`execute.ts:494`): a non-empty
/// `delta` wins verbatim (whitespace preserved); otherwise the
/// trimmed non-empty `text`.
fn read_assistant_chunk(data: &Map<String, Value>) -> Option<String> {
    if let Some(Value::String(delta)) = data.get("delta")
        && !delta.is_empty()
    {
        return Some(delta.clone());
    }
    non_empty_str(data, "text").map(str::to_owned)
}

/// Upstream `extractResultText`: payloads[].text joined, else
/// `text`, else `summary`.
fn extract_result_text(value: Option<&Value>) -> Option<String> {
    let obj = value?.as_object()?;
    if let Some(Value::Array(payloads)) = obj.get("payloads") {
        let texts: Vec<String> = payloads
            .iter()
            .filter_map(|p| p.as_object())
            .filter_map(|o| non_empty_str(o, "text"))
            .map(str::to_owned)
            .collect();
        if !texts.is_empty() {
            return Some(texts.join("\n\n"));
        }
    }
    non_empty_str(obj, "text")
        .or_else(|| non_empty_str(obj, "summary"))
        .map(str::to_owned)
}

fn meta_of(payload: &Value) -> Option<Map<String, Value>> {
    let obj = payload.as_object()?;
    let from_result = obj
        .get("result")
        .and_then(Value::as_object)
        .and_then(|r| r.get("meta"))
        .and_then(Value::as_object)
        .cloned();
    if from_result.is_some() {
        return from_result;
    }
    obj.get("meta").and_then(Value::as_object).cloned()
}

fn tok_first_positive(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(token_count))
        .filter(|v| *v > 0)
}

/// Terminal usage (upstream `execute.ts:930` region): merged meta
/// from the accepted and wait payloads, `agentMeta` preferred;
/// usage from `agentMeta.usage` else merged `usage`; cost from
/// `agentMeta.costUsd` else merged `costUsd`. Returns `None` when
/// neither tokens nor cost are present.
fn extract_usage(accepted: &Value, latest: Option<&Value>, complete: bool) -> Option<UsageFields> {
    let accepted_meta = meta_of(accepted).unwrap_or_default();
    let latest_meta = latest.and_then(meta_of).unwrap_or_default();
    let mut merged = accepted_meta.clone();
    for (k, v) in &latest_meta {
        merged.insert(k.clone(), v.clone());
    }
    let agent_meta = merged
        .get("agentMeta")
        .and_then(Value::as_object)
        .cloned()
        .or_else(|| {
            accepted_meta
                .get("agentMeta")
                .and_then(Value::as_object)
                .cloned()
        })
        .or_else(|| {
            latest_meta
                .get("agentMeta")
                .and_then(Value::as_object)
                .cloned()
        });
    let usage_source = agent_meta
        .as_ref()
        .and_then(|m| m.get("usage"))
        .and_then(Value::as_object)
        .cloned()
        .or_else(|| merged.get("usage").and_then(Value::as_object).cloned());
    let source = usage_source.unwrap_or_default();
    let input = tok_first_positive(&source, &["inputTokens", "input"]);
    let output = tok_first_positive(&source, &["outputTokens", "output"]);
    let cached = tok_first_positive(
        &source,
        &[
            "cachedInputTokens",
            "cached_input_tokens",
            "cacheRead",
            "cache_read",
        ],
    );
    let raw_cost = agent_meta
        .as_ref()
        .and_then(|m| m.get("costUsd"))
        .or_else(|| merged.get("costUsd"))
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c > 0.0);
    if input.is_none() && output.is_none() && cached.is_none() && raw_cost.is_none() {
        return None;
    }
    let provider = agent_meta
        .as_ref()
        .and_then(|m| non_empty_str(m, "provider"))
        .or_else(|| non_empty_str(&merged, "provider"))
        .unwrap_or(DEFAULT_PROVIDER)
        .to_owned();
    let model = agent_meta
        .as_ref()
        .and_then(|m| non_empty_str(m, "model"))
        .or_else(|| non_empty_str(&merged, "model"))
        .and_then(|m| validate_model(m).ok().map(|()| m.to_owned()));
    Some(UsageFields {
        provider,
        model,
        input_tokens: input,
        output_tokens: output,
        cached_input_tokens: cached,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        reasoning_tokens: None,
        cost_usd: raw_cost,
        complete,
    })
}

/// Secret set: ctx secrets plus the device PEM, auth credentials,
/// header values, the session key, and any URL userinfo password.
fn collect_secrets(ctx: &ExecCtx, cfg: &OpenClawConfig, url: &reqwest::Url) -> Vec<String> {
    let mut secrets = ctx.secret_values();
    if let Some(pem) = &cfg.device_private_key_pem {
        push_secret(&mut secrets, pem);
    }
    for v in [
        cfg.auth_token.as_deref(),
        cfg.password.as_deref(),
        cfg.device_token.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        push_secret(&mut secrets, v);
    }
    for v in cfg.headers.values() {
        push_secret(&mut secrets, v);
    }
    push_secret(&mut secrets, cfg.session_key());
    if let Some(password) = url.password() {
        push_secret(&mut secrets, password);
    }
    sort_secrets(&mut secrets);
    secrets
}

// ---------------------------------------------------------------------------
// Flow control: cancellation / deadline / per-request limits
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum FlowError {
    Cancelled,
    DeadlineExceeded,
    RequestTimeout { method: String },
    Transient(String),
    Fatal(String),
}

impl FlowError {
    fn retryable_pre_dispatch(&self) -> bool {
        match self {
            FlowError::Transient(_) => true,
            FlowError::RequestTimeout { method } => method == "connect",
            _ => false,
        }
    }
}

/// Await `fut` bounded by cancellation, the overall deadline, and an
/// optional per-request limit (biased toward cancellation).
async fn await_limited<F: std::future::Future>(
    fut: F,
    cancellation: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
    limit: Option<Duration>,
    method: &str,
) -> Result<F::Output, FlowError> {
    let deadline_sleep = async move {
        match deadline {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending::<()>().await,
        }
    };
    let limit_sleep = async move {
        match limit {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(FlowError::Cancelled),
        _ = deadline_sleep => Err(FlowError::DeadlineExceeded),
        _ = limit_sleep => Err(FlowError::RequestTimeout { method: method.to_owned() }),
        out = fut => Ok(out),
    }
}

// ---------------------------------------------------------------------------
// Gateway WebSocket client (writer task + reader task + pending map)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum RespErr {
    Server(String),
    Transport(String),
}

#[derive(Default)]
struct AssistantState {
    text: String,
    lifecycle_error: Option<String>,
}

type PendingMap =
    Arc<Mutex<std::collections::HashMap<String, oneshot::Sender<Result<Value, RespErr>>>>>;

struct GatewayClient {
    writer_tx: Option<mpsc::Sender<Message>>,
    pending: PendingMap,
    reader_handle: Option<tokio::task::JoinHandle<()>>,
    writer_handle: Option<tokio::task::JoinHandle<()>>,
}

async fn fail_pending(pending: &PendingMap, message: String) {
    let mut map = pending.lock().await;
    for (_, sender) in map.drain() {
        let _ = sender.send(Err(RespErr::Transport(message.clone())));
    }
}

async fn flush_holdback(
    holdback: &Arc<Mutex<RedactHoldback>>,
    tail: &Arc<Mutex<String>>,
    events: &mpsc::Sender<AdapterEvent>,
) {
    let rest = holdback.lock().await.flush();
    if !rest.is_empty() {
        append_tail_async(tail, &rest).await;
        let _ = events
            .send(AdapterEvent::Log {
                stream: "stdout",
                chunk: rest,
            })
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_agent_event(
    payload: &Value,
    tracked: &Arc<Mutex<HashSet<String>>>,
    assistant: &Arc<Mutex<AssistantState>>,
    holdback: &Arc<Mutex<RedactHoldback>>,
    tail: &Arc<Mutex<String>>,
    events: &mpsc::Sender<AdapterEvent>,
) {
    let Some(obj) = payload.as_object() else {
        return;
    };
    let Some(run_id) = non_empty_str(obj, "runId") else {
        return;
    };
    if !tracked.lock().await.contains(run_id) {
        return;
    }
    let stream = non_empty_str(obj, "stream").unwrap_or("unknown");
    let empty = Map::new();
    let data = obj.get("data").and_then(Value::as_object).unwrap_or(&empty);
    match stream {
        "assistant" => {
            if let Some(chunk) = read_assistant_chunk(data) {
                assistant.lock().await.text.push_str(&chunk);
                let emitted = holdback.lock().await.push(&chunk);
                if !emitted.is_empty() {
                    append_tail_async(tail, &emitted).await;
                    let _ = events
                        .send(AdapterEvent::Log {
                            stream: "stdout",
                            chunk: emitted,
                        })
                        .await;
                }
            }
        }
        "error" => {
            let err = non_empty_str(data, "error")
                .or_else(|| non_empty_str(data, "message"))
                .map(str::to_owned);
            if let Some(err) = err {
                assistant.lock().await.lifecycle_error = Some(err);
            }
        }
        "lifecycle" => {
            let phase = non_empty_str(data, "phase")
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(phase.as_str(), "error" | "failed" | "cancelled") {
                let err = non_empty_str(data, "error")
                    .or_else(|| non_empty_str(data, "message"))
                    .map(str::to_owned);
                if let Some(err) = err {
                    assistant.lock().await.lifecycle_error = Some(err);
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_frame_text(
    text: &str,
    pending: &PendingMap,
    challenge_slot: &Arc<Mutex<Option<oneshot::Sender<String>>>>,
    tracked: &Arc<Mutex<HashSet<String>>>,
    assistant: &Arc<Mutex<AssistantState>>,
    holdback: &Arc<Mutex<RedactHoldback>>,
    tail: &Arc<Mutex<String>>,
    events: &mpsc::Sender<AdapterEvent>,
) {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let Some(obj) = value.as_object() else {
        return;
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("event") => {
            let event = obj.get("event").and_then(Value::as_str).unwrap_or("");
            if event == "connect.challenge" {
                let nonce = obj
                    .get("payload")
                    .and_then(Value::as_object)
                    .and_then(|p| non_empty_str(p, "nonce"))
                    .map(str::to_owned);
                if let Some(nonce) = nonce
                    && let Some(sender) = challenge_slot.lock().await.take()
                {
                    let _ = sender.send(nonce);
                }
                return;
            }
            if event == "agent"
                && let Some(payload) = obj.get("payload")
            {
                handle_agent_event(payload, tracked, assistant, holdback, tail, events).await;
            }
        }
        Some("res") => {
            let Some(id) = obj.get("id").and_then(Value::as_str) else {
                return;
            };
            let Some(ok) = obj.get("ok").and_then(Value::as_bool) else {
                return;
            };
            let sender = pending.lock().await.remove(id);
            let Some(sender) = sender else {
                return;
            };
            if ok {
                let payload = obj.get("payload").cloned().unwrap_or(Value::Null);
                let _ = sender.send(Ok(payload));
            } else {
                let err_obj = obj.get("error").and_then(Value::as_object);
                let message = err_obj
                    .and_then(|e| non_empty_str(e, "message"))
                    .or_else(|| err_obj.and_then(|e| non_empty_str(e, "code")))
                    .unwrap_or("gateway request failed")
                    .to_owned();
                let _ = sender.send(Err(RespErr::Server(message)));
            }
        }
        _ => {}
    }
}

impl GatewayClient {
    async fn request(
        &self,
        method: &str,
        params: Value,
        limit: Option<Duration>,
        cancellation: &CancellationToken,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Value, FlowError> {
        let Some(writer_tx) = &self.writer_tx else {
            return Err(FlowError::Transient("gateway not connected".to_owned()));
        };
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);
        let frame = json!({
            "type": "req",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        let sent = await_limited(
            writer_tx.send(Message::Text(frame.into())),
            cancellation,
            deadline,
            None,
            method,
        )
        .await;
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                self.pending.lock().await.remove(&id);
                return Err(FlowError::Transient("gateway not connected".to_owned()));
            }
            Err(flow) => {
                self.pending.lock().await.remove(&id);
                return Err(flow);
            }
        }
        let response = await_limited(rx, cancellation, deadline, limit, method).await;
        match response {
            Ok(Ok(Ok(payload))) => Ok(payload),
            Ok(Ok(Err(RespErr::Server(message)))) => Err(FlowError::Fatal(message)),
            Ok(Ok(Err(RespErr::Transport(message)))) => Err(FlowError::Transient(message)),
            Ok(Err(_)) => Err(FlowError::Transient("gateway closed".to_owned())),
            Err(flow) => {
                self.pending.lock().await.remove(&id);
                Err(flow)
            }
        }
    }

    async fn close(&mut self) {
        self.writer_tx.take();
        if let Some(mut handle) = self.reader_handle.take() {
            match tokio::time::timeout(READER_DRAIN_TIMEOUT, &mut handle).await {
                Ok(_) => {}
                Err(_) => handle.abort(),
            }
        }
        if let Some(mut handle) = self.writer_handle.take() {
            match tokio::time::timeout(READER_DRAIN_TIMEOUT, &mut handle).await {
                Ok(_) => {}
                Err(_) => handle.abort(),
            }
        }
    }
}

/// TCP connect target: the SSRF-vetted pinned address when present,
/// else the literal IP / hostname (localhost retries every resolved
/// address inside `TcpStream::connect`).
async fn tcp_connect(
    url: &reqwest::Url,
    pinned: &Option<(String, std::net::SocketAddr)>,
    cancellation: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
    limit: Duration,
) -> Result<TcpStream, FlowError> {
    let host = url.host_str().unwrap_or_default();
    let bare = host.trim_matches(['[', ']']).to_owned();
    let port = url_port(url);
    let fut = async move {
        match &pinned {
            Some((_, addr)) => TcpStream::connect(*addr).await,
            None => match bare.parse::<IpAddr>() {
                Ok(ip) => TcpStream::connect((ip, port)).await,
                Err(_) => TcpStream::connect((bare.as_str(), port)).await,
            },
        }
    };
    await_limited(fut, cancellation, deadline, Some(limit), "connect")
        .await?
        .map_err(|e| FlowError::Transient(format!("gateway connect failed: {e}")))
}

#[allow(clippy::too_many_arguments)]
async fn connect_gateway(
    cfg: &OpenClawConfig,
    url: &reqwest::Url,
    pinned: &Option<(String, std::net::SocketAddr)>,
    identity: Option<&DeviceIdentity>,
    tracked: Arc<Mutex<HashSet<String>>>,
    assistant: Arc<Mutex<AssistantState>>,
    holdback: Arc<Mutex<RedactHoldback>>,
    tail: Arc<Mutex<String>>,
    events: mpsc::Sender<AdapterEvent>,
    cancellation: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> Result<GatewayClient, FlowError> {
    let cap = cfg.connect_cap(deadline);
    let tcp = tcp_connect(url, pinned, cancellation, deadline, cap).await?;
    let url_str = url_without_userinfo(url).to_string();
    let mut request = url_str
        .as_str()
        .into_client_request()
        .map_err(|e| FlowError::Fatal(format!("invalid gateway websocket request: {e}")))?;
    for (name, value) in &cfg.headers {
        let header_name =
            tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| FlowError::Fatal(format!("invalid header name {name:?}")))?;
        let header_value =
            tokio_tungstenite::tungstenite::http::HeaderValue::from_bytes(value.as_bytes())
                .map_err(|_| FlowError::Fatal(format!("invalid value for header {name:?}")))?;
        request.headers_mut().insert(header_name, header_value);
    }
    if let Some(token) = &cfg.auth_token {
        let has_auth = request
            .headers()
            .keys()
            .any(|k| k.as_str().eq_ignore_ascii_case("authorization"));
        if !has_auth {
            let value = if token.to_ascii_lowercase().starts_with("bearer ") {
                token.clone()
            } else {
                format!("Bearer {token}")
            };
            let v = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&value)
                .map_err(|_| FlowError::Fatal("invalid authorization header value".to_owned()))?;
            request.headers_mut().insert(
                tokio_tungstenite::tungstenite::http::HeaderName::from_static("authorization"),
                v,
            );
        }
    }
    let mut ws_config = WebSocketConfig::default();
    ws_config.max_message_size = Some(MAX_PAYLOAD_BYTES);
    let handshake = await_limited(
        tokio_tungstenite::client_async_tls_with_config(request, tcp, Some(ws_config), None),
        cancellation,
        deadline,
        Some(cap),
        "connect",
    )
    .await?;
    let (ws, _response) = handshake.map_err(|e| match e {
        tokio_tungstenite::tungstenite::Error::Http(resp) => FlowError::Fatal(format!(
            "gateway websocket handshake failed: http {}",
            resp.status()
        )),
        other => FlowError::Transient(format!("gateway connect failed: {other}")),
    })?;
    let (sink, stream) = ws.split();
    let (out_tx, out_rx) = mpsc::channel::<Message>(32);
    let writer_handle = tokio::spawn(async move {
        let mut sink = sink;
        let mut rx = out_rx;
        while let Some(msg) = rx.recv().await {
            if sink.send(msg).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    let pending: PendingMap = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (challenge_tx, challenge_rx) = oneshot::channel::<String>();
    let challenge_slot = Arc::new(Mutex::new(Some(challenge_tx)));
    let reader_pending = Arc::clone(&pending);
    let reader_slot = Arc::clone(&challenge_slot);
    let reader_writer_tx = out_tx.clone();
    let reader_handle = tokio::spawn(async move {
        let mut stream = stream;
        while let Some(item) = stream.next().await {
            match item {
                Ok(Message::Text(text)) => {
                    handle_frame_text(
                        &text,
                        &reader_pending,
                        &reader_slot,
                        &tracked,
                        &assistant,
                        &holdback,
                        &tail,
                        &events,
                    )
                    .await;
                }
                Ok(Message::Ping(payload)) => {
                    let _ = reader_writer_tx.send(Message::Pong(payload)).await;
                }
                Ok(Message::Close(_)) => break,
                Ok(_) => {}
                Err(e) => {
                    fail_pending(&reader_pending, format!("gateway websocket closed: {e}")).await;
                    break;
                }
            }
        }
        fail_pending(&reader_pending, "gateway closed".to_owned()).await;
        flush_holdback(&holdback, &tail, &events).await;
    });
    let mut client = GatewayClient {
        writer_tx: Some(out_tx),
        pending,
        reader_handle: Some(reader_handle),
        writer_handle: Some(writer_handle),
    };
    let cap_after_spawn = cfg.connect_cap(deadline);
    let nonce = match await_limited(
        challenge_rx,
        cancellation,
        deadline,
        Some(cap_after_spawn),
        "connect",
    )
    .await
    {
        Ok(Ok(nonce)) => nonce,
        Ok(Err(_)) => {
            client.close().await;
            return Err(FlowError::Transient(
                "gateway closed before connect challenge".to_owned(),
            ));
        }
        Err(flow) => {
            client.close().await;
            return Err(flow);
        }
    };
    let platform = platform_str();
    let params = build_connect_params(cfg, identity, &nonce, now_ms(), &platform);
    let cap_hello = cfg.connect_cap(deadline);
    match client
        .request("connect", params, Some(cap_hello), cancellation, deadline)
        .await
    {
        Ok(_hello) => Ok(client),
        Err(flow) => {
            client.close().await;
            Err(flow)
        }
    }
}

struct AttemptFailure {
    flow: FlowError,
    dispatched: bool,
}

async fn finish_client(
    client: &mut GatewayClient,
    holdback: &Arc<Mutex<RedactHoldback>>,
    tail: &Arc<Mutex<String>>,
    events: &mpsc::Sender<AdapterEvent>,
) {
    client.close().await;
    flush_holdback(holdback, tail, events).await;
}

#[allow(clippy::too_many_arguments)]
async fn settle_with_error(
    client: &mut GatewayClient,
    holdback: &Arc<Mutex<RedactHoldback>>,
    tail: &Arc<Mutex<String>>,
    events: &mpsc::Sender<AdapterEvent>,
    secrets: &[String],
    message: &str,
    timed_out: bool,
) -> crate::ExecResult {
    finish_client(client, holdback, tail, events).await;
    crate::ExecResult {
        exit_code: Some(1),
        signal: None,
        timed_out,
        error: Some(truncate_error(&redact_secrets(message, secrets))),
        stdout_tail: tail.lock().await.clone(),
        stderr_tail: String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn attempt_once(
    cfg: &OpenClawConfig,
    identity: Option<&DeviceIdentity>,
    ctx: &ExecCtx,
    url: &reqwest::Url,
    pinned: &Option<(String, std::net::SocketAddr)>,
    events: &mpsc::Sender<AdapterEvent>,
    secrets: &[String],
    timeout_dur: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
    wait_timeout_ms: u64,
    assistant: Arc<Mutex<AssistantState>>,
    holdback: Arc<Mutex<RedactHoldback>>,
    tail: Arc<Mutex<String>>,
) -> Result<crate::ExecResult, AttemptFailure> {
    let tracked = Arc::new(Mutex::new(HashSet::from([ctx.run_id.to_string()])));
    let mut client = match connect_gateway(
        cfg,
        url,
        pinned,
        identity,
        Arc::clone(&tracked),
        Arc::clone(&assistant),
        Arc::clone(&holdback),
        Arc::clone(&tail),
        events.clone(),
        &ctx.cancellation,
        deadline,
    )
    .await
    {
        Ok(client) => client,
        Err(flow) => {
            return Err(AttemptFailure {
                flow,
                dispatched: false,
            });
        }
    };
    // Dispatch boundary: strictly before the `agent` request, and
    // the point past which retries would double-run remotely.
    let _ = events.send(AdapterEvent::Dispatched).await;
    let agent_params =
        build_agent_params(cfg, &ctx.prompt, &ctx.run_id.to_string(), wait_timeout_ms);
    let agent_limit = cfg.connect_cap(deadline);
    let accepted = match client
        .request(
            "agent",
            agent_params,
            Some(agent_limit),
            &ctx.cancellation,
            deadline,
        )
        .await
    {
        Ok(v) => v,
        Err(flow) => {
            finish_client(&mut client, &holdback, &tail, events).await;
            return Err(AttemptFailure {
                flow,
                dispatched: true,
            });
        }
    };
    let accepted_status = accepted
        .as_object()
        .and_then(|o| non_empty_str(o, "status"))
        .unwrap_or("")
        .to_ascii_lowercase();
    let accepted_run_id = accepted
        .as_object()
        .and_then(|o| non_empty_str(o, "runId"))
        .map(str::to_owned)
        .unwrap_or_else(|| ctx.run_id.to_string());
    tracked.lock().await.insert(accepted_run_id.clone());
    if accepted_status == "error" {
        let lifecycle = assistant.lock().await.lifecycle_error.clone();
        let message = accepted
            .as_object()
            .and_then(|o| non_empty_str(o, "summary"))
            .map(str::to_owned)
            .or(lifecycle)
            .unwrap_or_else(|| "OpenClaw gateway agent request failed".to_owned());
        let result = settle_with_error(
            &mut client,
            &holdback,
            &tail,
            events,
            secrets,
            &message,
            false,
        )
        .await;
        return Ok(result);
    }
    let mut latest = accepted.clone();
    if accepted_status != "ok" {
        let wait_params = json!({
            "runId": accepted_run_id,
            "timeoutMs": wait_timeout_ms,
        });
        let wait_limit = Duration::from_millis(wait_timeout_ms) + cfg.connect_cap(deadline);
        let wait_payload = match client
            .request(
                "agent.wait",
                wait_params,
                Some(wait_limit),
                &ctx.cancellation,
                deadline,
            )
            .await
        {
            Ok(v) => v,
            Err(flow) => {
                finish_client(&mut client, &holdback, &tail, events).await;
                return Err(AttemptFailure {
                    flow,
                    dispatched: true,
                });
            }
        };
        latest = wait_payload.clone();
        let wait_status = wait_payload
            .as_object()
            .and_then(|o| non_empty_str(o, "status"))
            .unwrap_or("")
            .to_ascii_lowercase();
        if wait_status == "timeout" {
            let message = format!("OpenClaw gateway run timed out after {wait_timeout_ms}ms");
            let result = settle_with_error(
                &mut client,
                &holdback,
                &tail,
                events,
                secrets,
                &message,
                true,
            )
            .await;
            return Ok(result);
        }
        if wait_status == "error" {
            let lifecycle = assistant.lock().await.lifecycle_error.clone();
            let message = wait_payload
                .as_object()
                .and_then(|o| non_empty_str(o, "error"))
                .map(str::to_owned)
                .or(lifecycle)
                .unwrap_or_else(|| "OpenClaw gateway run failed".to_owned());
            let result = settle_with_error(
                &mut client,
                &holdback,
                &tail,
                events,
                secrets,
                &message,
                false,
            )
            .await;
            return Ok(result);
        }
        if !wait_status.is_empty() && wait_status != "ok" {
            let message = format!("Unexpected OpenClaw gateway agent.wait status: {wait_status}");
            let result = settle_with_error(
                &mut client,
                &holdback,
                &tail,
                events,
                secrets,
                &message,
                false,
            )
            .await;
            return Ok(result);
        }
    }
    finish_client(&mut client, &holdback, &tail, events).await;
    let mut stdout_tail = tail.lock().await.clone();
    if assistant.lock().await.text.trim().is_empty() {
        let fallback = extract_result_text(accepted.as_object().and_then(|o| o.get("result")))
            .or_else(|| extract_result_text(Some(&accepted)))
            .or_else(|| extract_result_text(Some(&latest)));
        if let Some(text) = fallback {
            let redacted = redact_secrets(&text, secrets);
            stdout_tail.push_str(&redacted);
        }
    }
    if let Some(usage) = extract_usage(&accepted, Some(&latest), true) {
        let _ = events.send(AdapterEvent::Usage(usage_value(&usage))).await;
    }
    let _ = timeout_dur;
    Ok(crate::ExecResult {
        exit_code: Some(0),
        signal: None,
        timed_out: false,
        error: None,
        stdout_tail,
        stderr_tail: String::new(),
    })
}

/// Typed adapter for the OpenClaw gateway (`openclaw_gateway`).
#[derive(Debug, Clone)]
pub struct OpenClawGatewayAdapter {
    config: Value,
}

impl OpenClawGatewayAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = OpenClawConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    /// Merged config + validated gateway URL. Missing URL is a
    /// `Config` error here (allowed at construction).
    fn resolved(&self, ctx: &ExecCtx) -> Result<(OpenClawConfig, reqwest::Url), AdapterError> {
        let cfg = OpenClawConfig::parse(&merged_config(&self.config, &ctx.config))?;
        let raw = cfg
            .url
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AdapterError::Config("openclaw gateway adapter requires url".to_owned())
            })?;
        let url = validate_gateway_url(raw)?;
        Ok((cfg, url))
    }
}

#[async_trait]
impl Adapter for OpenClawGatewayAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    /// Shape-only probe: merged-config parse and URL/auth rules; no
    /// network contact and no SSRF guard (execute always guards).
    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let (cfg, url) = self.resolved(ctx)?;
        Ok(ProbeOk::with_details(
            "openclaw gateway configured".to_owned(),
            json!({
                "url": url_without_userinfo(&url).to_string(),
                "adapterType": TYPE_ID,
                "sessionKey": cfg.session_key(),
                "deviceAuth": !cfg.disable_device_auth,
            }),
        ))
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<crate::ExecResult, AdapterError> {
        let (cfg, url) = self.resolved(ctx)?;
        // SSRF guard first: a blocked target is refused before
        // Dispatched and before any connection is attempted.
        let pinned = guard_gateway_url(&url, cfg.allow_private).await?;
        let secrets = collect_secrets(ctx, &cfg, &url);
        let timeout_dur = ctx.effective_timeout(cfg.timeout_sec);
        let deadline = timeout_dur.map(|d| tokio::time::Instant::now() + d);
        let wait_timeout_ms = cfg.wait_timeout_ms(timeout_dur);
        let identity = if cfg.disable_device_auth {
            None
        } else {
            match cfg.device_private_key_pem.as_deref() {
                Some(pem) => Some(device_identity_from_pem(pem)?),
                None => {
                    return Err(AdapterError::Config(
                        "openclaw gateway requires devicePrivateKeyPem or disableDeviceAuth=true"
                            .to_owned(),
                    ));
                }
            }
        };
        let meta_command = url_without_userinfo(&url).to_string();
        let _ = events
            .send(AdapterEvent::Meta(meta_value(
                TYPE_ID,
                &meta_command,
                &ctx.cwd,
                None,
                None,
                &[],
            )))
            .await;
        let assistant = Arc::new(Mutex::new(AssistantState::default()));
        let tail = Arc::new(Mutex::new(String::new()));
        let holdback = Arc::new(Mutex::new(RedactHoldback::new(secrets.clone())));
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let outcome = attempt_once(
                &cfg,
                identity.as_ref(),
                ctx,
                &url,
                &pinned,
                &events,
                &secrets,
                timeout_dur,
                deadline,
                wait_timeout_ms,
                Arc::clone(&assistant),
                Arc::clone(&holdback),
                Arc::clone(&tail),
            )
            .await;
            match outcome {
                Ok(result) => return Ok(result),
                Err(failure) => {
                    let flow = failure.flow;
                    if !failure.dispatched
                        && flow.retryable_pre_dispatch()
                        && attempt < MAX_ATTEMPTS
                    {
                        let backoff = RETRY_BACKOFF_BASE * attempt;
                        match await_limited(
                            tokio::time::sleep(backoff),
                            &ctx.cancellation,
                            deadline,
                            None,
                            "connect",
                        )
                        .await
                        {
                            Ok(()) => continue,
                            Err(FlowError::Cancelled) => {
                                flush_holdback(&holdback, &tail, &events).await;
                                return Ok(crate::ExecResult {
                                    error: Some("cancelled".to_owned()),
                                    stdout_tail: tail.lock().await.clone(),
                                    ..crate::ExecResult::default()
                                });
                            }
                            Err(FlowError::DeadlineExceeded) => {
                                flush_holdback(&holdback, &tail, &events).await;
                                return Ok(crate::ExecResult {
                                    exit_code: Some(1),
                                    signal: None,
                                    timed_out: true,
                                    error: Some(format!(
                                        "timed out after {}",
                                        fmt_duration(timeout_dur)
                                    )),
                                    stdout_tail: tail.lock().await.clone(),
                                    stderr_tail: String::new(),
                                });
                            }
                            Err(_) => continue,
                        }
                    }
                    flush_holdback(&holdback, &tail, &events).await;
                    let stdout_tail = tail.lock().await.clone();
                    return Ok(match flow {
                        FlowError::Cancelled => crate::ExecResult {
                            error: Some("cancelled".to_owned()),
                            stdout_tail,
                            ..crate::ExecResult::default()
                        },
                        FlowError::DeadlineExceeded => crate::ExecResult {
                            exit_code: Some(1),
                            signal: None,
                            timed_out: true,
                            error: Some(format!("timed out after {}", fmt_duration(timeout_dur))),
                            stdout_tail,
                            stderr_tail: String::new(),
                        },
                        FlowError::RequestTimeout { method } => crate::ExecResult {
                            exit_code: Some(1),
                            signal: None,
                            timed_out: true,
                            error: Some(truncate_error(&redact_secrets(
                                &format!("gateway request timeout ({method})"),
                                &secrets,
                            ))),
                            stdout_tail,
                            stderr_tail: String::new(),
                        },
                        FlowError::Transient(message) | FlowError::Fatal(message) => {
                            crate::ExecResult {
                                exit_code: Some(1),
                                signal: None,
                                timed_out: false,
                                error: Some(truncate_error(&redact_secrets(&message, &secrets))),
                                stdout_tail,
                                stderr_tail: String::new(),
                            }
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::pkcs8::EncodePrivateKey;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use uuid::Uuid;

    fn test_pem(seed: u8) -> String {
        let sk = SigningKey::from_bytes(&[seed; 32]);
        let der = sk.to_pkcs8_der().expect("pkcs8 der");
        let b64 = base64::engine::general_purpose::STANDARD.encode(der.as_bytes());
        let mut lines = Vec::new();
        let mut i = 0;
        while i < b64.len() {
            let end = (i + 64).min(b64.len());
            lines.push(&b64[i..end]);
            i = end;
        }
        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            lines.join("\n")
        )
    }

    fn test_ctx(config: Value, prompt: &str) -> ExecCtx {
        let mut ctx = ExecCtx::new(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            config,
            std::env::temp_dir(),
        );
        ctx.prompt = prompt.to_owned();
        ctx
    }

    fn run_id_str() -> String {
        Uuid::from_u128(1).to_string()
    }

    // -- unit: device identity + v3 payload --------------------------------

    #[test]
    fn device_id_known_vectors() {
        // sha256 of 32 zero bytes / of the empty input (known vectors).
        assert_eq!(
            device_id_from_public_key(&[0u8; 32]),
            "66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925"
        );
        assert_eq!(
            device_id_from_public_key(&[]),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn v3_payload_joining() {
        let fields = DeviceAuthFields {
            device_id: "dev1".into(),
            client_id: "gateway-client".into(),
            client_mode: "backend".into(),
            role: "operator".into(),
            scopes: vec!["operator.admin".into(), "operator.pairing".into()],
            signed_at_ms: 1700000000000,
            token: Some("tok".into()),
            nonce: "nonce-9".into(),
            platform: " linux ".into(),
            device_family: Some(" fam ".into()),
        };
        assert_eq!(
            v3_auth_payload(&fields),
            "v3|dev1|gateway-client|backend|operator|operator.admin,operator.pairing|1700000000000|tok|nonce-9|linux|fam"
        );
        let bare = DeviceAuthFields {
            token: None,
            device_family: None,
            ..fields
        };
        assert_eq!(
            v3_auth_payload(&bare),
            "v3|dev1|gateway-client|backend|operator|operator.admin,operator.pairing|1700000000000||nonce-9|linux|"
        );
    }

    #[test]
    fn pem_parsing_rejects_garbage_and_non_pkcs8() {
        assert!(parse_signing_key("not a pem").is_err());
        assert!(parse_signing_key("").is_err());
        assert!(
            parse_signing_key("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n")
                .is_err()
        );
        // A valid PKCS8 Ed25519 PEM parses and identifies consistently.
        let pem = test_pem(7);
        let identity = device_identity_from_pem(&pem).expect("identity");
        assert_eq!(identity.public_key_raw.len(), 32);
        assert_eq!(
            identity.device_id,
            device_id_from_public_key(&identity.public_key_raw)
        );
    }

    #[test]
    fn connect_params_device_signature_verifies_independently() {
        let pem = test_pem(11);
        let cfg = OpenClawConfig::parse(&json!({
            "url": "wss://127.0.0.1:18789",
            "devicePrivateKeyPem": pem,
        }))
        .expect("config");
        let identity = device_identity_from_pem(cfg.device_private_key_pem.as_deref().unwrap())
            .expect("identity");
        let params = build_connect_params(&cfg, Some(&identity), "nonce-1", 42, "linux");
        assert_eq!(params["minProtocol"], 4);
        assert_eq!(params["maxProtocol"], 4);
        let device = params.get("device").expect("device object");
        // Independent reconstruction: manual join + sha256 + verify.
        let pub_raw = URL_SAFE_NO_PAD
            .decode(device["publicKey"].as_str().unwrap())
            .unwrap();
        assert_eq!(pub_raw.len(), 32);
        let mut hex = String::new();
        for b in Sha256::digest(&pub_raw) {
            hex.push_str(&format!("{b:02x}"));
        }
        assert_eq!(hex, device["id"].as_str().unwrap());
        let payload = [
            "v3",
            device["id"].as_str().unwrap(),
            params["client"]["id"].as_str().unwrap(),
            params["client"]["mode"].as_str().unwrap(),
            params["role"].as_str().unwrap(),
            "operator.admin",
            "42",
            "",
            "nonce-1",
            "linux",
            "",
        ]
        .join("|");
        let sig_raw = URL_SAFE_NO_PAD
            .decode(device["signature"].as_str().unwrap())
            .unwrap();
        let mut sig_bytes = [0u8; 64];
        sig_bytes.copy_from_slice(&sig_raw);
        let mut pub_bytes = [0u8; 32];
        pub_bytes.copy_from_slice(&pub_raw);
        let vk = VerifyingKey::from_bytes(&pub_bytes).unwrap();
        assert!(
            vk.verify(payload.as_bytes(), &Signature::from_bytes(&sig_bytes))
                .is_ok()
        );
        assert_eq!(device["signedAt"], 42);
        assert_eq!(device["nonce"], "nonce-1");
    }

    // -- unit: config -------------------------------------------------------

    #[test]
    fn config_debug_redacts_credential_material() {
        // S7 OpenClaw Debug: the derived Debug this replaces printed
        // the PEM, tokens, and password verbatim.
        let pem = test_pem(7);
        let cfg = OpenClawConfig::parse(&json!({
            "url": "ws://127.0.0.1:18789",
            "devicePrivateKeyPem": pem,
            "authToken": "auth-token-marker-1",
            "password": "password-marker-2",
            "deviceToken": "device-token-marker-3",
            "headers": { "X-Openclaw-Token": "header-token-marker-4", "X-Plain": "visible" },
        }))
        .unwrap();
        let shown = format!("{cfg:?}");
        for marker in [
            "auth-token-marker-1",
            "password-marker-2",
            "device-token-marker-3",
            "header-token-marker-4",
        ] {
            assert!(!shown.contains(marker), "Debug leaked {marker}: {shown}");
        }
        // The PEM body (base64 lines) must not appear either.
        for line in pem.lines().filter(|line| !line.starts_with("-----")) {
            assert!(!shown.contains(line), "Debug leaked PEM body: {shown}");
        }
        assert!(shown.contains("***REDACTED***"), "{shown}");
        assert!(shown.contains("visible"), "{shown}");
    }

    #[test]
    fn config_auth_exactly_one_path() {
        let no_key = OpenClawConfig::parse(&json!({"url": "ws://127.0.0.1:18789"}));
        assert!(matches!(no_key, Err(AdapterError::Config(_))), "{no_key:?}");
        let both = OpenClawConfig::parse(&json!({
            "url": "ws://127.0.0.1:18789",
            "devicePrivateKeyPem": test_pem(3),
            "disableDeviceAuth": true,
        }));
        assert!(matches!(both, Err(AdapterError::Config(_))), "{both:?}");
        assert!(
            OpenClawConfig::parse(&json!({
                "url": "ws://127.0.0.1:18789", "disableDeviceAuth": true
            }))
            .is_ok()
        );
        assert!(
            OpenClawConfig::parse(&json!({
                "url": "ws://127.0.0.1:18789", "devicePrivateKeyPem": "garbage"
            }))
            .is_err()
        );
    }

    #[test]
    fn config_url_rules() {
        let base = |url: &str| json!({"url": url, "disableDeviceAuth": true});
        assert!(OpenClawConfig::parse(&base("ws://127.0.0.1:18789")).is_ok());
        assert!(OpenClawConfig::parse(&base("ws://localhost:18789")).is_ok());
        assert!(OpenClawConfig::parse(&base("wss://example.com:18789")).is_ok());
        assert!(matches!(
            OpenClawConfig::parse(&base("ws://example.com:18789")),
            Err(AdapterError::Config(_))
        ));
        assert!(OpenClawConfig::parse(&base("http://127.0.0.1:18789")).is_err());
        assert!(OpenClawConfig::parse(&base("://nonsense")).is_err());
        assert!(OpenClawConfig::parse(&base("ws://")).is_err());
        // Missing url is allowed at construction (execute errors).
        assert!(OpenClawConfig::parse(&json!({"disableDeviceAuth": true})).is_ok());
    }

    #[test]
    fn config_session_key_and_scalars() {
        let cfg = OpenClawConfig::parse(&json!({"disableDeviceAuth": true})).unwrap();
        assert_eq!(cfg.session_key(), "default");
        let cfg = OpenClawConfig::parse(&json!({
            "disableDeviceAuth": true, "sessionKey": "  mine  ",
            "waitTimeoutMs": 2500.7, "scopes": "x, y,,z"
        }))
        .unwrap();
        assert_eq!(cfg.session_key(), "mine");
        assert_eq!(cfg.wait_timeout_ms, Some(2500));
        assert_eq!(cfg.scopes, vec!["x", "y", "z"]);
        let cfg = OpenClawConfig::parse(&json!({
            "disableDeviceAuth": true, "waitTimeoutMs": "3000",
            "scopes": ["a", " b ", ""]
        }))
        .unwrap();
        assert_eq!(cfg.wait_timeout_ms, Some(3000));
        assert_eq!(cfg.scopes, vec!["a", "b"]);
        let cfg = OpenClawConfig::parse(&json!({
            "disableDeviceAuth": true, "waitTimeoutMs": "abc"
        }))
        .unwrap();
        assert_eq!(cfg.wait_timeout_ms, None);
        assert_eq!(cfg.scopes, vec!["operator.admin"]);
        assert!(
            OpenClawConfig::parse(&json!({
                "disableDeviceAuth": "yes"
            }))
            .is_err()
        );
    }

    #[test]
    fn agent_params_template_rules() {
        let cfg = OpenClawConfig::parse(&json!({
            "disableDeviceAuth": true,
            "agentId": "agent-9",
            "payloadTemplate": {"text": "drop", "paperclip": {"x": 1}, "timeout": "soon", "custom": 1}
        }))
        .unwrap();
        let params = build_agent_params(&cfg, "prompt text", "run-1", 1234);
        let obj = params.as_object().unwrap();
        assert!(!obj.contains_key("text"));
        assert!(!obj.contains_key("paperclip"));
        assert_eq!(obj["timeout"], 1234);
        assert_eq!(obj["custom"], 1);
        assert_eq!(obj["message"], "prompt text");
        assert_eq!(obj["sessionKey"], "default");
        assert_eq!(obj["idempotencyKey"], "run-1");
        assert_eq!(obj["agentId"], "agent-9");
        let cfg = OpenClawConfig::parse(&json!({
            "disableDeviceAuth": true,
            "payloadTemplate": {"timeout": 99, "agentId": "tpl-agent"}
        }))
        .unwrap();
        let params = build_agent_params(&cfg, "p", "r", 1234);
        assert_eq!(params["timeout"], 99);
        assert_eq!(params["agentId"], "tpl-agent");
    }

    #[test]
    fn assistant_chunk_rules() {
        let obj = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            read_assistant_chunk(&obj(json!({"delta": " ", "text": "Hello "}))),
            Some(" ".to_owned())
        );
        assert_eq!(
            read_assistant_chunk(&obj(json!({"delta": "", "text": " hi "}))),
            Some("hi".to_owned())
        );
        assert_eq!(
            read_assistant_chunk(&obj(json!({"delta": 5, "text": "fallback"}))),
            Some("fallback".to_owned())
        );
        assert_eq!(read_assistant_chunk(&obj(json!({}))), None);
    }

    #[test]
    fn usage_extraction_rules() {
        let accepted = json!({"result": {"meta": {"agentMeta": {
            "usage": {"inputTokens": 10, "output": 5, "cacheRead": 2},
            "costUsd": 0.5, "provider": "prov", "model": "model-1"
        }}}});
        let u = extract_usage(&accepted, None, true).expect("usage");
        assert_eq!(u.input_tokens, Some(10));
        assert_eq!(u.output_tokens, Some(5));
        assert_eq!(u.cached_input_tokens, Some(2));
        assert_eq!(u.cost_usd, Some(0.5));
        assert_eq!(u.provider, "prov");
        assert_eq!(u.model.as_deref(), Some("model-1"));
        // merged usage fallback + cost only
        let accepted2 = json!({"meta": {"usage": {"inputTokens": 3}}});
        let latest = json!({"meta": {"costUsd": 1.5}});
        let u2 = extract_usage(&accepted2, Some(&latest), false).expect("usage2");
        assert_eq!(u2.input_tokens, Some(3));
        assert_eq!(u2.cost_usd, Some(1.5));
        assert_eq!(u2.provider, "openclaw");
        assert!(extract_usage(&json!({"status": "ok"}), None, true).is_none());
    }

    #[tokio::test]
    async fn guard_gateway_rules() {
        let meta = reqwest::Url::parse("wss://169.254.169.254:443").unwrap();
        assert!(matches!(
            guard_gateway_url(&meta, true).await,
            Err(AdapterError::SsrfBlocked(_))
        ));
        let private = reqwest::Url::parse("wss://10.0.0.1:443").unwrap();
        assert!(matches!(
            guard_gateway_url(&private, false).await,
            Err(AdapterError::SsrfBlocked(_))
        ));
        assert!(guard_gateway_url(&private, true).await.is_ok());
        let loopback = reqwest::Url::parse("ws://127.0.0.1:18789").unwrap();
        assert!(guard_gateway_url(&loopback, false).await.is_ok());
        let localhost = reqwest::Url::parse("ws://localhost:18789").unwrap();
        assert!(guard_gateway_url(&localhost, false).await.is_ok());
    }

    #[tokio::test]
    async fn probe_shape_only() {
        let adapter = OpenClawGatewayAdapter::new(json!({
            "url": "ws://127.0.0.1:18789", "disableDeviceAuth": true
        }))
        .unwrap();
        assert_eq!(adapter.type_id(), "openclaw_gateway");
        let ctx = test_ctx(json!({}), "");
        let ok = adapter.probe(&ctx).await.expect("probe");
        assert_eq!(ok.details["sessionKey"], "default");
        assert_eq!(ok.details["deviceAuth"], false);
        let missing = OpenClawGatewayAdapter::new(json!({"disableDeviceAuth": true})).unwrap();
        assert!(matches!(
            missing.probe(&ctx).await,
            Err(AdapterError::Config(_))
        ));
    }

    // -- loopback stub scenarios (contract section 6.5/6.6) -----------------

    #[derive(Default)]
    struct StubCapture {
        order: Vec<String>,
        connect_params: Option<Value>,
        agent_params: Option<Value>,
        wait_params: Option<Value>,
        device_verified: Option<bool>,
        device_id_matches: Option<bool>,
        closed: bool,
    }

    struct StubScript {
        assistant: Vec<(String, String)>,
        wrong_run_delta: Option<String>,
        lifecycle_error: Option<String>,
        agent_payload: Value,
        wait_payload: Option<Value>,
        hang_agent: bool,
    }

    fn verify_device_stub(params: &Value) -> (bool, bool) {
        let device = &params["device"];
        let Ok(pub_raw) = URL_SAFE_NO_PAD.decode(device["publicKey"].as_str().unwrap_or_default())
        else {
            return (false, false);
        };
        let mut hex = String::new();
        for b in Sha256::digest(&pub_raw) {
            hex.push_str(&format!("{b:02x}"));
        }
        let id_matches = hex == device["id"].as_str().unwrap_or_default();
        let scopes = params["scopes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        let signed_at = device["signedAt"].to_string();
        let payload = [
            "v3",
            device["id"].as_str().unwrap_or_default(),
            params["client"]["id"].as_str().unwrap_or_default(),
            params["client"]["mode"].as_str().unwrap_or_default(),
            params["role"].as_str().unwrap_or_default(),
            &scopes,
            &signed_at,
            "",
            device["nonce"].as_str().unwrap_or_default(),
            params["client"]["platform"].as_str().unwrap_or_default(),
            params["client"]["deviceFamily"]
                .as_str()
                .unwrap_or_default(),
        ]
        .join("|");
        if pub_raw.len() != 32 {
            return (false, id_matches);
        }
        let mut pub_bytes = [0u8; 32];
        pub_bytes.copy_from_slice(&pub_raw);
        let Ok(sig_raw) = URL_SAFE_NO_PAD.decode(device["signature"].as_str().unwrap_or_default())
        else {
            return (false, id_matches);
        };
        if sig_raw.len() != 64 {
            return (false, id_matches);
        }
        let mut sig_bytes = [0u8; 64];
        sig_bytes.copy_from_slice(&sig_raw);
        let verified = VerifyingKey::from_bytes(&pub_bytes)
            .map(|vk| {
                vk.verify(payload.as_bytes(), &Signature::from_bytes(&sig_bytes))
                    .is_ok()
            })
            .unwrap_or(false);
        (verified, id_matches)
    }

    async fn spawn_stub(
        script: StubScript,
    ) -> (String, Arc<Mutex<StubCapture>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let capture = Arc::new(Mutex::new(StubCapture::default()));
        let cap2 = Arc::clone(&capture);
        let handle = tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(tcp).await else {
                return;
            };
            let challenge = json!({
                "type": "event", "event": "connect.challenge",
                "payload": {"nonce": "test-nonce"}
            })
            .to_string();
            if ws.send(Message::Text(challenge.into())).await.is_err() {
                let mut c = cap2.lock().await;
                c.closed = true;
                return;
            }
            while let Some(item) = ws.next().await {
                let Ok(Message::Text(text)) = item else {
                    break;
                };
                let Ok(req) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let method = req["method"].as_str().unwrap_or("").to_owned();
                let id = req["id"].clone();
                {
                    let mut c = cap2.lock().await;
                    c.order.push(method.clone());
                    match method.as_str() {
                        "connect" => c.connect_params = Some(req["params"].clone()),
                        "agent" => c.agent_params = Some(req["params"].clone()),
                        "agent.wait" => c.wait_params = Some(req["params"].clone()),
                        _ => {}
                    }
                }
                let reply = |payload: Value| {
                    json!({"type": "res", "id": id, "ok": true, "payload": payload}).to_string()
                };
                match method.as_str() {
                    "connect" => {
                        let params = req["params"].clone();
                        if params.get("device").is_some() {
                            let (verified, id_matches) = verify_device_stub(&params);
                            let mut c = cap2.lock().await;
                            c.device_verified = Some(verified);
                            c.device_id_matches = Some(id_matches);
                        }
                        if ws
                            .send(Message::Text(reply(json!({"protocol": 4})).into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    "agent" => {
                        if script.hang_agent {
                            continue;
                        }
                        for (i, (rid, delta)) in script.assistant.iter().enumerate() {
                            if i == 1
                                && let Some(wrong) = &script.wrong_run_delta
                            {
                                let ev = json!({
                                    "type": "event", "event": "agent",
                                    "payload": {"runId": "other-run", "stream": "assistant", "data": {"delta": wrong}}
                                })
                                .to_string();
                                let _ = ws.send(Message::Text(ev.into())).await;
                            }
                            let ev = json!({
                                "type": "event", "event": "agent",
                                "payload": {"runId": rid, "stream": "assistant", "data": {"delta": delta}}
                            })
                            .to_string();
                            if ws.send(Message::Text(ev.into())).await.is_err() {
                                break;
                            }
                        }
                        if let Some(err) = &script.lifecycle_error {
                            let ev = json!({
                                "type": "event", "event": "agent",
                                "payload": {"runId": run_id_str(), "stream": "lifecycle", "data": {"phase": "error", "error": err}}
                            })
                            .to_string();
                            let _ = ws.send(Message::Text(ev.into())).await;
                        }
                        if ws
                            .send(Message::Text(reply(script.agent_payload.clone()).into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    "agent.wait" => match &script.wait_payload {
                        Some(payload) => {
                            if ws
                                .send(Message::Text(reply(payload.clone()).into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        None => continue,
                    },
                    _ => {}
                }
            }
            cap2.lock().await.closed = true;
        });
        (format!("ws://{addr}"), capture, handle)
    }

    async fn collect(
        adapter: &OpenClawGatewayAdapter,
        ctx: ExecCtx,
    ) -> (Result<crate::ExecResult, AdapterError>, Vec<AdapterEvent>) {
        let (tx, mut rx) = mpsc::channel::<AdapterEvent>(64);
        let collected = Arc::new(Mutex::new(Vec::<AdapterEvent>::new()));
        let c2 = Arc::clone(&collected);
        let collector = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                c2.lock().await.push(ev);
            }
        });
        let result = adapter.execute(&ctx, tx).await;
        if tokio::time::timeout(Duration::from_secs(5), collector)
            .await
            .is_err()
        {
            // Reader tasks are torn down at settle; abort a straggler.
        }
        (result, collected.lock().await.clone())
    }

    async fn wait_for<F: Fn(&StubCapture) -> bool>(capture: &Arc<Mutex<StubCapture>>, f: F) {
        for _ in 0..500 {
            {
                let guard = capture.lock().await;
                if f(&guard) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("stub condition not reached");
    }

    #[tokio::test]
    async fn happy_path_device_auth_signature_verified_by_stub() {
        let rid = run_id_str();
        let (url, capture, stub) = spawn_stub(StubScript {
            assistant: vec![
                (rid.clone(), "Hello".into()),
                (rid.clone(), " ".into()),
                (rid.clone(), "world".into()),
            ],
            wrong_run_delta: Some("IGNORE".into()),
            lifecycle_error: None,
            agent_payload: json!({"status": "accepted", "runId": "remote-run-1"}),
            wait_payload: Some(json!({
                "status": "ok",
                "result": {"meta": {"agentMeta": {
                    "usage": {"inputTokens": 10, "outputTokens": 5, "cachedInputTokens": 2},
                    "provider": "openclaw", "model": "test-model", "costUsd": 0.25
                }}}
            })),
            hang_agent: false,
        })
        .await;
        let adapter = OpenClawGatewayAdapter::new(json!({
            "url": url, "devicePrivateKeyPem": test_pem(21), "timeoutSec": 30
        }))
        .unwrap();
        let ctx = test_ctx(json!({}), "do the thing");
        let (result, events) = collect(&adapter, ctx).await;
        let result = result.expect("execute ok");
        assert_eq!(result.exit_code, Some(0), "{result:?}");
        assert_eq!(result.error, None);
        assert_eq!(result.stdout_tail, "Hello world");
        let cap = capture.lock().await;
        assert_eq!(cap.order, vec!["connect", "agent", "agent.wait"]);
        assert_eq!(cap.device_verified, Some(true));
        assert_eq!(cap.device_id_matches, Some(true));
        let connect = cap.connect_params.clone().expect("connect params");
        assert_eq!(connect["device"]["nonce"], "test-nonce");
        assert!(connect["device"]["signedAt"].is_number());
        let agent = cap.agent_params.clone().expect("agent params");
        assert_eq!(agent["message"], "do the thing");
        assert_eq!(agent["sessionKey"], "default");
        assert_eq!(agent["idempotencyKey"], rid);
        drop(cap);
        // Dispatched strictly before the first Log; Usage terminal.
        let dispatched_at = events
            .iter()
            .position(|e| matches!(e, AdapterEvent::Dispatched))
            .expect("dispatched");
        let first_log_at = events
            .iter()
            .position(|e| matches!(e, AdapterEvent::Log { .. }))
            .expect("log");
        assert!(dispatched_at < first_log_at, "{events:?}");
        assert!(matches!(events[0], AdapterEvent::Meta(_)));
        let usage = events
            .iter()
            .find_map(|e| match e {
                AdapterEvent::Usage(v) => Some(v.clone()),
                _ => None,
            })
            .expect("usage event");
        assert_eq!(usage["inputTokens"], 10);
        assert_eq!(usage["outputTokens"], 5);
        assert_eq!(usage["cachedInputTokens"], 2);
        assert_eq!(usage["costUsd"], 0.25);
        assert_eq!(usage["amountSubCents"], 250_000_000);
        assert_eq!(usage["model"], "test-model");
        let _ = tokio::time::timeout(Duration::from_secs(5), stub).await;
    }

    #[tokio::test]
    async fn disable_device_auth_sends_no_device_object() {
        let rid = run_id_str();
        let (url, capture, stub) = spawn_stub(StubScript {
            assistant: vec![(rid, "hi".into())],
            wrong_run_delta: None,
            lifecycle_error: None,
            agent_payload: json!({"status": "ok", "runId": "r1", "result": {"text": "hi"}}),
            wait_payload: None,
            hang_agent: false,
        })
        .await;
        let adapter = OpenClawGatewayAdapter::new(json!({
            "url": url, "disableDeviceAuth": true, "timeoutSec": 30
        }))
        .unwrap();
        let (result, _events) = collect(&adapter, test_ctx(json!({}), "ping")).await;
        let result = result.expect("execute ok");
        assert_eq!(result.exit_code, Some(0), "{result:?}");
        assert_eq!(result.stdout_tail, "hi");
        let cap = capture.lock().await;
        assert_eq!(cap.order, vec!["connect", "agent"]);
        let connect = cap.connect_params.clone().expect("connect params");
        assert!(connect.get("device").is_none(), "{connect}");
        assert_eq!(cap.device_verified, None);
        drop(cap);
        let _ = tokio::time::timeout(Duration::from_secs(5), stub).await;
    }

    #[tokio::test]
    async fn lifecycle_error_event_settles_with_error_text() {
        let rid = run_id_str();
        let (url, _capture, stub) = spawn_stub(StubScript {
            assistant: vec![(rid, "part".into())],
            wrong_run_delta: None,
            lifecycle_error: Some("boom failure".into()),
            agent_payload: json!({"status": "accepted", "runId": "remote-run-1"}),
            wait_payload: Some(json!({"status": "error"})),
            hang_agent: false,
        })
        .await;
        let adapter = OpenClawGatewayAdapter::new(json!({
            "url": url, "disableDeviceAuth": true, "timeoutSec": 30
        }))
        .unwrap();
        let (result, _events) = collect(&adapter, test_ctx(json!({}), "ping")).await;
        let result = result.expect("execute ok");
        assert_eq!(result.exit_code, Some(1), "{result:?}");
        assert_eq!(result.error.as_deref(), Some("boom failure"));
        assert!(!result.timed_out);
        let _ = tokio::time::timeout(Duration::from_secs(5), stub).await;
    }

    #[tokio::test]
    async fn overall_timeout_settles_timed_out() {
        let (url, _capture, stub) = spawn_stub(StubScript {
            assistant: vec![],
            wrong_run_delta: None,
            lifecycle_error: None,
            agent_payload: json!({"status": "accepted", "runId": "remote-run-1"}),
            wait_payload: None,
            hang_agent: true,
        })
        .await;
        let adapter = OpenClawGatewayAdapter::new(json!({
            "url": url, "disableDeviceAuth": true, "timeoutSec": 1
        }))
        .unwrap();
        let (result, _events) = collect(&adapter, test_ctx(json!({}), "ping")).await;
        let result = result.expect("execute ok");
        assert!(result.timed_out, "{result:?}");
        assert_eq!(result.exit_code, Some(1));
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("timed out")
                || result
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("timeout"),
            "{result:?}"
        );
        let _ = tokio::time::timeout(Duration::from_secs(5), stub).await;
    }

    #[tokio::test]
    async fn cancellation_mid_wait_closes_socket_and_settles_cancelled() {
        let (url, capture, stub) = spawn_stub(StubScript {
            assistant: vec![],
            wrong_run_delta: None,
            lifecycle_error: None,
            agent_payload: json!({"status": "accepted", "runId": "remote-run-1"}),
            wait_payload: None,
            hang_agent: false,
        })
        .await;
        let adapter = OpenClawGatewayAdapter::new(json!({
            "url": url, "disableDeviceAuth": true, "timeoutSec": 30
        }))
        .unwrap();
        let ctx = test_ctx(json!({}), "ping");
        let token = ctx.cancellation.clone();
        let (tx, _rx) = mpsc::channel::<AdapterEvent>(64);
        let handle = tokio::spawn(async move { adapter.execute(&ctx, tx).await });
        wait_for(&capture, |c| c.order.iter().any(|m| m == "agent.wait")).await;
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("execute finished")
            .expect("join ok")
            .expect("execute ok");
        assert_eq!(result.error.as_deref(), Some("cancelled"), "{result:?}");
        assert!(!result.timed_out);
        wait_for(&capture, |c| c.closed).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), stub).await;
    }

    #[tokio::test]
    async fn connect_refused_retried_once_then_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let adapter = OpenClawGatewayAdapter::new(json!({
            "url": format!("ws://{addr}"), "disableDeviceAuth": true, "timeoutSec": 10
        }))
        .unwrap();
        let (result, events) = collect(&adapter, test_ctx(json!({}), "ping")).await;
        let result = result.expect("execute ok");
        assert_eq!(result.exit_code, Some(1), "{result:?}");
        assert!(!result.timed_out);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("gateway connect failed"),
            "{result:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, AdapterEvent::Dispatched)),
            "{events:?}"
        );
    }
}
