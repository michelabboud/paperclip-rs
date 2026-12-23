//! Provider check of an AI API key before it is saved (W5-20 S3,
//! plan D58; TS `ai-api-key-test.ts` + `ai-api-key-failures.ts`).
//! Keys go to fixed provider endpoints only, never to an address
//! from the caller and never through a redirect. Neither the key
//! nor any provider response text is logged or returned.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Value, json};

use crate::error::ApiError;

const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const ANTHROPIC_VERSION: &str = "2023-06-01";
const BILLING_ERROR_TYPES: [&str; 3] = [
    "billing_error",
    "insufficient_quota",
    "insufficient_credits",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiKeyFailure {
    Rejected,
    Billing,
    RateLimited,
    Unavailable,
    Timeout,
    Unreachable,
    Failed,
}

impl AiKeyFailure {
    fn parts(self) -> (&'static str, &'static str) {
        match self {
            Self::Rejected => (
                "ai_connection_api_key_rejected",
                "The provider rejected this API key.",
            ),
            Self::Billing => (
                "ai_connection_billing_required",
                "The provider account for this API key has no credit or billing set up. Add credit with the provider, then try again.",
            ),
            Self::RateLimited => (
                "ai_connection_rate_limited",
                "The provider is limiting requests for this account right now. Wait a minute, then try again.",
            ),
            Self::Unavailable => (
                "ai_connection_provider_unavailable",
                "The provider is having problems right now. Try again in a few minutes.",
            ),
            Self::Timeout => (
                "ai_connection_verification_timeout",
                "The provider did not answer in time. Try again.",
            ),
            Self::Unreachable => (
                "ai_connection_provider_unreachable",
                "Paperclip could not reach the provider. Check this server's network connection, then try again.",
            ),
            Self::Failed => (
                "ai_connection_verification_failed",
                "The provider could not verify this account. Try again.",
            ),
        }
    }

    pub fn code(self) -> &'static str {
        self.parts().0
    }
}

impl From<AiKeyFailure> for ApiError {
    fn from(failure: AiKeyFailure) -> Self {
        let (code, message) = failure.parts();
        ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, message, code, json!({}))
    }
}

pub type VerifyFuture = Pin<Box<dyn Future<Output = Result<(), AiKeyFailure>> + Send>>;

/// Injection slot (`ArcadeHttp` precedent): production is
/// [`HttpAiKeyVerifier`]; tests assign a fake on `AppState`.
pub trait AiKeyVerifier: Send + Sync {
    fn verify(self: Arc<Self>, provider: String, key: String) -> VerifyFuture;
}

pub struct HttpAiKeyVerifier {
    timeout: Duration,
    /// Replaces the provider origin; settable by tests only.
    origin: Option<String>,
}

impl Default for HttpAiKeyVerifier {
    fn default() -> Self {
        Self {
            timeout: VERIFY_TIMEOUT,
            origin: None,
        }
    }
}

/// Fixed (origin, path) per provider.
fn endpoint(provider: &str) -> Option<(&'static str, &'static str)> {
    Some(match provider {
        "anthropic" => ("https://api.anthropic.com", "/v1/models?limit=1"),
        "openai" => ("https://api.openai.com", "/v1/models"),
        "openrouter" => ("https://openrouter.ai", "/api/v1/key"),
        "xai" => ("https://api.x.ai", "/v1/models"),
        "google" => (
            "https://generativelanguage.googleapis.com",
            "/v1beta/models?pageSize=1",
        ),
        _ => return None,
    })
}

/// None when the key cannot be sent as a header at all.
fn auth_headers(provider: &str, key: &str) -> Option<HeaderMap> {
    let secret = |raw: &str| {
        let mut value = HeaderValue::from_str(raw).ok()?;
        value.set_sensitive(true);
        Some(value)
    };
    let mut headers = HeaderMap::new();
    match provider {
        "google" => {
            headers.insert("x-goog-api-key", secret(key)?);
        }
        "anthropic" => {
            headers.insert("x-api-key", secret(key)?);
            headers.insert(
                "anthropic-version",
                HeaderValue::from_static(ANTHROPIC_VERSION),
            );
        }
        _ => {
            headers.insert("authorization", secret(&format!("Bearer {key}"))?);
        }
    }
    Some(headers)
}

fn classify(status: StatusCode, billing: bool) -> AiKeyFailure {
    match status.as_u16() {
        401 | 403 => AiKeyFailure::Rejected,
        402 => AiKeyFailure::Billing,
        _ if billing => AiKeyFailure::Billing,
        429 => AiKeyFailure::RateLimited,
        500.. => AiKeyFailure::Unavailable,
        _ => AiKeyFailure::Failed,
    }
}

/// Does the (bounded) error body name a billing problem?
async fn names_billing(mut response: reqwest::Response) -> bool {
    let mut body: Vec<u8> = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(_) => return false,
        }
    }
    body.truncate(MAX_ERROR_BODY_BYTES);
    let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
        return false;
    };
    ["type", "code", "status"].iter().any(|field| {
        parsed["error"][field]
            .as_str()
            .is_some_and(|kind| BILLING_ERROR_TYPES.contains(&kind))
    })
}

fn transport_failure(err: &reqwest::Error) -> AiKeyFailure {
    if err.is_timeout() {
        AiKeyFailure::Timeout
    } else {
        AiKeyFailure::Unreachable
    }
}

impl HttpAiKeyVerifier {
    async fn check(&self, provider: &str, key: &str) -> Result<(), AiKeyFailure> {
        let (origin, path) = endpoint(provider).ok_or(AiKeyFailure::Failed)?;
        let origin = self.origin.as_deref().unwrap_or(origin);
        let headers = auth_headers(provider, key).ok_or(AiKeyFailure::Rejected)?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(self.timeout)
            .build()
            .map_err(|_| AiKeyFailure::Unreachable)?;
        let response = client
            .get(format!("{origin}{path}"))
            .headers(headers)
            .send()
            .await
            .map_err(|err| transport_failure(&err))?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        if status.is_redirection() {
            return Err(AiKeyFailure::Unreachable);
        }
        let denied = matches!(status.as_u16(), 401 | 403);
        let billing = !denied && names_billing(response).await;
        Err(classify(status, billing))
    }
}

impl AiKeyVerifier for HttpAiKeyVerifier {
    fn verify(self: Arc<Self>, provider: String, key: String) -> VerifyFuture {
        Box::pin(async move {
            let outcome = self.check(&provider, &key).await;
            if let Err(failure) = outcome {
                tracing::warn!(
                    provider,
                    failure = failure.code(),
                    "AI provider did not verify an API key"
                );
            }
            outcome
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One-shot loopback provider: returns the captured request.
    async fn serve(reply: Option<String>) -> (HttpAiKeyVerifier, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.expect("read");
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            match reply {
                Some(reply) => {
                    // The client may hang up on an oversized body.
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
                None => tokio::time::sleep(Duration::from_secs(5)).await,
            }
            String::from_utf8_lossy(&request).to_lowercase()
        });
        let verifier = HttpAiKeyVerifier {
            timeout: Duration::from_millis(1500),
            origin: Some(origin),
        };
        (verifier, task)
    }

    fn reply(status: &str, body: &str) -> Option<String> {
        Some(format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ))
    }

    #[tokio::test]
    async fn ai_key_sends_each_provider_its_own_header() {
        for (provider, path, header) in [
            ("anthropic", "get /v1/models?limit=1 ", "x-api-key: k-1"),
            ("openai", "get /v1/models ", "authorization: bearer k-1"),
            (
                "openrouter",
                "get /api/v1/key ",
                "authorization: bearer k-1",
            ),
            ("xai", "get /v1/models ", "authorization: bearer k-1"),
            (
                "google",
                "get /v1beta/models?pagesize=1 ",
                "x-goog-api-key: k-1",
            ),
        ] {
            let (verifier, task) = serve(reply("200 OK", "{}")).await;
            assert_eq!(verifier.check(provider, "k-1").await, Ok(()), "{provider}");
            let request = task.await.expect("server");
            assert!(request.starts_with(path), "{request}");
            assert!(request.contains(header), "{request}");
        }
    }

    #[tokio::test]
    async fn ai_key_failures_are_classified() {
        let billing = r#"{"error":{"code":"insufficient_quota"}}"#;
        let oversized = format!(
            r#"{{"pad":"{}","error":{{"type":"billing_error"}}}}"#,
            "x".repeat(MAX_ERROR_BODY_BYTES)
        );
        for (status, body, expected) in [
            ("401 Unauthorized", billing, AiKeyFailure::Rejected),
            ("403 Forbidden", "", AiKeyFailure::Rejected),
            ("402 Payment Required", "", AiKeyFailure::Billing),
            ("429 Too Many Requests", billing, AiKeyFailure::Billing),
            ("429 Too Many Requests", "nope", AiKeyFailure::RateLimited),
            ("503 Service Unavailable", "", AiKeyFailure::Unavailable),
            ("400 Bad Request", "{}", AiKeyFailure::Failed),
            ("400 Bad Request", oversized.as_str(), AiKeyFailure::Failed),
        ] {
            let (verifier, _task) = serve(reply(status, body)).await;
            assert_eq!(
                verifier.check("openai", "k").await,
                Err(expected),
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn ai_key_never_follows_redirects() {
        let (target, second) = serve(reply("200 OK", "{}")).await;
        let location = target.origin.expect("origin");
        let (verifier, _task) = serve(Some(format!(
            "HTTP/1.1 302 Found\r\nlocation: {location}/v1/models\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )))
        .await;
        assert_eq!(
            verifier.check("openai", "k").await,
            Err(AiKeyFailure::Unreachable)
        );
        assert!(!second.is_finished(), "redirect target was contacted");
        second.abort();
    }

    #[tokio::test]
    async fn ai_key_transport_failures() {
        let (mut verifier, task) = serve(None).await;
        verifier.timeout = Duration::from_millis(200);
        assert_eq!(
            verifier.check("openai", "k").await,
            Err(AiKeyFailure::Timeout)
        );
        task.abort();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let closed = HttpAiKeyVerifier {
            timeout: Duration::from_millis(1500),
            origin: Some(format!("http://{}", listener.local_addr().expect("addr"))),
        };
        drop(listener);
        assert_eq!(
            closed.check("openai", "k").await,
            Err(AiKeyFailure::Unreachable)
        );
        assert_eq!(
            closed.check("openai", "bad\nkey").await,
            Err(AiKeyFailure::Rejected)
        );
    }
}
