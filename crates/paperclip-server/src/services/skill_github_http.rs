//! Phase 40 DL-D production GitHub HTTP reader (E40-1..6,
//! E40-13/14 HC side, E40-16 factory): `HttpGitHubRead`
//! implements `GitHubRead` over a hardened `reqwest::Client`
//! against an operator-configured API base URL (one
//! deployment token or anonymous; no per-connection grant
//! resolution — `connection_id`/`grant_id` keep the trait
//! defaults `None`). Upstream bodies:
//! `skill-source-github-access.ts:78-142`,
//! `skill-source-scan-limit.ts`, `github-skill-source.ts`.
//! Recorded divergences are pinned in
//! `docs/plans/2026-12-09-phase40-contract.md` section 1.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{StatusCode, Url};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::skill_git_snapshot::{GitSnapshotOpenOptions, open_git_skill_snapshot};
use super::skill_scan::{
    GitHubRead, GitSkillSnapshot, OpenSnapshotInput, ScanError, ScannedSkillSource,
    SharedScanPermit, SkillScanReaders, SkillSourceScanLimiter, SnapshotOptions, TreeEntry,
    create_skill_source_scan_limiter, decode_uri_component, encode_uri_component,
    throw_if_cancelled,
};

/// Success-body cap (E40-3): repo/commit payloads are small;
/// upstream `response.json()` is uncapped (recorded hardening).
pub const GITHUB_API_BODY_CAP: usize = 8 * 1024 * 1024;

const MSG_INVALID_PATH: &str = "Invalid GitHub repository request.";
const MSG_LIMITED: &str = "GitHub request limit reached. Try again after the limit resets or use another GitHub connection.";
const MSG_REF_UNAVAILABLE: &str = "The tracked GitHub branch or revision is unavailable. Use the repository’s default branch or update its configured ref.";
const MSG_NOT_FOUND: &str =
    "Repository, branch, or file is unavailable. Check the URL and GitHub repository access.";
const MSG_DENIED: &str =
    "GitHub denied repository access. Reconnect GitHub or choose an authorized connection.";
const MSG_GENERIC: &str = "GitHub could not complete the read. Try again.";
const MSG_PROVIDER_FAILED: &str = "GitHub request failed. Try again.";

/// Interim limiter keys (E40-13 BLOCKED): process-wide
/// sentinel until per-(company, caller) derivation is pinned.
const SENTINEL_COMPANY_ID: &str = "dl-d-sentinel";
const SENTINEL_CALLER_ID: &str = "dl-d-sentinel";

fn unix_time_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn provider_error() -> ScanError {
    ScanError::Provider(MSG_PROVIDER_FAILED.to_string())
}

type LimiterClock = fn() -> u64;

/// Production `GitHubRead` (E40-1): injection-only
/// construction — no env reads in this module. The base URL
/// is operator configuration, never request input; the token
/// is never logged, formatted, or surfaced in errors.
pub struct HttpGitHubRead {
    base_url: Option<Url>,
    token: Option<String>,
    client: reqwest::Client,
    limiter: Arc<SkillSourceScanLimiter<LimiterClock>>,
}

impl std::fmt::Debug for HttpGitHubRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpGitHubRead")
            .field("base_url_valid", &self.base_url.is_some())
            .field("token_present", &self.token.is_some())
            .field("client", &"<reqwest::Client>")
            .finish()
    }
}

impl HttpGitHubRead {
    /// Validates the base and builds the hardened client
    /// once (E40-1): no redirects, no proxy,
    /// 30s whole-exchange timeout. Client-build failure
    /// (TLS misconfig only) panics with a static message
    /// (E40-16); no boot probe for git or network.
    pub fn new(base_url: String, token: Option<String>) -> Self {
        let token = token.and_then(|t| {
            let t = t.trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        });
        let base_url = validated_base_url(&base_url, token.is_some());
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("failed to build GitHub HTTP client");
        HttpGitHubRead {
            base_url,
            token,
            client,
            limiter: Arc::new(create_skill_source_scan_limiter(unix_time_millis)),
        }
    }

    fn acquire_sentinel(&self) -> Result<SharedScanPermit<LimiterClock>, ScanError> {
        Ok(Arc::new(Mutex::new(
            self.limiter
                .acquire(SENTINEL_COMPANY_ID, SENTINEL_CALLER_ID)?,
        )))
    }
}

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
fn valid_owner_repo_segment(segment: &str) -> bool {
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

/// Parse IMF-fixdate without doing arithmetic on provider-controlled fields.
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
fn status_error(status: StatusCode, encoded_path: &str, headers: &HeaderMap) -> ScanError {
    let limited = status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && header_str(headers, "x-ratelimit-remaining") == Some("0"));
    if status == StatusCode::UNPROCESSABLE_ENTITY && is_commits_ref_path(encoded_path) {
        return ScanError::Unprocessable(MSG_REF_UNAVAILABLE.to_string());
    }
    if limited {
        return ScanError::TooManyRequests {
            msg: MSG_LIMITED.to_string(),
            code: "skill_source_github_rate_limited".to_string(),
            retry_after_seconds: retry_after_seconds(headers, unix_time_millis()),
        };
    }
    if status == StatusCode::NOT_FOUND {
        return ScanError::NotFound(MSG_NOT_FOUND.to_string());
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return ScanError::Unprocessable(MSG_DENIED.to_string());
    }
    ScanError::Unprocessable(MSG_GENERIC.to_string())
}

/// A standalone open holds its own scan permit until the snapshot is released or dropped.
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

// Only the scoped scan future can reuse its lease. A separately polled open
// must acquire its own permit even while these futures run on the same thread.
tokio::task_local! {
    static ACTIVE_SCAN: ActiveScanGuard;
}

struct ActiveScanGuard {
    limiter: Arc<SkillSourceScanLimiter<LimiterClock>>,
    permit: SharedScanPermit<LimiterClock>,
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
        let encoded_path = encode_api_path(api_path)?;
        throw_if_cancelled(cancel)?;
        let mut url = self.base_url.clone().ok_or_else(provider_error)?;
        let base_path = url.path().strip_suffix('/').unwrap_or(url.path());
        url.set_path(&format!("{base_path}{encoded_path}"));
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
            return Err(status_error(status, &encoded_path, response.headers()));
        }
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
        serde_json::from_slice(&body).map_err(|_| provider_error())
    }

    async fn open_snapshot(
        &self,
        input: OpenSnapshotInput,
        opts: SnapshotOptions,
    ) -> Result<Arc<dyn GitSkillSnapshot>, ScanError> {
        let scoped_permit = ACTIVE_SCAN
            .try_with(|scan| {
                Arc::ptr_eq(&scan.limiter, &self.limiter).then(|| Arc::clone(&scan.permit))
            })
            .ok()
            .flatten();
        let (permit, owns_lease) = match scoped_permit {
            Some(p) => (p, false),
            None => (self.acquire_sentinel()?, true),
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

    async fn with_scan(
        &self,
        op: futures::future::BoxFuture<'_, Result<ScannedSkillSource, ScanError>>,
    ) -> Result<ScannedSkillSource, ScanError> {
        let permit = self.acquire_sentinel()?;
        ACTIVE_SCAN
            .scope(
                ActiveScanGuard {
                    limiter: Arc::clone(&self.limiter),
                    permit,
                },
                op,
            )
            .await
    }
}

/// E40-16 factory: reader + audit TOGETHER (E39-1 must).
/// `token` unset/empty = anonymous.
pub fn production_skill_scan_readers(base_url: &str, token: Option<&str>) -> SkillScanReaders {
    SkillScanReaders {
        github: Arc::new(HttpGitHubRead::new(
            base_url.to_string(),
            token.map(str::to_string),
        )),
        audit: Arc::new(super::skill_audit::LocalSkillAudit),
    }
}

#[cfg(test)]
mod tests {
    use super::validated_base_url;

    #[test]
    fn authenticated_api_base_requires_https_except_literal_loopback() {
        assert!(validated_base_url("https://example.invalid/api/v3", true).is_some());
        assert!(validated_base_url("http://example.invalid/api/v3", false).is_some());
        assert!(validated_base_url("http://example.invalid/api/v3", true).is_none());
        assert!(validated_base_url("http://127.0.0.1:32123", true).is_some());
        assert!(validated_base_url("http://[::1]:32123", true).is_some());
    }
}
