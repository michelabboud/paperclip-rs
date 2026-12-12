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
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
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
    base_url: String,
    token: Option<String>,
    client: reqwest::Client,
    limiter: Arc<SkillSourceScanLimiter<LimiterClock>>,
    active_permit: Mutex<Option<SharedScanPermit<LimiterClock>>>,
}

impl std::fmt::Debug for HttpGitHubRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpGitHubRead")
            .field("base_url", &self.base_url)
            .field("token_present", &self.token.is_some())
            .field("client", &"<reqwest::Client>")
            .finish()
    }
}

impl HttpGitHubRead {
    /// Strips ONE trailing `/` from `base_url`. Builds the
    /// hardened client once (E40-1): no redirects, no proxy,
    /// 30s whole-exchange timeout. Client-build failure
    /// (TLS misconfig only) panics with a static message
    /// (E40-16); no boot probe for git or network.
    pub fn new(base_url: String, token: Option<String>) -> Self {
        let base_url = base_url
            .strip_suffix('/')
            .map(str::to_string)
            .unwrap_or(base_url);
        let token = token.and_then(|t| {
            let t = t.trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        });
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
            active_permit: Mutex::new(None),
        }
    }

    fn acquire_sentinel(&self) -> Result<SharedScanPermit<LimiterClock>, ScanError> {
        Ok(Arc::new(Mutex::new(
            self.limiter
                .acquire(SENTINEL_COMPANY_ID, SENTINEL_CALLER_ID)?,
        )))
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
            .filter(|s| s.is_finite())
            .map(|s| (s * 1000.0) as i128 - now_ms as i128),
    };
    match retry_ms {
        Some(ms) if ms > 0 => u64::try_from((ms + 999) / 1000).unwrap_or(u64::MAX),
        _ => DEFAULT_SECONDS,
    }
}

/// IMF-fixdate parse (`Sun, 06 Nov 1994 08:49:37 GMT`) to
/// epoch millis; anything else rejects.
fn parse_http_date_ms(value: &str) -> Option<i128> {
    let parts: Vec<&str> = value.split_whitespace().collect();
    let (day_s, mon_s, year_s, time_s) = match parts.as_slice() {
        [_, d, m, y, t, _zone] => (*d, *m, *y, *t),
        [d, m, y, t] => (*d, *m, *y, *t),
        _ => return None,
    };
    let day: i64 = day_s.parse().ok()?;
    let month: i64 = match mon_s {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = year_s.parse().ok()?;
    let mut tparts = time_s.split(':');
    let hh: i64 = tparts.next()?.parse().ok()?;
    let mm: i64 = tparts.next()?.parse().ok()?;
    let ss: i64 = tparts.next()?.parse().ok()?;
    if tparts.next().is_some()
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hh)
        || !(0..=59).contains(&mm)
        || !(0..=60).contains(&ss)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(((days * 86_400 + hh * 3_600 + mm * 60 + ss) as i128) * 1_000)
}

/// Days-from-civil (Howard Hinnant's algorithm), epoch =
/// 1970-01-01.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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

/// Snapshot wrapper owning the standalone-lease release
/// (E40-13, upstream `ownsLease` `:127-142`): `release()`
/// releases the inner snapshot first; the lease release
/// runs in finally position (an inner release error still
/// releases the lease and still propagates).
struct OwnedPermitSnapshot {
    inner: Arc<dyn GitSkillSnapshot>,
    permit: Mutex<Option<SharedScanPermit<LimiterClock>>>,
    owns_lease: bool,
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
        let taken = self.permit.lock().unwrap().take();
        if self.owns_lease
            && let Some(permit) = taken
        {
            permit.lock().unwrap().release();
        }
        result
    }
}

/// RAII release for the `with_scan` slot (F1): the guard
/// lives in the `with_scan` future frame, so `Drop` runs on
/// normal completion, panic unwind, and future drop (client
/// disconnect) alike. Without it a dropped future left the
/// slot holding the permit `Arc` forever: the caller-active
/// cap stayed consumed and every later scan failed until
/// restart. `Drop` never panics (poison-tolerant locks).
struct ActiveScanGuard<'a> {
    reader: &'a HttpGitHubRead,
    permit: SharedScanPermit<LimiterClock>,
}

impl Drop for ActiveScanGuard<'_> {
    fn drop(&mut self) {
        let clear_ours = |slot: &mut Option<SharedScanPermit<LimiterClock>>| {
            if slot
                .as_ref()
                .is_some_and(|held| Arc::ptr_eq(held, &self.permit))
            {
                *slot = None;
            }
        };
        match self.reader.active_permit.lock() {
            Ok(mut slot) => clear_ours(&mut slot),
            Err(poisoned) => clear_ours(&mut poisoned.into_inner()),
        }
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
        let url_string = format!("{}{encoded_path}", self.base_url);
        let url = reqwest::Url::parse(&url_string).map_err(|_| provider_error())?;
        let mut request = self
            .client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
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
                    body.extend_from_slice(&bytes);
                    if body.len() > GITHUB_API_BODY_CAP {
                        return Err(provider_error());
                    }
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
        let (permit, owns_lease) = match self.active_permit.lock().unwrap().clone() {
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
        match open_git_skill_snapshot(input, self.token.as_deref(), gs_opts).await {
            Ok(inner) => Ok(Arc::new(OwnedPermitSnapshot {
                inner,
                permit: Mutex::new(Some(permit)),
                owns_lease,
            })),
            Err(err) => {
                if owns_lease {
                    permit.lock().unwrap().release();
                }
                Err(err)
            }
        }
    }

    async fn with_scan(
        &self,
        op: futures::future::BoxFuture<'_, Result<ScannedSkillSource, ScanError>>,
    ) -> Result<ScannedSkillSource, ScanError> {
        let permit = self.acquire_sentinel()?;
        *self.active_permit.lock().unwrap() = Some(permit.clone());
        // The guard owns slot-clear + release (F1): it runs
        // when this frame drops — normal exit, panic unwind,
        // or future drop — not only when `op` returns.
        let _scan_guard = ActiveScanGuard {
            reader: self,
            permit,
        };
        op.await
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
