//! Tool-access CIMD static document (Phase 11 contract S7-F1):
//! `GET /api/tools/oauth/client-metadata`, public and
//! unauthenticated (auth-exempt in `lib.rs`), ported from upstream
//! `tool-access.ts:1030-1034` + `oauthClientIdMetadataDocument`
//! (`services/tool-access/oauth/client-metadata.ts:80-94`) and the
//! loopback/env legs of `oauthRedirectUri` (`tool-access.ts:522-535`).
//!
//! DEFER-LOUD legs (recorded divergences, substrate absent in
//! Rust): `trustedBrowserBaseUrl` (needs the trusted
//! board-mutation origin check) and `enrolledConnectorBaseUrl`
//! (needs cloud-connector identity), plus `runtimeCanonicalOrigin`
//! (managed-runtime config). Scheme for the loopback leg is
//! `http` (no trusted-proxy protocol substrate; forwarded-proto
//! headers are ignored). When neither a configured public base
//! (env) nor a loopback Host is available, the route answers the
//! upstream loud 422 — never a guessed document. The error code
//! field (`oauth_redirect_origin_unsupported`) is dropped by the
//! house `ApiError` message-only envelope (Phase 9/10 precedent).

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use crate::AppState;
use crate::error::ApiError;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

/// `OAUTH_CLIENT_ID_METADATA_DOCUMENT_PATH`
/// (`client-metadata.ts:9-10`) — stable public contract.
pub const CLIENT_METADATA_PATH: &str = "/api/tools/oauth/client-metadata";
pub(crate) const CALLBACK_PATH: &str = "/api/tools/oauth/callback";

/// Env names for the configured public base, in upstream order
/// (`tool-access.ts:392-410`, minus auth options/runtime origin).
const PUBLIC_BASE_ENV_KEYS: [&str; 5] = [
    "PAPERCLIP_AUTH_PUBLIC_BASE_URL",
    "BETTER_AUTH_URL",
    "BETTER_AUTH_BASE_URL",
    "PAPERCLIP_PUBLIC_URL",
    "PAPERCLIP_MANAGED_RUNTIME_PUBLIC_URL",
];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        CLIENT_METADATA_PATH,
        axum::routing::get(get_client_metadata),
    )
}

pub(crate) fn is_loopback_hostname(hostname: &str) -> bool {
    let host = hostname.to_lowercase();
    if host == "localhost" || host.ends_with(".localhost") || host == "::1" {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts[0] == "127"
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.parse::<u16>().is_ok())
}

/// Split a Host header value into `(hostname, host_with_port)`:
/// drops any userinfo/path tail, unwraps `[ipv6]:port`.
fn split_host_header(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let authority = trimmed.split('/').next().unwrap_or_default();
    let authority = authority.rsplit('@').next().unwrap_or_default();
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if !tail.is_empty() && !tail.starts_with(':') {
            return None;
        }
        return Some((host.to_lowercase(), authority.to_lowercase()));
    }
    let host = authority.split(':').next().unwrap_or_default();
    if host.is_empty() {
        return None;
    }
    Some((host.to_lowercase(), authority.to_lowercase()))
}

/// Parse an env base URL to its origin (`scheme://authority`),
/// lowercasing the host like `new URL(raw).origin`.
fn origin_of(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (_host, with_port) = split_host_header(authority)?;
    Some(format!("{scheme}://{with_port}"))
}

/// Resolve the deployment base for the callback/metadata URLs:
/// configured env origin first (upstream `configuredPublicBaseUrl`
/// env legs), else a loopback Host header (`http` scheme — see the
/// module divergence note). `None` answers loud 422, never guessed.
pub(crate) fn resolve_base(
    host_header: Option<&str>,
    env_value: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    for key in PUBLIC_BASE_ENV_KEYS {
        if let Some(raw) = env_value(key)
            && let Some(origin) = origin_of(&raw)
        {
            return Some(origin);
        }
    }
    let (hostname, authority) = split_host_header(host_header?)?;
    if is_loopback_hostname(&hostname) {
        Some(format!("http://{authority}"))
    } else {
        None
    }
}

/// Upstream `oauthApplicationType` (`client-metadata.ts:71-78`):
/// loopback callbacks are `native`, everything else `web`.
pub(crate) fn application_type(redirect_uri: &str) -> &'static str {
    match redirect_uri.split_once("://") {
        Some((_, rest)) => {
            let authority = rest.split('/').next().unwrap_or_default();
            match split_host_header(authority) {
                Some((hostname, _)) if is_loopback_hostname(&hostname) => "native",
                _ => "web",
            }
        }
        None => "web",
    }
}

/// Upstream `oauthClientIdMetadataDocument` (`client-metadata.ts:80-94`).
fn client_metadata_document(client_id: &str, redirect_uri: &str) -> Value {
    let host = redirect_uri
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or_default())
        .unwrap_or_default();
    let origin = redirect_uri
        .split_once("://")
        .map(|(scheme, rest)| format!("{scheme}://{}", rest.split('/').next().unwrap_or_default()))
        .unwrap_or_default();
    json!({
        "client_id": client_id,
        "client_name": format!("Paperclip ({host})"),
        "client_uri": format!("{origin}/"),
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "application_type": application_type(redirect_uri),
    })
}

async fn get_client_metadata(State(_state): State<AppState>, headers: HeaderMap) -> JsonResult {
    let host_header = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok());
    let base = resolve_base(host_header, &|key| std::env::var(key).ok()).ok_or_else(|| {
        ApiError::validation(
            "This Paperclip needs a browser-reachable HTTPS address (or loopback HTTP) before browser sign-in can start.",
        )
    })?;
    let redirect_uri = format!("{base}{CALLBACK_PATH}");
    let client_id = format!("{base}{CLIENT_METADATA_PATH}");
    Ok((
        StatusCode::OK,
        Json(client_metadata_document(&client_id, &redirect_uri)),
    ))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    use super::*;
    use crate::config::Config;

    async fn setup() -> axum::Router {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        routes().with_state(AppState::new(store, config))
    }

    async fn send(router: axum::Router, uri: &str, host: &str) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("host", host)
            .body(Body::empty())
            .expect("request");
        let response = router.oneshot(req).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[test]
    fn resolve_base_precedence_and_loud_none() {
        let no_env = |_key: &str| None;
        // Loopback Host legs.
        assert_eq!(
            resolve_base(Some("localhost:3100"), &no_env).as_deref(),
            Some("http://localhost:3100")
        );
        assert_eq!(
            resolve_base(Some("127.0.0.1:9999"), &no_env).as_deref(),
            Some("http://127.0.0.1:9999")
        );
        assert_eq!(
            resolve_base(Some("[::1]:8080"), &no_env).as_deref(),
            Some("http://[::1]:8080")
        );
        // Non-loopback Host without configured env: loud None.
        assert_eq!(resolve_base(Some("example.com"), &no_env), None);
        assert_eq!(resolve_base(None, &no_env), None);
        // Configured env wins over the loopback leg (upstream order).
        let env = |key: &str| {
            (key == "PAPERCLIP_PUBLIC_URL").then(|| "https://Example.com/app/".to_owned())
        };
        assert_eq!(
            resolve_base(Some("localhost:3100"), &env).as_deref(),
            Some("https://example.com")
        );
    }

    #[tokio::test]
    async fn cimd_loopback_document_shape_and_wrong_path() {
        let router = setup().await;
        let (status, body) = send(router.clone(), CLIENT_METADATA_PATH, "localhost:49152").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "client_id": "http://localhost:49152/api/tools/oauth/client-metadata",
                "client_name": "Paperclip (localhost:49152)",
                "client_uri": "http://localhost:49152/",
                "redirect_uris": ["http://localhost:49152/api/tools/oauth/callback"],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "application_type": "native",
            })
        );

        // Wrong path stays 404 on the bare router.
        let (status, _body) = send(router.clone(), "/api/tools/oauth/other", "localhost").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
