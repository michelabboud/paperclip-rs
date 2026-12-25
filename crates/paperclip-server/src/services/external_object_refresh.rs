//! GitHub resolution for external objects (W2-11b). Requests go only
//! to the fixed `api.github.com` origin through the shared hardened
//! client; credentials come from active company secrets or stay
//! anonymous. Outcomes carry fixed error copy only — provider bodies,
//! URLs and credential material never persist.

use std::pin::Pin;
use std::time::Duration;

use futures::StreamExt;
use paperclip_db::external_objects::ExternalRefreshOutcome;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::services::secrets::global_provider;
use crate::services::skill_github_http::valid_owner_repo_segment;

const MAX_BODY_BYTES: usize = 1024 * 1024;
const SAFE_INTEGER_MAX: u64 = 9_007_199_254_740_991;
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RETRY_SECS: u32 = 300;

pub(crate) struct TransportBodyTooLarge;

pub(crate) struct TransportResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Result<Vec<u8>, TransportBodyTooLarge>,
}

pub(crate) enum TransportFailure {
    Failed,
}

pub(crate) type TransportFuture<'a> = Pin<
    Box<dyn std::future::Future<Output = Result<TransportResponse, TransportFailure>> + Send + 'a>,
>;

/// In-memory seam for provider tests: production uses
/// [`ReqwestTransport`] over the shared hardened client.
pub(crate) trait ExternalTransport: Send + Sync {
    fn get<'a>(
        &'a self,
        url: &'a reqwest::Url,
        headers: &'a [(String, String)],
        timeout: Duration,
    ) -> TransportFuture<'a>;
}

pub(crate) struct ReqwestTransport {
    client: reqwest::Client,
}

impl ExternalTransport for ReqwestTransport {
    fn get<'a>(
        &'a self,
        url: &'a reqwest::Url,
        headers: &'a [(String, String)],
        timeout: Duration,
    ) -> TransportFuture<'a> {
        Box::pin(async move {
            let mut request = self.client.get(url.clone()).timeout(timeout);
            for (name, value) in headers {
                if name.eq_ignore_ascii_case("authorization") {
                    let mut header_value = reqwest::header::HeaderValue::from_str(value)
                        .map_err(|_| TransportFailure::Failed)?;
                    header_value.set_sensitive(true);
                    request = request.header(name.as_str(), header_value);
                } else {
                    request = request.header(name.as_str(), value.as_str());
                }
            }
            let response = request.send().await.map_err(|_| TransportFailure::Failed)?;
            let status = response.status().as_u16();
            let headers: Vec<(String, String)> = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_owned(),
                        value.to_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect();
            let mut bytes: Vec<u8> = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| TransportFailure::Failed)?;
                if bytes.len() + chunk.len() > MAX_BODY_BYTES {
                    return Ok(TransportResponse {
                        status,
                        headers,
                        body: Err(TransportBodyTooLarge),
                    });
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(TransportResponse {
                status,
                headers,
                body: Ok(bytes),
            })
        })
    }
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn clamp_retry(secs: i64) -> u32 {
    secs.clamp(1, 3600) as u32
}

fn retry_after_secs(headers: &[(String, String)]) -> u32 {
    if let Some(raw) = header_value(headers, "retry-after")
        && !raw.is_empty()
        && raw.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(parsed) = raw.parse::<i64>()
    {
        return clamp_retry(parsed);
    }
    if let Some(raw) = header_value(headers, "x-ratelimit-reset")
        && let Ok(reset) = raw.parse::<i64>()
    {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        return clamp_retry(reset - now);
    }
    DEFAULT_RETRY_SECS
}

fn failed(
    liveness: &'static str,
    error_code: &'static str,
    error_message: &'static str,
    retry_after_secs: u32,
) -> ExternalRefreshOutcome {
    ExternalRefreshOutcome::Failed {
        liveness,
        error_code,
        error_message,
        retry_after_secs,
    }
}

/// Scrub provider strings before persistence: literal resolved token
/// first, then credential-pattern redaction, control-character
/// removal, and a 512-character cap.
fn sanitize_provider_text(value: &str, token: Option<&str>) -> String {
    let mut text = value.to_owned();
    if let Some(token) = token.filter(|candidate| !candidate.is_empty()) {
        text = text.replace(token, "***REDACTED***");
    }
    text = paperclip_domain::redaction::redact_text(&text);
    text.retain(|ch| !ch.is_control());
    text.chars().take(512).collect()
}

enum CredentialResolution {
    Token(String),
    Anonymous,
    Unavailable,
}

/// First usable active company-scoped GitHub credential. Only
/// `local_encrypted` rows with no owner or external reference count
/// as matching material; if matching material exists but every
/// resolution fails, the caller must not fall back to HTTP.
async fn resolve_github_credential(state: &AppState, cid: Uuid) -> CredentialResolution {
    let mut saw_material = false;
    for name in ["GITHUB_TOKEN", "GH_TOKEN", "PAPERCLIP_GITHUB_TOKEN"] {
        let Ok(Some(named)) = state.store.get_secret_by_name(cid, name, "company").await else {
            continue;
        };
        let Ok(Some(row)) = state.store.get_active_company_secret(cid, named.id).await else {
            continue;
        };
        if row.provider != "local_encrypted"
            || row.owner_user_id.is_some()
            || row.owner_agent_id.is_some()
            || row.owner_project_id.is_some()
            || row.owner_plugin_id.is_some()
            || row.external_ref.is_some()
        {
            continue;
        }
        saw_material = true;
        let Ok(provider) = global_provider(&state.config) else {
            continue;
        };
        let Ok(plaintext) = provider.decrypt(&cid.to_string(), &row.ciphertext) else {
            continue;
        };
        let trimmed = plaintext.trim();
        if !trimmed.is_empty() {
            return CredentialResolution::Token(trimmed.to_owned());
        }
    }
    if saw_material {
        CredentialResolution::Unavailable
    } else {
        CredentialResolution::Anonymous
    }
}

struct GithubIdentity {
    owner: String,
    repo: String,
    kind: &'static str,
    number: String,
    number_value: u64,
}

fn parse_github_identity(external_id: &str, object_type: &str) -> Option<GithubIdentity> {
    let (path, remainder) = external_id.split_once('#')?;
    let (kind, number) = remainder.split_once('/')?;
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() != 2 {
        return None;
    }
    let (owner, repo) = (segments[0], segments[1]);
    if !valid_owner_repo_segment(owner) || !valid_owner_repo_segment(repo) {
        return None;
    }
    let (kind, expected_type) = match kind {
        "pull" => ("pull", "pull_request"),
        "issues" => ("issues", "issue"),
        _ => return None,
    };
    if object_type != expected_type {
        return None;
    }
    if number.is_empty()
        || number.starts_with('0')
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let number_value: u64 = number.parse().ok()?;
    if number_value == 0 || number_value > SAFE_INTEGER_MAX {
        return None;
    }
    Some(GithubIdentity {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        kind,
        number: number.to_owned(),
        number_value,
    })
}

fn provider_string(body: &Value, key: &str, token: Option<&str>) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(|text| sanitize_provider_text(text, token))
}

fn provider_nested_string(
    body: &Value,
    outer: &str,
    inner: &str,
    token: Option<&str>,
) -> Option<String> {
    body.get(outer)
        .and_then(|value| value.get(inner))
        .and_then(Value::as_str)
        .map(|text| sanitize_provider_text(text, token))
        .filter(|text| !text.is_empty())
}

fn provider_bool(body: &Value, key: &str) -> Option<bool> {
    body.get(key).and_then(Value::as_bool)
}

fn provider_nonnegative_int(body: &Value, key: &str) -> Option<u64> {
    body.get(key)
        .and_then(Value::as_u64)
        .filter(|value| *value <= SAFE_INTEGER_MAX)
}

fn github_state(body: &Value, token: Option<&str>) -> &'static str {
    match provider_string(body, "state", token).as_deref() {
        Some("open") => "open",
        Some("closed") => "closed",
        _ => "unknown",
    }
}

fn base_display_title(identity: &GithubIdentity) -> String {
    format!("{}/{}#{}", identity.owner, identity.repo, identity.number)
}

fn display_title_with(body: &Value, identity: &GithubIdentity, token: Option<&str>) -> String {
    let base = base_display_title(identity);
    match provider_string(body, "title", token) {
        Some(title) if !title.is_empty() => format!("{base}: {title}"),
        _ => base,
    }
}

#[allow(clippy::too_many_arguments)]
fn snapshot_base(
    identity: &GithubIdentity,
    display_title: String,
    status_key: &str,
    status_label: &str,
    status_icon_key: &str,
    status_category: &str,
    status_tone: &str,
    is_terminal: bool,
    data: Value,
) -> Value {
    json!({
        "displayKey": if identity.kind == "pull" {
            "GitHub Pull Request"
        } else {
            "GitHub Issue"
        },
        "iconKey": "github",
        "displayTitle": display_title,
        "statusKey": status_key,
        "statusLabel": status_label,
        "statusIconKey": status_icon_key,
        "statusCategory": status_category,
        "statusTone": status_tone,
        "isTerminal": is_terminal,
        "data": data,
        "remoteVersion": Value::Null,
        "etag": Value::Null,
    })
}

fn pull_request_snapshot(body: &Value, identity: &GithubIdentity, token: Option<&str>) -> Value {
    let state = github_state(body, token);
    let draft = provider_bool(body, "draft").unwrap_or(false);
    let merged = provider_bool(body, "merged").unwrap_or(false)
        || provider_string(body, "merged_at", token).is_some_and(|text| !text.is_empty());
    let (status_key, status_label, status_icon_key, status_category, status_tone, is_terminal) =
        if merged {
            (
                "merged",
                "Merged",
                "git-merge",
                "succeeded",
                "success",
                true,
            )
        } else if state == "closed" {
            ("closed", "Closed", "x-circle", "closed", "muted", true)
        } else if draft {
            ("draft", "Draft", "clock", "waiting", "warning", false)
        } else if state == "open" {
            ("open", "Open", "git-pull-request", "open", "info", false)
        } else {
            (
                "unknown",
                "Unknown",
                "git-pull-request",
                "unknown",
                "neutral",
                false,
            )
        };
    let mut data = json!({
        "provider": "github",
        "owner": identity.owner,
        "repo": identity.repo,
        "number": identity.number_value,
        "state": state,
        "merged": merged,
        "draft": draft,
        "title": provider_string(body, "title", token),
        "mergeable": provider_bool(body, "mergeable"),
    });
    let object = data.as_object_mut().expect("data object");
    for (key, value) in [
        (
            "authorLogin",
            provider_nested_string(body, "user", "login", token),
        ),
        (
            "headRef",
            provider_nested_string(body, "head", "ref", token),
        ),
        (
            "headSha",
            provider_nested_string(body, "head", "sha", token),
        ),
        (
            "baseRef",
            provider_nested_string(body, "base", "ref", token),
        ),
        (
            "reviewDecision",
            provider_string(body, "review_decision", token).filter(|text| !text.is_empty()),
        ),
    ] {
        if let Some(text) = value {
            object.insert(key.to_owned(), Value::String(text));
        }
    }
    for (key, value) in [
        ("additions", provider_nonnegative_int(body, "additions")),
        ("deletions", provider_nonnegative_int(body, "deletions")),
        (
            "changedFiles",
            provider_nonnegative_int(body, "changed_files"),
        ),
    ] {
        if let Some(number) = value {
            object.insert(key.to_owned(), json!(number));
        }
    }
    let mut snapshot = snapshot_base(
        identity,
        display_title_with(body, identity, token),
        status_key,
        status_label,
        status_icon_key,
        status_category,
        status_tone,
        is_terminal,
        data,
    );
    snapshot["remoteVersion"] = match provider_string(body, "updated_at", token) {
        Some(text) => Value::String(text),
        None => Value::Null,
    };
    snapshot
}

fn issue_snapshot(body: &Value, identity: &GithubIdentity, token: Option<&str>) -> Value {
    let state = github_state(body, token);
    let state_reason = provider_string(body, "state_reason", token).filter(|text| !text.is_empty());
    let author_login = provider_nested_string(body, "user", "login", token);
    let (status_key, status_label, status_icon_key, status_category, status_tone, is_terminal): (
        String,
        String,
        &str,
        &str,
        &str,
        bool,
    ) = if state == "closed" {
        match &state_reason {
            Some(reason) => (
                format!("closed_{reason}"),
                format!("Closed: {}", reason.replace('_', " ")),
                "circle",
                "closed",
                "muted",
                true,
            ),
            None => (
                "closed".to_owned(),
                "Closed".to_owned(),
                "circle",
                "closed",
                "muted",
                true,
            ),
        }
    } else if state == "open" {
        (
            "open".to_owned(),
            "Open".to_owned(),
            "circle-dot",
            "open",
            "info",
            false,
        )
    } else {
        (
            "unknown".to_owned(),
            "Unknown".to_owned(),
            "circle-dot",
            "unknown",
            "neutral",
            false,
        )
    };
    let mut data = json!({
        "provider": "github",
        "owner": identity.owner,
        "repo": identity.repo,
        "number": identity.number_value,
        "state": state,
    });
    let object = data.as_object_mut().expect("data object");
    if let Some(reason) = &state_reason {
        object.insert("stateReason".to_owned(), Value::String(reason.clone()));
    }
    if let Some(author) = &author_login {
        object.insert("authorLogin".to_owned(), Value::String(author.clone()));
    }
    let mut snapshot = snapshot_base(
        identity,
        display_title_with(body, identity, token),
        &status_key,
        &status_label,
        status_icon_key,
        status_category,
        status_tone,
        is_terminal,
        data,
    );
    snapshot["remoteVersion"] = match provider_string(body, "updated_at", token) {
        Some(text) => Value::String(text),
        None => Value::Null,
    };
    snapshot
}

fn rate_limited(headers: &[(String, String)]) -> ExternalRefreshOutcome {
    failed(
        "rate_limited",
        "github_rate_limited",
        "GitHub rate limit reached while refreshing this object.",
        retry_after_secs(headers),
    )
}

fn build_github_url(identity: &GithubIdentity, probe: bool) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse("https://api.github.com").ok()?;
    {
        let mut segments = url.path_segments_mut().ok()?;
        segments
            .push("repos")
            .push(&identity.owner)
            .push(&identity.repo);
        if !probe {
            segments
                .push(if identity.kind == "pull" {
                    "pulls"
                } else {
                    "issues"
                })
                .push(&identity.number);
        }
    }
    Some(url)
}

async fn probe_after_404<T: ExternalTransport + ?Sized>(
    transport: &T,
    identity: &GithubIdentity,
    headers: &[(String, String)],
    token: Option<&str>,
) -> ExternalRefreshOutcome {
    let Some(url) = build_github_url(identity, true) else {
        return failed(
            "unreachable",
            "github_repo_probe_failed",
            "GitHub could not verify this repository while checking this object.",
            DEFAULT_RETRY_SECS,
        );
    };
    let probe = match transport.get(&url, headers, PROVIDER_TIMEOUT).await {
        Ok(response) => response,
        Err(_) => {
            return failed(
                "unreachable",
                "github_repo_probe_failed",
                "GitHub could not verify this repository while checking this object.",
                DEFAULT_RETRY_SECS,
            );
        }
    };
    let remaining_zero = header_value(&probe.headers, "x-ratelimit-remaining") == Some("0");
    if probe.status == 429 || (probe.status == 403 && remaining_zero) {
        return rate_limited(&probe.headers);
    }
    if (200..300).contains(&probe.status) {
        let visible = matches!(&probe.body, Ok(bytes)
            if serde_json::from_slice::<Value>(bytes)
                .map(|value| value.is_object())
                .unwrap_or(false));
        if visible {
            let data = json!({
                "provider": "github",
                "owner": identity.owner,
                "repo": identity.repo,
                "number": identity.number_value,
                "notFound": true,
                "probeVerified": true,
            });
            let _ = token;
            return ExternalRefreshOutcome::Resolved(snapshot_base(
                identity,
                base_display_title(identity),
                "not_found",
                "Not found",
                "archive",
                "archived",
                "muted",
                true,
                data,
            ));
        }
        return failed(
            "unreachable",
            "github_repo_probe_failed",
            "GitHub could not verify this repository while checking this object.",
            retry_after_secs(&probe.headers),
        );
    }
    if probe.status == 403 || probe.status == 404 {
        return failed(
            "auth_required",
            "github_repo_not_accessible",
            "GitHub could not verify access to this repository.",
            retry_after_secs(&probe.headers),
        );
    }
    failed(
        "unreachable",
        "github_repo_probe_failed",
        "GitHub could not verify this repository while checking this object.",
        retry_after_secs(&probe.headers),
    )
}

async fn resolve_inner<T: ExternalTransport + ?Sized>(
    state: &AppState,
    cid: Uuid,
    object: &Value,
    transport: &T,
) -> ExternalRefreshOutcome {
    let provider = object.get("providerKey").and_then(Value::as_str);
    let object_type = object.get("objectType").and_then(Value::as_str);
    let Some((provider, object_type)) = provider.zip(object_type) else {
        return ExternalRefreshOutcome::NoResolver;
    };
    if provider != "github" || (object_type != "pull_request" && object_type != "issue") {
        return ExternalRefreshOutcome::NoResolver;
    }
    let external_id = object
        .get("externalId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(identity) = parse_github_identity(external_id, object_type) else {
        return failed(
            "unreachable",
            "github_invalid_identity",
            "GitHub object identity is invalid.",
            DEFAULT_RETRY_SECS,
        );
    };
    ask_github(state, cid, &identity, Login::OfCompany, transport).await
}

/// With what GitHub is asked.
pub(crate) enum Login {
    None,
    /// The token that the company keeps for that, if it has one.
    OfCompany,
    Token(String),
}

/// What GitHub says of a pull request, named as `owner/repo#pull/1`.
pub(crate) async fn resolve_pull_request<T: ExternalTransport + ?Sized>(
    state: &AppState,
    cid: Uuid,
    external_id: &str,
    login: Login,
    transport: &T,
) -> ExternalRefreshOutcome {
    match parse_github_identity(external_id, "pull_request") {
        Some(identity) => ask_github(state, cid, &identity, login, transport).await,
        None => ExternalRefreshOutcome::NoResolver,
    }
}

async fn ask_github<T: ExternalTransport + ?Sized>(
    state: &AppState,
    cid: Uuid,
    identity: &GithubIdentity,
    login: Login,
    transport: &T,
) -> ExternalRefreshOutcome {
    let token = match login {
        Login::None => None,
        Login::Token(token) => Some(token),
        Login::OfCompany => match resolve_github_credential(state, cid).await {
            CredentialResolution::Token(token) => Some(token),
            CredentialResolution::Anonymous => None,
            CredentialResolution::Unavailable => {
                return failed(
                    "auth_required",
                    "github_token_unavailable",
                    "Configured GitHub credentials could not be resolved.",
                    DEFAULT_RETRY_SECS,
                );
            }
        },
    };
    let token_ref = token.as_deref();
    let mut headers: Vec<(String, String)> = vec![
        (
            "accept".to_owned(),
            "application/vnd.github+json".to_owned(),
        ),
        ("x-github-api-version".to_owned(), "2022-11-28".to_owned()),
        (
            "user-agent".to_owned(),
            "paperclip-external-object-resolver".to_owned(),
        ),
    ];
    if let Some(token) = &token {
        headers.push(("authorization".to_owned(), format!("Bearer {token}")));
    }
    let Some(url) = build_github_url(identity, false) else {
        return failed(
            "unreachable",
            "github_fetch_failed",
            "GitHub could not be reached while refreshing this object.",
            DEFAULT_RETRY_SECS,
        );
    };
    let response = match transport.get(&url, &headers, PROVIDER_TIMEOUT).await {
        Ok(response) => response,
        Err(_) => {
            return failed(
                "unreachable",
                "github_fetch_failed",
                "GitHub could not be reached while refreshing this object.",
                DEFAULT_RETRY_SECS,
            );
        }
    };
    let etag = header_value(&response.headers, "etag")
        .map(|value| sanitize_provider_text(value, token_ref));
    match response.status {
        200..=299 => {
            let bytes = match response.body {
                Ok(bytes) => bytes,
                Err(_) => {
                    return failed(
                        "unreachable",
                        "github_invalid_response",
                        "GitHub returned an invalid object response.",
                        DEFAULT_RETRY_SECS,
                    );
                }
            };
            let parsed: Value = match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) if value.is_object() => value,
                _ => {
                    return failed(
                        "unreachable",
                        "github_invalid_response",
                        "GitHub returned an invalid object response.",
                        DEFAULT_RETRY_SECS,
                    );
                }
            };
            let mut snapshot = if identity.kind == "pull" {
                pull_request_snapshot(&parsed, identity, token_ref)
            } else {
                issue_snapshot(&parsed, identity, token_ref)
            };
            snapshot["etag"] = match etag {
                Some(text) => Value::String(text),
                None => Value::Null,
            };
            ExternalRefreshOutcome::Resolved(snapshot)
        }
        404 => probe_after_404(transport, identity, &headers, token_ref).await,
        401 => failed(
            "auth_required",
            "github_auth_required",
            "GitHub authentication is required to refresh this object.",
            retry_after_secs(&response.headers),
        ),
        403 => {
            if header_value(&response.headers, "x-ratelimit-remaining") == Some("0") {
                rate_limited(&response.headers)
            } else {
                failed(
                    "auth_required",
                    "github_forbidden",
                    "GitHub rejected the configured credentials for this object.",
                    retry_after_secs(&response.headers),
                )
            }
        }
        429 => rate_limited(&response.headers),
        500..=599 => failed(
            "unreachable",
            "github_unreachable",
            "GitHub is unavailable while refreshing this object.",
            retry_after_secs(&response.headers),
        ),
        _ => failed(
            "unreachable",
            "github_unexpected_response",
            "GitHub returned an unexpected status while refreshing this object.",
            DEFAULT_RETRY_SECS,
        ),
    }
}

/// Resolve one stored object snapshot. Non-GitHub providers have no
/// resolver. The whole operation runs under a ten-second deadline.
pub(crate) async fn resolve_external_object_with<T: ExternalTransport + ?Sized>(
    state: &AppState,
    cid: Uuid,
    object: &Value,
    transport: &T,
) -> ExternalRefreshOutcome {
    match tokio::time::timeout(
        PROVIDER_TIMEOUT,
        resolve_inner(state, cid, object, transport),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => failed(
            "unreachable",
            "github_fetch_failed",
            "GitHub could not be reached while refreshing this object.",
            DEFAULT_RETRY_SECS,
        ),
    }
}

/// The shared hardened client.
pub(crate) fn transport_of(state: &AppState) -> ReqwestTransport {
    ReqwestTransport {
        client: state.skill_scan_shared.client.clone(),
    }
}

/// Production entry point over the shared hardened client.
pub(crate) async fn resolve_external_object(
    state: &AppState,
    cid: Uuid,
    object: &Value,
) -> ExternalRefreshOutcome {
    resolve_external_object_with(state, cid, object, &transport_of(state)).await
}
