//! Phase 40 DL-D production GitHub HTTP reader (E40-1..6,
//! E40-13/14 HC side, E40-16 factory) plus the Phase 41
//! per-operation channel (E41-1/E41-2): `HttpGitHubRead`
//! implements `GitHubRead` over a hardened `reqwest::Client`
//! against an operator-configured API base URL. Identity
//! (limiter company/caller keys, resolved connection/grant
//! ids) is bound at construction via `new_with_shared` by
//! the resolver (`skill_github_auth`); the legacy `new()`
//! keeps the slot/test shape under the honest
//! `("", "board:deployment")` bucket with its own fresh
//! client+limiter. Upstream bodies:
//! `skill-source-github-access.ts:78-142`,
//! `skill-source-scan-limit.ts`, `github-skill-source.ts`.
//! Recorded divergences are pinned in
//! `docs/plans/2026-12-09-phase40-contract.md` section 1 and
//! `docs/plans/2026-12-09-phase41-contract.md` section 1.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{StatusCode, Url};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::github_renewal::Refused;
use super::skill_git_snapshot::{GitSnapshotOpenOptions, open_git_skill_snapshot};
use super::skill_scan::{
    AccountList, GitHubRead, GitSkillSnapshot, OpenSnapshotInput, ScanError, ScannedSkillSource,
    SharedScanPermit, SkillScanReaders, SkillSourceScanLimiter, SnapshotOptions, TreeEntry,
    create_skill_source_scan_limiter, decode_uri_component, encode_uri_component,
    throw_if_cancelled,
};

/// Success-body cap (E40-3): repo/commit payloads are small;
/// upstream `response.json()` is uncapped (recorded hardening).
pub const GITHUB_API_BODY_CAP: usize = 8 * 1024 * 1024;

const MSG_INVALID_PATH: &str = "Invalid GitHub repository request.";
const MSG_LIMITED: &str = "GitHub request limit reached. Try again after the limit resets or use another GitHub connection.";
pub(crate) const MSG_REF_UNAVAILABLE: &str = "The tracked GitHub branch or revision is unavailable. Use the repository’s default branch or update its configured ref.";
const MSG_NOT_FOUND: &str =
    "Repository, branch, or file is unavailable. Check the URL and GitHub repository access.";
pub(crate) const MSG_DENIED: &str =
    "GitHub denied repository access. Reconnect GitHub or choose an authorized connection.";
const MSG_GENERIC: &str = "GitHub could not complete the read. Try again.";
pub(crate) const MSG_PROVIDER_FAILED: &str = "GitHub request failed. Try again.";

fn unix_time_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn provider_error() -> ScanError {
    ScanError::Provider(MSG_PROVIDER_FAILED.to_string())
}

pub type LimiterClock = fn() -> u64;

/// Process-wide HTTP client + scan limiter shared by every
/// per-operation reader (E41-2, upstream singleton shape).
/// Built once by the production factory sibling and cloned
/// per operation so limiter counts never fragment per
/// request; the shared limiter is the cross-instance
/// concurrency bound (E41-1 caveat).
#[derive(Clone)]
pub struct SharedGitHubDeps {
    pub client: reqwest::Client,
    pub limiter: Arc<SkillSourceScanLimiter<LimiterClock>>,
    /// Where people sign in, for renewing that. `None` when it is not known.
    pub web_base: Option<String>,
    pub refused: Refused,
}

impl SharedGitHubDeps {
    /// Builds the hardened client (E40-1: no redirects, no
    /// proxy, 30s whole-exchange timeout) plus a fresh
    /// limiter. Client-build failure (TLS misconfig only)
    /// panics with a static message (E40-16).
    pub fn new() -> Self {
        SharedGitHubDeps {
            client: build_http_client(),
            limiter: Arc::new(create_skill_source_scan_limiter(unix_time_millis)),
            web_base: None,
            refused: Refused::default(),
        }
    }
}

impl SharedGitHubDeps {
    /// The same, for work that takes nothing from the limits of skill scans.
    pub(crate) fn apart(&self) -> Self {
        Self {
            limiter: Arc::new(create_skill_source_scan_limiter(unix_time_millis)),
            ..self.clone()
        }
    }
}

impl Default for SharedGitHubDeps {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedGitHubDeps {
    /// Bounded anonymous public GitHub detail lookup (W2-05):
    /// fixed `api.github.com` host only (no redirects/proxy via
    /// the shared client), 3-second per-request timeout, 1 MiB
    /// decoded-body cap, and a limiter permit held through the
    /// body read. Every failure — validation, permit,
    /// transport, status, oversize, malformed JSON — is `None`.
    pub async fn read_public_work_product_details(
        &self,
        company_id: Uuid,
        caller_id: &str,
        owner: &str,
        repo: &str,
        kind: &str,
        reference: &str,
    ) -> Option<Value> {
        let (leaf, reference_text) = match kind {
            "pull_request" => {
                if !valid_owner_repo_segment(owner) || !valid_owner_repo_segment(repo) {
                    return None;
                }
                let number = parse_safe_positive_decimal(reference)?;
                ("pulls", number.to_string())
            }
            "commit" => {
                if !valid_owner_repo_segment(owner) || !valid_owner_repo_segment(repo) {
                    return None;
                }
                let len = reference.chars().count();
                if !(7..=40).contains(&len) || !reference.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                ("commits", reference.to_ascii_lowercase())
            }
            _ => return None,
        };
        let mut url = Url::parse("https://api.github.com").ok()?;
        {
            let mut segments = url.path_segments_mut().ok()?;
            segments
                .push("repos")
                .push(owner)
                .push(repo)
                .push(leaf)
                .push(&reference_text);
        }
        let _permit = self
            .limiter
            .acquire(&company_id.to_string(), caller_id)
            .ok()?;
        let mut response = self
            .client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "paperclip-work-product-resolver")
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        const CAP: usize = 1024 * 1024;
        let mut body: Vec<u8> = Vec::new();
        loop {
            let chunk = response.chunk().await.ok()?;
            match chunk {
                Some(bytes) => {
                    if bytes.len() > CAP - body.len() {
                        return None;
                    }
                    body.extend_from_slice(&bytes);
                }
                None => break,
            }
        }
        let value: Value = serde_json::from_slice(&body).ok()?;
        if value.is_object() { Some(value) } else { None }
    }
}

fn parse_safe_positive_decimal(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: i64 = text.parse().ok()?;
    if (1..=9_007_199_254_740_991).contains(&value) {
        Some(value)
    } else {
        None
    }
}

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        // The API of GitHub answers 403 without one.
        .user_agent("Paperclip")
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        // Below the whole time, so that it shows when nothing was sent.
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("failed to build GitHub HTTP client")
}

/// Validates the operator-configured base (hexe DL-D audit
/// harvest): parseable, host present, no userinfo/query/
/// fragment; HTTPS required when a token is present except
/// on literal loopback addresses (test stubs). Invalid =>
/// `None`, and every request then fails closed as a
/// provider error (never a boot panic, never a request).
fn validated_base_url(raw: &str, authenticated: bool) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let loopback = url
        .host_str()?
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|address| address.is_loopback());
    match url.scheme() {
        "https" => Some(url),
        "http" if !authenticated || loopback => Some(url),
        _ => None,
    }
}

fn normalize_token(token: Option<String>) -> Option<String> {
    token.and_then(|t| {
        let t = t.trim().to_string();
        if t.is_empty() { None } else { Some(t) }
    })
}

/// Production `GitHubRead` (E40-1): injection-only
/// construction — no env reads in this module. The base URL
/// is operator configuration, never request input; the token
/// is never logged, formatted, or surfaced in errors.
/// Phase 41 (E41-1): limiter keys and the resolved
/// connection/grant ids are bound at construction (per-
/// operation instances via `new_with_shared`), so
/// `with_scan` and standalone `open_snapshot` acquire under
/// the stored true keys and the trait getters stamp the
/// RESOLVED connection — no trait signature change.
pub struct HttpGitHubRead {
    base_url: Option<Url>,
    token: Option<String>,
    client: reqwest::Client,
    limiter: Arc<SkillSourceScanLimiter<LimiterClock>>,
    limiter_company_id: String,
    limiter_caller_id: String,
    connection_id: Option<String>,
    grant_id: Option<String>,
    /// When its sign-in was last renewed.
    refreshed_at: Option<String>,
    refused: Refused,
}

impl std::fmt::Debug for HttpGitHubRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpGitHubRead")
            .field("base_url_valid", &self.base_url.is_some())
            .field("token_present", &self.token.is_some())
            .field("client", &"<reqwest::Client>")
            .field("limiter_company_id", &self.limiter_company_id)
            .field("limiter_caller_id", &self.limiter_caller_id)
            .field("connection_id", &self.connection_id)
            .field("grant_id_present", &self.grant_id.is_some())
            .finish()
    }
}

impl HttpGitHubRead {
    /// Legacy slot/test constructor (E41-2): delegates to
    /// `new_with_shared` with the honest deployment bucket
    /// keys `("", "board:deployment")`, no resolved ids, and
    /// OWN fresh shared deps. Resolved per-operation readers
    /// never use the empty-company bucket.
    pub fn new(base_url: String, token: Option<String>) -> Self {
        Self::new_with_shared(
            base_url,
            token,
            None,
            None,
            String::new(),
            "board:deployment".to_string(),
            SharedGitHubDeps::new(),
        )
    }

    /// Per-operation constructor (E41-1/E41-2): binds the
    /// resolved connection/grant ids and the true limiter
    /// keys at construction over caller-built shared deps.
    /// `token` is the RAW credential value (the HTTP arm
    /// adds the `Bearer` prefix on the wire; the git arm
    /// receives it raw).
    pub fn new_with_shared(
        base_url: String,
        token: Option<String>,
        connection_id: Option<String>,
        grant_id: Option<String>,
        limiter_company_id: String,
        limiter_caller_id: String,
        shared: SharedGitHubDeps,
    ) -> Self {
        let token = normalize_token(token);
        HttpGitHubRead {
            base_url: validated_base_url(&base_url, token.is_some()),
            token,
            client: shared.client,
            limiter: shared.limiter,
            limiter_company_id,
            limiter_caller_id,
            connection_id,
            grant_id,
            refreshed_at: None,
            refused: shared.refused,
        }
    }

    /// With a sign-in as it was renewed then, which is noted when GitHub
    /// refuses it.
    pub(crate) fn renewed_at(mut self, refreshed_at: Option<String>) -> Self {
        self.refreshed_at = refreshed_at;
        self
    }

    fn acquire_stored(&self) -> Result<SharedScanPermit<LimiterClock>, ScanError> {
        Ok(Arc::new(Mutex::new(self.limiter.acquire(
            &self.limiter_company_id,
            &self.limiter_caller_id,
        )?)))
    }

    fn scoped_permit(&self) -> Option<SharedScanPermit<LimiterClock>> {
        ACTIVE_SCAN
            .try_with(|scan| scan.matches(self).then(|| Arc::clone(&scan.permit)))
            .ok()
            .flatten()
    }

    /// Read one address, encoded already, and say whether a page follows.
    async fn get(
        &self,
        encoded_path: &str,
        query: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(Value, bool), ScanError> {
        throw_if_cancelled(cancel)?;
        let _probe_permit = match self.scoped_permit() {
            Some(permit) => permit,
            None => self.acquire_stored()?,
        };
        let mut url = self.base_url.clone().ok_or_else(provider_error)?;
        let base_path = url.path().strip_suffix('/').unwrap_or(url.path());
        url.set_path(&format!("{base_path}{encoded_path}"));
        url.set_query(query);
        let mut request = self
            .client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &self.token {
            let mut authorization =
                HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| provider_error())?;
            authorization.set_sensitive(true);
            request = request.header(AUTHORIZATION, authorization);
        }
        // The send races cancellation (E40-3); the 30s client
        // timeout bounds the whole exchange. Transport error
        // text is never surfaced (it can embed the URL).
        let mut response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ScanError::Cancelled),
            r = request.send() => match r {
                Ok(r) => r,
                Err(_) => return Err(provider_error()),
            },
        };
        let status = response.status();
        if !status.is_success() {
            if status == StatusCode::UNAUTHORIZED
                && let Some(grant_id) = &self.grant_id
            {
                self.refused.note(grant_id, self.refreshed_at.as_deref());
            }
            return Err(status_error(status, encoded_path, response.headers()));
        }
        let next = has_next(response.headers());
        let mut body: Vec<u8> = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ScanError::Cancelled),
                c = response.chunk() => c,
            };
            match chunk {
                Ok(Some(bytes)) => {
                    if bytes.len() > GITHUB_API_BODY_CAP - body.len() {
                        return Err(provider_error());
                    }
                    body.extend_from_slice(&bytes);
                }
                Ok(None) => break,
                Err(_) => return Err(provider_error()),
            }
        }
        let value = serde_json::from_slice(&body).map_err(|_| provider_error())?;
        Ok((value, next))
    }
}

/// Take the page of a list off an address: `per_page=100&page=1`. Any other
/// question mark belongs to a name, and is encoded with it.
fn split_page(api_path: &str) -> (&str, Option<&str>) {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let is_page = |query: &str| {
        let parts = query
            .strip_prefix("per_page=")
            .and_then(|rest| rest.split_once("&page="));
        parts.is_some_and(|(size, page)| number(size) && number(page))
    };
    match api_path.split_once('?') {
        Some((path, query)) if is_page(query) => (path, Some(query)),
        _ => (api_path, None),
    }
}

/// Whether GitHub says that another page follows.
fn has_next(headers: &HeaderMap) -> bool {
    let links = header_str(headers, "link").unwrap_or_default();
    links.split(',').any(|link| {
        let mut parts = link.split(';').skip(1);
        parts.any(|part| part.trim() == "rel=\"next\"")
    })
}

/// E40-2 path guard + per-segment decode-then-encode. Raw
/// decoded interpolation into a URL is forbidden; `.`/`..`
/// decoded segments and a bad owner/repo charset reject
/// BEFORE any request (reqwest `Url` dot-segment
/// normalization must never see one).
fn encode_api_path(api_path: &str) -> Result<String, ScanError> {
    let invalid = || ScanError::Unprocessable(MSG_INVALID_PATH.to_string());
    if !api_path.starts_with("/repos/") || api_path.contains("://") || api_path.starts_with("//") {
        return Err(invalid());
    }
    let mut decoded: Vec<String> = Vec::new();
    for segment in api_path.split('/') {
        let d = decode_uri_component(segment).ok_or_else(invalid)?;
        if d == "." || d == ".." {
            return Err(invalid());
        }
        decoded.push(d);
    }
    if let Some(owner) = decoded.get(2)
        && !valid_owner_repo_segment(owner)
    {
        return Err(invalid());
    }
    if let Some(repo) = decoded.get(3)
        && !valid_owner_repo_segment(repo)
    {
        return Err(invalid());
    }
    Ok(decoded
        .iter()
        .map(|s| encode_uri_component(s))
        .collect::<Vec<_>>()
        .join("/"))
}

/// DB-owner charset (`[A-Za-z0-9_.-]+`, not `.`/`..`).
pub(crate) fn valid_owner_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Upstream 422-commits regex
/// `^/repos/[^/]+/[^/]+/commits/[^/]+$`, tested against the
/// ENCODED wire path (E40-4).
fn is_commits_ref_path(encoded_path: &str) -> bool {
    let Some(rest) = encoded_path.strip_prefix("/repos/") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    parts.len() == 4
        && !parts[0].is_empty()
        && !parts[1].is_empty()
        && parts[2] == "commits"
        && !parts[3].is_empty()
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// E40-5 upstream inline retry semantics: `retry-after`
/// digits -> seconds x1000; else HTTP-date - now (parse
/// failure falls through); else `x-ratelimit-reset` epoch
/// seconds x1000 - now. Attach only when finite and > 0;
/// otherwise the limiter-minute default of 60s. No 24h cap
/// (the catalog-helper divergence stays out of the scan path).
fn retry_after_seconds(headers: &HeaderMap, now_ms: u64) -> u64 {
    const DEFAULT_SECONDS: u64 = 60;
    let retry_after = header_str(headers, "retry-after");
    let retry_ms: Option<i128> = match retry_after {
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => v
            .parse::<u64>()
            .ok()
            .map(|s| (s as i128).saturating_mul(1000)),
        Some(v) => parse_http_date_ms(v).map(|ms| ms - now_ms as i128),
        None => None,
    };
    let retry_ms = match retry_ms {
        Some(ms) => Some(ms),
        None => header_str(headers, "x-ratelimit-reset")
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|s| s * 1000.0)
            .filter(|ms| ms.is_finite())
            .map(|ms| (ms as i128).saturating_sub(now_ms as i128)),
    };
    match retry_ms {
        Some(ms) if ms > 0 => u64::try_from(1 + (ms - 1) / 1000).unwrap_or(u64::MAX),
        _ => DEFAULT_SECONDS,
    }
}

/// Parse IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) to
/// epoch millis without doing arithmetic on
/// provider-controlled fields (hexe DL-D audit harvest:
/// the `time` crate validates ranges and the previously
/// hand-rolled civil-date math could overflow on absurd
/// years); anything else rejects.
fn parse_http_date_ms(value: &str) -> Option<i128> {
    if value.len() != 29 || !value.ends_with(" GMT") {
        return None;
    }
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc2822)
        .ok()
        .map(|date| i128::from(date.unix_timestamp()) * 1000)
}

/// E40-4 status mapping (upstream `:100-114` verbatim
/// messages). Error-response bodies are NEVER read.
/// W3-31 S4: every arm carries the provider status +
/// stable code (+ retry delay when limited) so the
/// fallback loop keys on status like upstream
/// `details.status`.
fn status_error(status: StatusCode, encoded_path: &str, headers: &HeaderMap) -> ScanError {
    let status_u16 = status.as_u16();
    let limited = status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && header_str(headers, "x-ratelimit-remaining") == Some("0"));
    if status == StatusCode::UNPROCESSABLE_ENTITY && is_commits_ref_path(encoded_path) {
        return ScanError::Http {
            status: status_u16,
            code: "skill_source_ref_unavailable".to_string(),
            message: MSG_REF_UNAVAILABLE.to_string(),
            retry_after_ms: None,
        };
    }
    if limited {
        let now_ms = unix_time_millis();
        let seconds = retry_after_seconds(headers, now_ms);
        // retryAfterMs upstream: seconds*1000 (retry-after
        // digit form) or reset-date delta; only when > 0.
        let retry_after_ms = i64::try_from(seconds.saturating_mul(1000))
            .ok()
            .filter(|v| *v > 0);
        return ScanError::Http {
            status: status_u16,
            code: "skill_source_github_rate_limited".to_string(),
            message: MSG_LIMITED.to_string(),
            retry_after_ms,
        };
    }
    if status == StatusCode::NOT_FOUND {
        return ScanError::Http {
            status: status_u16,
            code: "skill_source_github_read_failed".to_string(),
            message: MSG_NOT_FOUND.to_string(),
            retry_after_ms: None,
        };
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return ScanError::Http {
            status: status_u16,
            code: "skill_source_github_read_failed".to_string(),
            message: MSG_DENIED.to_string(),
            retry_after_ms: None,
        };
    }
    ScanError::Http {
        status: status_u16,
        code: "skill_source_github_read_failed".to_string(),
        message: MSG_GENERIC.to_string(),
        retry_after_ms: None,
    }
}

/// A standalone open holds its own scan permit until the
/// snapshot is released or dropped (E40-13 ownsLease shape,
/// executor in `release()` finally position).
struct OwnedPermitSnapshot {
    inner: Arc<dyn GitSkillSnapshot>,
    permit: Mutex<Option<SharedScanPermit<LimiterClock>>>,
}

#[async_trait]
impl GitSkillSnapshot for OwnedPermitSnapshot {
    fn commit_sha(&self) -> &str {
        self.inner.commit_sha()
    }

    fn tree_sha(&self) -> Option<&str> {
        self.inner.tree_sha()
    }

    fn download_bytes(&self) -> Option<u64> {
        self.inner.download_bytes()
    }

    fn entries(&self) -> &[TreeEntry] {
        self.inner.entries()
    }

    fn has_read_blobs(&self) -> bool {
        self.inner.has_read_blobs()
    }

    async fn read_blob(
        &self,
        e: &TreeEntry,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ScanError> {
        self.inner.read_blob(e, cancel).await
    }

    async fn read_large(
        &self,
        e: &TreeEntry,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ScanError> {
        self.inner.read_large(e, cancel).await
    }

    async fn read_blobs(
        &self,
        es: &[TreeEntry],
        cancel: &CancellationToken,
    ) -> Result<HashMap<String, Vec<u8>>, ScanError> {
        self.inner.read_blobs(es, cancel).await
    }

    async fn release(&self) -> Result<(), ScanError> {
        let result = self.inner.release().await;
        let permit = self.permit.lock().unwrap().take();
        drop(permit);
        result
    }
}

// RAII release for the `with_scan` permit (F1): the guard
// lives in the `with_scan` future frame, so `Drop` runs on
// normal completion, panic unwind, and future drop (client
// disconnect) alike. Without it a dropped future left the
// permit held forever: the caller-active cap stayed
// consumed and every later scan failed until restart.
// `Drop` never panics (poison-tolerant locks).
//
// Scoping (hexe DL-D audit harvest): the permit is carried
// in task-local storage instead of a per-instance slot, so
// only the scoped scan future can reuse its lease — a
// separately polled `open_snapshot`/`api_path` on the same
// thread must acquire its own permit. Readers with shared
// dependencies can reuse a lease only for the same caller
// and company.
tokio::task_local! {
    static ACTIVE_SCAN: ActiveScanGuard;
}

pub(crate) struct ActiveScanGuard {
    limiter: Arc<SkillSourceScanLimiter<LimiterClock>>,
    company_id: String,
    caller_id: String,
    candidate_attempt: bool,
    permit: SharedScanPermit<LimiterClock>,
}

impl ActiveScanGuard {
    pub(crate) fn acquire(
        limiter: &Arc<SkillSourceScanLimiter<LimiterClock>>,
        company_id: &str,
        caller_id: &str,
        candidate_attempt: bool,
    ) -> Result<Self, ScanError> {
        let permit = limiter.acquire(company_id, caller_id)?;
        Ok(Self {
            limiter: Arc::clone(limiter),
            company_id: company_id.to_owned(),
            caller_id: caller_id.to_owned(),
            candidate_attempt,
            permit: Arc::new(Mutex::new(permit)),
        })
    }

    fn matches(&self, reader: &HttpGitHubRead) -> bool {
        Arc::ptr_eq(&self.limiter, &reader.limiter)
            && self.company_id == reader.limiter_company_id
            && self.caller_id == reader.limiter_caller_id
    }

    pub(crate) async fn run<F: Future>(self, op: F) -> F::Output {
        ACTIVE_SCAN.scope(self, op).await
    }
}

impl Drop for ActiveScanGuard {
    fn drop(&mut self) {
        match self.permit.lock() {
            Ok(mut permit) => permit.release(),
            Err(poisoned) => poisoned.into_inner().release(),
        }
    }
}

#[async_trait]
impl GitHubRead for HttpGitHubRead {
    async fn api_path(
        &self,
        api_path: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, ScanError> {
        let (path, query) = split_page(api_path);
        let encoded_path = encode_api_path(path)?;
        let (value, _) = self.get(&encoded_path, query, cancel).await?;
        Ok(value)
    }

    async fn account_page(
        &self,
        list: AccountList,
        page: u32,
        cancel: &CancellationToken,
    ) -> Result<(Value, bool), ScanError> {
        let query = format!("per_page=100&page={page}");
        self.get(&list.path(), Some(&query), cancel).await
    }

    async fn open_snapshot(
        &self,
        input: OpenSnapshotInput,
        opts: SnapshotOptions,
    ) -> Result<Arc<dyn GitSkillSnapshot>, ScanError> {
        let (permit, owns_lease) = match self.scoped_permit() {
            Some(p) => (p, false),
            None => (self.acquire_stored()?, true),
        };
        let charge_permit = permit.clone();
        let before_download: Arc<dyn Fn() -> Result<(), ScanError> + Send + Sync> =
            Arc::new(move || charge_permit.lock().unwrap().before_download());
        let gs_opts = GitSnapshotOpenOptions {
            cancel: opts.cancel,
            on_download: opts.on_download,
            before_download: Some(before_download),
            allow_file_protocol: false,
        };
        let inner = open_git_skill_snapshot(input, self.token.as_deref(), gs_opts).await?;
        if owns_lease {
            Ok(Arc::new(OwnedPermitSnapshot {
                inner,
                permit: Mutex::new(Some(permit)),
            }))
        } else {
            Ok(inner)
        }
    }

    fn connection_id(&self) -> Option<&str> {
        self.connection_id.as_deref()
    }

    fn grant_id(&self) -> Option<&str> {
        self.grant_id.as_deref()
    }

    async fn with_scan(
        &self,
        op: futures::future::BoxFuture<'_, Result<ScannedSkillSource, ScanError>>,
    ) -> Result<ScannedSkillSource, ScanError> {
        // Resolved attempts reserve a lease before touching credentials.
        if ACTIVE_SCAN
            .try_with(|scan| scan.candidate_attempt && scan.matches(self))
            .unwrap_or(false)
        {
            return op.await;
        }
        ActiveScanGuard::acquire(
            &self.limiter,
            &self.limiter_company_id,
            &self.limiter_caller_id,
            false,
        )?
        .run(op)
        .await
    }
}

/// E41-2 factory sibling: build the shared client+limiter
/// ONCE so per-operation readers (resolver) and any slot
/// reader built from the same deps share limiter counts.
pub fn production_shared_github_deps() -> SharedGitHubDeps {
    SharedGitHubDeps::new()
}

/// E40-16 factory: reader + audit TOGETHER (E39-1 must).
/// `token` unset/empty = anonymous. The slot reader runs
/// under the `("", "board:deployment")` bucket (E41-2);
/// per-operation resolved readers carry true keys instead.
pub fn production_skill_scan_readers(base_url: &str, token: Option<&str>) -> SkillScanReaders {
    SkillScanReaders {
        github: Arc::new(HttpGitHubRead::new_with_shared(
            base_url.to_string(),
            token.map(str::to_string),
            None,
            None,
            String::new(),
            "board:deployment".to_string(),
            SharedGitHubDeps::new(),
        )),
        audit: Arc::new(super::skill_audit::LocalSkillAudit),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_api_base_requires_https_except_literal_loopback() {
        assert!(validated_base_url("https://example.invalid/api/v3", true).is_some());
        assert!(validated_base_url("http://example.invalid/api/v3", false).is_some());
        assert!(validated_base_url("http://example.invalid/api/v3", true).is_none());
        assert!(validated_base_url("http://127.0.0.1:32123", true).is_some());
        assert!(validated_base_url("http://[::1]:32123", true).is_some());
    }

    #[tokio::test]
    async fn scoped_permit_requires_same_limiter_company_and_caller() {
        let shared = SharedGitHubDeps::new();
        let other = SharedGitHubDeps::new();
        let reader = |company: &str, caller: &str, shared: &SharedGitHubDeps| {
            HttpGitHubRead::new_with_shared(
                "invalid-api-base".to_owned(),
                None,
                None,
                None,
                company.to_owned(),
                caller.to_owned(),
                shared.clone(),
            )
        };
        ActiveScanGuard::acquire(&shared.limiter, "company-a", "caller-a", true)
            .unwrap()
            .run(async {
                assert!(
                    reader("company-a", "caller-a", &shared)
                        .scoped_permit()
                        .is_some()
                );
                assert!(
                    reader("company-b", "caller-a", &shared)
                        .scoped_permit()
                        .is_none()
                );
                assert!(
                    reader("company-a", "caller-b", &shared)
                        .scoped_permit()
                        .is_none()
                );
                assert!(
                    reader("company-a", "caller-a", &other)
                        .scoped_permit()
                        .is_none()
                );
            })
            .await;
    }
}
