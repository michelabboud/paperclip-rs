//! reqwest client shared by every client verb.
//!
//! Base URL precedence: `--api-base` > `PAPERCLIP_API_URL` > context.json
//! profile > `http://127.0.0.1:3100`. Bearer key precedence:
//! `--api-key` > `PAPERCLIP_API_KEY`. `--run-id` is sent as
//! `x-paperclip-run-id`. On a 401 the client re-reads `PAPERCLIP_API_KEY`
//! from the environment and retries once, but only when the re-read value
//! differs from the key that just failed (a same-value re-read is a no-op).

use serde_json::Value;
use thiserror::Error;

pub const DEFAULT_API_BASE: &str = "http://127.0.0.1:3100";

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("connection failed: {source}")]
    Connection {
        #[source]
        #[from]
        source: reqwest::Error,
    },
}

type ClientResult<T> = Result<T, ClientError>;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    api_key: Option<String>,
    run_id: Option<String>,
}

/// Resolve the API base from explicit flag, env value and context profile.
pub fn resolve_base(
    flag: Option<&str>,
    env_url: Option<&str>,
    profile_base: Option<&str>,
) -> String {
    for value in [flag, env_url, profile_base].into_iter().flatten() {
        let trimmed = value.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    DEFAULT_API_BASE.to_owned()
}

/// Resolve the bearer key from explicit flag, then environment value.
pub fn resolve_api_key(flag: Option<&str>, env_key: Option<&str>) -> Option<String> {
    for value in [flag, env_key].into_iter().flatten() {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn env_nonempty(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Some(value),
        _ => None,
    }
}

impl Client {
    pub fn new(
        base: String,
        api_key: Option<String>,
        run_id: Option<String>,
    ) -> ClientResult<Self> {
        let http = reqwest::Client::builder()
            // Never follow redirects: a redirect could bounce the
            // credentialed request to an unexpected target (match adapters).
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            // Ignore env-configured proxies so loopback API traffic is not
            // routed through http_proxy/https_proxy surprises (match adapters).
            .no_proxy()
            .build()?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
            api_key,
            run_id,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub async fn get(&self, path: &str) -> ClientResult<Value> {
        self.request(reqwest::Method::GET, path, None).await
    }

    pub async fn post_json(&self, path: &str, body: Value) -> ClientResult<Value> {
        self.request(reqwest::Method::POST, path, Some(body)).await
    }

    pub async fn patch_json(&self, path: &str, body: Value) -> ClientResult<Value> {
        self.request(reqwest::Method::PATCH, path, Some(body)).await
    }

    pub async fn put_json(&self, path: &str, body: Value) -> ClientResult<Value> {
        self.request(reqwest::Method::PUT, path, Some(body)).await
    }

    pub async fn delete_json(&self, path: &str) -> ClientResult<Value> {
        self.request(reqwest::Method::DELETE, path, None).await
    }

    /// Generic verb for `paperclipApiRequest`: same semantics as the
    /// named wrappers (redirect-none, no-proxy, one 401 env-key retry,
    /// configured bearer key and run-id header only — never any
    /// caller-supplied headers).
    pub async fn request_json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> ClientResult<Value> {
        self.request(method, path, body).await
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base, path.trim_start_matches('/'))
    }

    fn build_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        api_key: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut request = self.http.request(method, self.url(path));
        if let Some(key) = api_key {
            request = request.bearer_auth(key);
        }
        if let Some(run_id) = &self.run_id {
            request = request.header("x-paperclip-run-id", run_id);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        request
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> ClientResult<Value> {
        let mut attempt_key = self.api_key.clone();
        for attempt in 0..2 {
            let sent = self
                .build_request(method.clone(), path, body.as_ref(), attempt_key.as_deref())
                .send()
                .await?;
            let status = sent.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                // One recovery retry: re-read the env key; no-op when unchanged.
                let fresh = env_nonempty("PAPERCLIP_API_KEY");
                if fresh.is_some() && fresh != attempt_key {
                    attempt_key = fresh;
                    continue;
                }
            }
            let text = sent.text().await?;
            if !status.is_success() {
                return Err(ClientError::Http {
                    status: status.as_u16(),
                    body: text,
                });
            }
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            return match serde_json::from_str(&text) {
                Ok(value) => Ok(value),
                Err(_) => Ok(Value::String(text)),
            };
        }
        unreachable!("retry loop always returns")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_precedence_flag_env_profile_default() {
        assert_eq!(
            resolve_base(
                Some("http://flag:1/"),
                Some("http://env:2"),
                Some("http://prof:3")
            ),
            "http://flag:1"
        );
        assert_eq!(
            resolve_base(None, Some("http://env:2/"), Some("http://prof:3")),
            "http://env:2"
        );
        assert_eq!(
            resolve_base(None, None, Some("http://prof:3")),
            "http://prof:3"
        );
        assert_eq!(resolve_base(None, None, None), DEFAULT_API_BASE);
        assert_eq!(resolve_base(Some("  "), Some(""), None), DEFAULT_API_BASE);
    }

    #[test]
    fn api_key_precedence_flag_env_none() {
        assert_eq!(
            resolve_api_key(Some("flag-key"), Some("env-key")).as_deref(),
            Some("flag-key")
        );
        assert_eq!(
            resolve_api_key(None, Some("env-key")).as_deref(),
            Some("env-key")
        );
        assert_eq!(resolve_api_key(None, None), None);
        assert_eq!(resolve_api_key(Some(" "), None), None);
    }
}
