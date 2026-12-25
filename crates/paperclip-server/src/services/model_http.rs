//! One paid call to a model, never repeated (W4-23, W4-25).

use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use reqwest::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::error::ApiError;

const MOST_BYTES: usize = 1_000_000;
const CATALOG: &str = "https://openrouter.ai/api/v1/models?sort=most-popular";
const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
/// It describes each of hundreds of models.
const CATALOG_MOST_BYTES: usize = 16_000_000;
/// So long the list is good.
const CATALOG_FRESH: Duration = Duration::from_secs(60);

/// Who asks, which OpenRouter wants to know.
pub const TO_OPENROUTER: &[(&str, &str)] = &[
    ("http-referer", "https://paperclip.ing"),
    ("x-title", "Paperclip"),
    ("x-openrouter-title", "Paperclip"),
    ("x-openrouter-categories", "cloud-agent,programming-app"),
];

/// What is sent. No `Debug`: it carries the credential.
pub struct ModelCall {
    pub url: String,
    /// The header with the credential, if the server wants one.
    pub credential: Option<(&'static str, String)>,
    pub headers: Vec<(&'static str, &'static str)>,
    pub body: Value,
    pub timeout: Duration,
}

/// What came back. The body is `null` when it is no JSON.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub request_id: Option<String>,
    pub body: Value,
}

/// Nothing came back.
#[derive(Debug, Clone, Copy)]
pub enum Lost {
    TimedOut,
    Failed,
}

pub type ModelFuture = Pin<Box<dyn Future<Output = Result<Reply, Lost>> + Send>>;

/// There is no list of models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoCatalog {
    /// Later it may be there.
    Unavailable,
    Refused,
}

impl From<NoCatalog> for ApiError {
    fn from(why: NoCatalog) -> Self {
        let (status, code) = match why {
            NoCatalog::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "openrouter_catalog_unavailable",
            ),
            NoCatalog::Refused => (StatusCode::BAD_GATEWAY, "openrouter_catalog_error"),
        };
        let words = "Could not load OpenRouter models. Retry or enter a model ID manually.";
        Self::detailed(status, words, code, json!({ "code": code }))
    }
}

pub type CatalogFuture = Pin<Box<dyn Future<Output = Result<Vec<Value>, NoCatalog>> + Send>>;

/// Injection slot (`AiKeyVerifier` precedent): tests assign a fake on
/// `AppState`.
pub trait ModelHttp: Send + Sync {
    fn send(self: Arc<Self>, call: ModelCall) -> ModelFuture;

    /// The models of OpenRouter with `id` and `label`, which it tells anybody.
    fn catalog(self: Arc<Self>) -> CatalogFuture;
}

#[derive(Default)]
pub struct HttpModels {
    catalog: Mutex<Option<(Instant, Vec<Value>)>>,
}

pub(super) fn lost(err: reqwest::Error) -> Lost {
    match err.is_timeout() {
        true => Lost::TimedOut,
        false => Lost::Failed,
    }
}

pub(super) fn client(timeout: Duration) -> Result<reqwest::Client, Lost> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(timeout)
        .build()
        .map_err(lost)
}

pub(super) async fn body_of(mut response: reqwest::Response, most: usize) -> Result<Value, Lost> {
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(lost)? {
        if body.len() + chunk.len() > most {
            return Err(Lost::Failed);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body).unwrap_or_default())
}

async fn sent(call: ModelCall) -> Result<Reply, Lost> {
    let mut request = client(call.timeout)?
        .post(call.url)
        .header(CONTENT_TYPE, "application/json")
        .body(call.body.to_string());
    for (name, value) in call.headers {
        request = request.header(name, value);
    }
    if let Some((name, value)) = call.credential {
        let mut value = HeaderValue::from_str(&value).map_err(|_| Lost::Failed)?;
        value.set_sensitive(true);
        request = request.header(HeaderName::from_static(name), value);
    }
    let response = request.send().await.map_err(lost)?;
    let status = response.status().as_u16();
    let request_id = response.headers().get("x-request-id");
    let request_id = request_id.and_then(|id| id.to_str().ok().map(str::to_owned));
    Ok(Reply {
        status,
        request_id,
        body: body_of(response, MOST_BYTES).await?,
    })
}

async fn listed() -> Result<Vec<Value>, NoCatalog> {
    let gone = |_: Lost| NoCatalog::Unavailable;
    let request = client(CATALOG_TIMEOUT).map_err(gone)?.get(CATALOG);
    let response = request.send().await.map_err(lost).map_err(gone)?;
    match response.status().as_u16() {
        200..=299 => {}
        408 | 429 | 500.. => return Err(NoCatalog::Unavailable),
        _ => return Err(NoCatalog::Refused),
    }
    let body = body_of(response, CATALOG_MOST_BYTES).await.map_err(gone)?;
    models_in(&body).ok_or(NoCatalog::Refused)
}

fn models_in(body: &Value) -> Option<Vec<Value>> {
    let one = |one: &Value| {
        let id = one["id"].as_str().filter(|id| id.contains('/'))?;
        Some(json!({ "id": id, "label": one["name"].as_str().unwrap_or(id) }))
    };
    Some(body["data"].as_array()?.iter().filter_map(one).collect())
}

impl ModelHttp for HttpModels {
    fn send(self: Arc<Self>, call: ModelCall) -> ModelFuture {
        Box::pin(sent(call))
    }

    fn catalog(self: Arc<Self>) -> CatalogFuture {
        Box::pin(async move {
            // Who comes meanwhile waits for the same list.
            let mut known = self.catalog.lock().await;
            if let Some((at, models)) = &*known
                && at.elapsed() < CATALOG_FRESH
            {
                return Ok(models.clone());
            }
            let models = listed().await?;
            *known = Some((Instant::now(), models.clone()));
            Ok(models)
        })
    }
}

/// Said before a model does anything, so it costs nothing. After other errors
/// nobody knows.
pub fn is_early(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 422 | 429)
}

/// A failure in our words. Those of a provider can repeat what was asked, or
/// the credential.
pub fn failure(status: u16) -> &'static str {
    match status {
        401 | 403 => "provider_auth_failed",
        429 => "provider_rate_limited",
        _ => "provider_failed",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Answers each call the same way, and keeps what was sent.
    pub(crate) struct Canned {
        pub(crate) reply: Result<Reply, Lost>,
        pub(crate) models: Result<Vec<Value>, NoCatalog>,
        pub(crate) seen: std::sync::Mutex<Vec<ModelCall>>,
    }

    impl Canned {
        pub(crate) fn new(reply: Result<Reply, Lost>) -> Arc<Self> {
            Arc::new(Self {
                reply,
                models: Err(NoCatalog::Unavailable),
                seen: std::sync::Mutex::default(),
            })
        }

        pub(crate) fn count(&self) -> usize {
            self.seen.lock().unwrap().len()
        }
    }

    impl ModelHttp for Canned {
        fn send(self: Arc<Self>, call: ModelCall) -> ModelFuture {
            self.seen.lock().unwrap().push(call);
            let reply = self.reply.clone();
            Box::pin(async move { reply })
        }

        fn catalog(self: Arc<Self>) -> CatalogFuture {
            let models = self.models.clone();
            Box::pin(async move { models })
        }
    }

    #[test]
    fn only_models_with_a_maker_are_listed() {
        let body = json!({ "data": [
            { "id": "a/one", "name": "One" }, { "id": "a/two" }, { "id": "three" }, { "id": 4 },
        ] });
        let found = models_in(&body).unwrap();
        assert_eq!(
            found,
            [
                json!({ "id": "a/one", "label": "One" }),
                json!({ "id": "a/two", "label": "a/two" })
            ]
        );
        assert_eq!(models_in(&json!({ "error": "no" })), None);
    }
}
