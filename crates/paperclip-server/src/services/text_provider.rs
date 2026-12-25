//! A short text from the model behind a saved connection (W4-23; TS
//! `runTextGenerationProvider` in `services/fast-response-provider.ts`): no
//! tools, as little thinking as the model allows, and asked only once.

use std::sync::Arc;
use std::time::Duration;

use paperclip_db::model_calls::Receipt;
use serde_json::{Value, json};

use super::model_http::{Lost, ModelCall, ModelHttp, Reply, TO_OPENROUTER, failure, is_early};
use super::model_prices::price;

const MOST_TOKENS: i64 = 2_147_483_647;
const MOST_ID: usize = 250;
const SUB_CENTS_PER_DOLLAR: f64 = 1e9;
/// No short text costs this much, so it is not believed.
const MOST_DOLLARS: f64 = 10_000.0;
const OPENROUTER: &str = "https://openrouter.ai/api/v1";

/// Where a connection leads, from its settings.
#[derive(Debug, Clone)]
pub struct Route {
    pub provider: String,
    pub routing: Option<Value>,
}

impl Route {
    fn part(&self, name: &str) -> Option<&str> {
        self.routing.as_ref()?[name].as_str()
    }

    /// What the cost is booked for (TS `aiConnectionCatalogSlug`).
    pub fn label(&self) -> &str {
        match (self.part("kind"), self.provider.as_str()) {
            (Some("gateway"), _) => match self.part("protocol") {
                Some("messages") => "messages-api",
                Some("chat") => "chat-completions-api",
                _ => "responses-api",
            },
            (Some(kind), _) => kind,
            (None, "github") => "github-copilot",
            (None, "google") => "antigravity",
            (None, provider) => provider,
        }
    }

    fn speaks(&self) -> Option<Speech> {
        if self.routing.is_none() {
            return match self.provider.as_str() {
                "openrouter" => Some(Speech::OpenRouter),
                "anthropic" => Some(Speech::Messages),
                "openai" => Some(Speech::Responses),
                "google" => Some(Speech::Google),
                "xai" => Some(Speech::Xai),
                _ => None,
            };
        }
        match (self.part("kind")?, self.part("protocol")?) {
            ("bedrock", _) => Some(Speech::Bedrock),
            ("openrouter", "chat") => Some(Speech::OpenRouter),
            (_, "messages") => Some(Speech::Messages),
            (_, "chat") => Some(Speech::Chat),
            (_, "responses") => Some(Speech::Responses),
            _ => None,
        }
    }

    /// Where the interface begins, without a slash at the end.
    fn base(&self, own: &str) -> String {
        let base = match self.part("kind") {
            Some("openrouter") => OPENROUTER,
            Some(_) => self.part("baseUrl").unwrap_or(own),
            None => own,
        };
        base.trim_end_matches('/').to_owned()
    }
}

/// The interfaces that there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Speech {
    Chat,
    /// Chat too, with a few wishes that only this one knows.
    OpenRouter,
    Responses,
    Xai,
    Messages,
    Google,
    Bedrock,
}

/// What to write.
#[derive(Debug)]
pub struct TextRequest<'a> {
    pub model: &'a str,
    pub system: &'a str,
    pub prompt: &'a str,
    pub most_tokens: i64,
    pub timeout: Duration,
}

/// How it ended.
#[derive(Debug)]
pub struct TextOutcome {
    pub text: Option<String>,
    pub error: Option<&'static str>,
    /// The provider refused it before it did anything.
    pub is_free: bool,
    pub receipt: Receipt,
}

/// Models of OpenAI that think, which take other settings.
fn thinks(model: &str) -> bool {
    let is_chat = ["gpt-5-chat", "gpt-6-chat"]
        .iter()
        .any(|kind| model.starts_with(kind));
    !is_chat
        && ["gpt-5", "gpt-6", "o1", "o3", "o4"]
            .iter()
            .any(|kind| model.starts_with(kind))
}

/// Whether a model can be a part of a path. Dots alone would lead to another
/// one, also when they are escaped.
fn is_name(model: &str) -> bool {
    model
        .split('/')
        .all(|part| part.bytes().any(|byte| byte != b'.'))
}

const OPENROUTERS: &[&str] = &[
    "https://openrouter.ai/",
    "https://eu.openrouter.ai/",
    "https://us.openrouter.ai/",
];

/// Where a region of Amazon is found, as each part of the world has its own.
fn amazon(region: &str) -> &'static str {
    let parts = [
        ("cn-", "amazonaws.com.cn"),
        ("us-iso-", "c2s.ic.gov"),
        ("us-isob-", "sc2s.sgov.gov"),
        ("eu-isoe-", "cloud.adc-e.uk"),
        ("us-isof-", "csp.hci.ic.gov"),
        ("eusc-", "amazonaws.eu"),
    ];
    let found = parts.iter().find(|(start, _)| region.starts_with(start));
    found.map_or("amazonaws.com", |(_, end)| *end)
}

/// As one part of a path.
fn in_path(name: &str) -> String {
    let mut found = String::new();
    for byte in name.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'~' | b'.' => {
                found.push(char::from(byte));
            }
            _ => found.push_str(&format!("%{byte:02X}")),
        }
    }
    found
}

fn call_of(route: &Route, credential: String, ask: &TextRequest<'_>) -> Option<ModelCall> {
    let speech = route.speaks()?;
    if matches!(speech, Speech::Google | Speech::Bedrock) && !is_name(ask.model) {
        return None;
    }
    let is_direct = route.routing.is_none();
    let model = ask.model;
    let bearer = |credential: &str| Some(("authorization", format!("Bearer {credential}")));
    let mut key = bearer(&credential);
    let mut headers = Vec::new();
    let leader = if thinks(model) { "developer" } else { "system" };
    let chat = |leader: &str| {
        json!([
            { "role": leader, "content": ask.system },
            { "role": "user", "content": ask.prompt },
        ])
    };
    let (url, body) = match speech {
        Speech::OpenRouter => {
            let body = json!({
                "model": model, "messages": chat("system"), "max_tokens": ask.most_tokens,
                "provider": { "sort": "latency" },
                "reasoning": { "effort": "low", "exclude": true },
                "usage": { "include": true },
            });
            (format!("{OPENROUTER}/chat/completions"), body)
        }
        Speech::Chat => {
            let most = match thinks(model) {
                true => "max_completion_tokens",
                false => "max_tokens",
            };
            let mut body = json!({ "model": model, "messages": chat(leader) });
            body[most] = json!(ask.most_tokens);
            let base = route.base("https://api.openai.com/v1");
            (format!("{base}/chat/completions"), body)
        }
        Speech::Responses | Speech::Xai => {
            let (own, leader, is_low) = match speech {
                Speech::Xai => ("https://api.x.ai/v1", "system", true),
                _ => (
                    "https://api.openai.com/v1",
                    leader,
                    is_direct && thinks(model),
                ),
            };
            let mut body = json!({
                "model": model,
                "input": [
                    { "role": leader, "content": ask.system },
                    { "role": "user", "content": [{ "type": "input_text", "text": ask.prompt }] },
                ],
                "max_output_tokens": ask.most_tokens,
            });
            if is_low {
                body["reasoning"] = json!({ "effort": "low" });
            }
            (format!("{}/responses", route.base(own)), body)
        }
        Speech::Messages => {
            headers.push(("anthropic-version", "2023-06-01"));
            if route.part("auth") != Some("bearer") {
                key = Some(("x-api-key", credential));
            }
            let mut body = json!({
                "model": model,
                "max_tokens": ask.most_tokens,
                "system": [{ "type": "text", "text": ask.system }],
                "messages": [{ "role": "user", "content": [{ "type": "text", "text": ask.prompt }] }],
            });
            // Some models refuse to be told not to think.
            let is_one = |names: &[&str]| names.iter().any(|name| model.contains(name));
            if is_one(&["claude-sonnet-5-5"]) {
                body["thinking"] = json!({ "type": "between_tools" });
            } else if !is_one(&["claude-opus-5-5", "claude-fable-5"]) {
                body["thinking"] = json!({ "type": "disabled" });
            }
            let base = route.base("https://api.anthropic.com/v1");
            (format!("{base}/messages"), body)
        }
        Speech::Google => {
            key = Some(("x-goog-api-key", credential));
            let thinking = if model.contains("gemini-2.5-pro") {
                json!({ "thinkingBudget": 128, "includeThoughts": false })
            } else if model.contains("gemini-3") {
                json!({ "thinkingLevel": "minimal", "includeThoughts": false })
            } else {
                json!({ "thinkingBudget": 0, "includeThoughts": false })
            };
            let body = json!({
                "contents": [{ "role": "user", "parts": [{ "text": ask.prompt }] }],
                "systemInstruction": { "parts": [{ "text": ask.system }] },
                "generationConfig": {
                    "maxOutputTokens": ask.most_tokens, "thinkingConfig": thinking,
                },
            });
            let named = match model.contains('/') {
                true => model.split('/').map(in_path).collect::<Vec<_>>().join("/"),
                false => format!("models/{}", in_path(model)),
            };
            let base = "https://generativelanguage.googleapis.com/v1beta";
            (format!("{base}/{named}:generateContent"), body)
        }
        Speech::Bedrock => {
            let body = json!({
                "system": [{ "text": ask.system }],
                "messages": [{ "role": "user", "content": [{ "text": ask.prompt }] }],
                "inferenceConfig": { "maxTokens": ask.most_tokens },
            });
            let (region, model) = (route.part("region")?, in_path(model));
            let host = format!("https://bedrock-runtime.{region}.{}", amazon(region));
            (format!("{host}/model/{model}/converse"), body)
        }
    };
    if route.part("auth") == Some("none") {
        key = None;
    }
    if OPENROUTERS.iter().any(|host| url.starts_with(host)) {
        headers.extend_from_slice(TO_OPENROUTER);
    }
    Some(ModelCall {
        url,
        credential: key,
        headers,
        body,
        timeout: ask.timeout,
    })
}

/// What a model wrote, and whether it was cut off.
fn text_of(speech: Speech, body: &Value) -> Option<(String, bool)> {
    let joined = |parts: &Value, is_text: fn(&Value) -> bool| -> Option<String> {
        let parts = parts.as_array()?.iter().filter(|part| is_text(part));
        Some(parts.filter_map(|part| part["text"].as_str()).collect())
    };
    match speech {
        Speech::Chat | Speech::OpenRouter => {
            let first = Some(&body["choices"][0]).filter(|one| one.is_object())?;
            let text = first["message"]["content"].as_str().unwrap_or_default();
            Some((text.to_owned(), first["finish_reason"] == "length"))
        }
        Speech::Responses | Speech::Xai => {
            let said = body["output"].as_array()?.iter();
            let said = said.filter(|one| one["type"] == "message");
            let text = said
                .filter_map(|one| joined(&one["content"], |part| part["type"] == "output_text"));
            let is_cut = body["incomplete_details"]["reason"] == "max_output_tokens";
            Some((text.collect(), is_cut))
        }
        Speech::Messages => {
            let text = joined(&body["content"], |part| part["type"] == "text")?;
            Some((text, body["stop_reason"] == "max_tokens"))
        }
        Speech::Google => {
            let first = Some(&body["candidates"][0]).filter(|one| one.is_object())?;
            let text = joined(&first["content"]["parts"], |part| part["thought"] != true);
            let text = text.unwrap_or_default();
            Some((text, first["finishReason"] == "MAX_TOKENS"))
        }
        Speech::Bedrock => {
            let text = joined(&body["output"]["message"]["content"], |_| true)?;
            Some((text, body["stopReason"] == "max_tokens"))
        }
    }
}

/// Tokens that were used, as far as it is said.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Used {
    /// All that was read, also from a cache.
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub from_cache: i64,
    pub to_cache: i64,
}

fn used(speech: Speech, body: &Value) -> Used {
    let empty = Value::Null;
    let count = |from: &Value, name: &str| {
        let count = from[name].as_i64();
        count.filter(|count| (0..=MOST_TOKENS).contains(count))
    };
    let usage = match speech {
        Speech::Google => &body["usageMetadata"],
        _ => body.get("usage").unwrap_or(&empty),
    };
    let or_none = |from: &Value, name: &str| count(from, name).unwrap_or(0);
    match speech {
        Speech::Chat | Speech::OpenRouter => {
            let details = &usage["prompt_tokens_details"];
            Used {
                input: count(usage, "prompt_tokens"),
                output: count(usage, "completion_tokens"),
                from_cache: or_none(details, "cached_tokens"),
                to_cache: or_none(details, "cache_write_tokens"),
            }
        }
        Speech::Responses | Speech::Xai => {
            let details = &usage["input_tokens_details"];
            Used {
                input: count(usage, "input_tokens"),
                output: count(usage, "output_tokens"),
                from_cache: or_none(details, "cached_tokens"),
                to_cache: or_none(details, "cache_write_tokens"),
            }
        }
        // Here what comes from the cache is counted beside the rest.
        Speech::Messages => {
            let from_cache = or_none(usage, "cache_read_input_tokens");
            let to_cache = or_none(usage, "cache_creation_input_tokens");
            Used {
                input: count(usage, "input_tokens").map(|rest| rest + from_cache + to_cache),
                output: count(usage, "output_tokens"),
                from_cache,
                to_cache,
            }
        }
        Speech::Bedrock => {
            let from_cache = or_none(usage, "cacheReadInputTokens");
            let to_cache = or_none(usage, "cacheWriteInputTokens");
            Used {
                input: count(usage, "inputTokens").map(|rest| rest + from_cache + to_cache),
                output: count(usage, "outputTokens"),
                from_cache,
                to_cache,
            }
        }
        Speech::Google => Used {
            input: count(usage, "promptTokenCount"),
            output: count(usage, "candidatesTokenCount")
                .map(|said| said + or_none(usage, "thoughtsTokenCount")),
            from_cache: or_none(usage, "cachedContentTokenCount"),
            to_cache: 0,
        },
    }
}

fn receipt(route: &Route, speech: Speech, model: &str, reply: &Reply) -> Receipt {
    let used = used(speech, &reply.body);
    let reported = reply.body["usage"]["cost"].as_f64();
    let reported = reported.filter(|cost| (0.0..=MOST_DOLLARS).contains(cost));
    let reported = reported.map(|cost| (cost * SUB_CENTS_PER_DOLLAR).round() as i64);
    // Prices are known only for the providers themselves.
    let priced = || match route.routing {
        None => price(&route.provider, model, used),
        Some(_) => None,
    };
    let id = match speech {
        Speech::Google => &reply.body["responseId"],
        _ => &reply.body["id"],
    };
    let request_id = id.as_str().or(reply.request_id.as_deref());
    Receipt {
        input_tokens: used.input,
        output_tokens: used.output,
        request_id: request_id.map(|id| id.chars().take(MOST_ID).collect()),
        is_reported: reported.is_some(),
        sub_cents: reported.or_else(priced),
    }
}

/// Ask once. A text that `accept` does not want costs too.
pub async fn write(
    http: Arc<dyn ModelHttp>,
    route: &Route,
    credential: String,
    ask: &TextRequest<'_>,
    accept: fn(&str) -> bool,
) -> TextOutcome {
    let failed = |error, receipt| TextOutcome {
        text: None,
        error: Some(error),
        is_free: false,
        receipt,
    };
    let nothing = Receipt {
        input_tokens: Some(0),
        output_tokens: Some(0),
        sub_cents: Some(0),
        ..Receipt::default()
    };
    let call = route.speaks().zip(call_of(route, credential, ask));
    let Some((speech, call)) = call else {
        return TextOutcome {
            is_free: true,
            ..failed("provider_failed", nothing)
        };
    };
    let reply = match http.send(call).await {
        Ok(reply) => reply,
        Err(Lost::TimedOut) => return failed("timeout", Receipt::default()),
        Err(Lost::Failed) => return failed("provider_failed", Receipt::default()),
    };
    let receipt = receipt(route, speech, ask.model, &reply);
    if !(200..300).contains(&reply.status) {
        let error = failure(reply.status);
        if receipt.input_tokens.is_none() && !receipt.is_reported && is_early(reply.status) {
            return TextOutcome {
                is_free: true,
                ..failed(
                    error,
                    Receipt {
                        request_id: receipt.request_id,
                        ..nothing
                    },
                )
            };
        }
        return failed(error, receipt);
    }
    let Some((text, is_cut)) = text_of(speech, &reply.body) else {
        return failed("provider_failed", receipt);
    };
    let text = text.trim();
    if text.is_empty() || is_cut || !accept(text) {
        return failed("invalid_output", receipt);
    }
    TextOutcome {
        text: Some(text.to_owned()),
        error: None,
        is_free: false,
        receipt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::model_http::tests::Canned;

    const ACK: &str = "I will look at the border of the settings.";

    async fn asked(
        provider: &str,
        routing: Value,
        model: &str,
        reply: Result<Reply, Lost>,
    ) -> (TextOutcome, ModelCall) {
        let http = Canned::new(reply);
        let route = Route {
            provider: provider.to_owned(),
            routing: Some(routing).filter(|routing| !routing.is_null()),
        };
        let ask = TextRequest {
            model,
            system: "Be brief.",
            prompt: "Fix the border",
            most_tokens: 256,
            timeout: Duration::from_secs(3),
        };
        let is_short = |text: &str| text.len() < 100;
        let done = write(http.clone(), &route, "key".to_owned(), &ask, is_short).await;
        let mut seen = http.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        (done, seen.pop().unwrap())
    }

    fn with(body: Value) -> Result<Reply, Lost> {
        Ok(Reply {
            status: 200,
            request_id: None,
            body,
        })
    }

    fn from(speech: Speech) -> Value {
        match speech {
            Speech::Chat | Speech::OpenRouter => json!({ "id": "c-1",
                "choices": [{ "finish_reason": "stop", "message": { "content": ACK } }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 15 } }),
            Speech::Responses | Speech::Xai => json!({ "id": "r-1", "output": [
                    { "type": "reasoning", "summary": [] },
                    { "type": "message", "content": [{ "type": "output_text", "text": ACK }] },
                ], "usage": { "input_tokens": 100, "output_tokens": 15 } }),
            Speech::Messages => json!({ "id": "m-1", "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": ACK }],
                "usage": { "input_tokens": 90, "cache_read_input_tokens": 10, "output_tokens": 15 } }),
            Speech::Google => json!({
                "candidates": [{ "finishReason": "STOP", "content": { "parts": [
                    { "text": "hm", "thought": true }, { "text": ACK }] } }],
                "usageMetadata": { "promptTokenCount": 100, "candidatesTokenCount": 10,
                    "thoughtsTokenCount": 5 } }),
            Speech::Bedrock => json!({ "stopReason": "end_turn",
                "output": { "message": { "content": [{ "text": ACK }] } },
                "usage": { "inputTokens": 100, "outputTokens": 15 } }),
        }
    }

    #[tokio::test]
    async fn each_connection_is_asked_in_its_own_words() {
        let gateway = |protocol: &str, auth: &str| {
            json!({ "kind": "gateway", "protocol": protocol, "auth": auth,
                    "baseUrl": "https://gateway.example/v1/" })
        };
        let bearer = Some(("authorization", "Bearer key"));
        for (provider, routing, speech, url, key) in [
            (
                "openrouter",
                Value::Null,
                Speech::OpenRouter,
                "https://openrouter.ai/api/v1/chat/completions",
                bearer,
            ),
            (
                "openai",
                Value::Null,
                Speech::Responses,
                "https://api.openai.com/v1/responses",
                bearer,
            ),
            (
                "xai",
                Value::Null,
                Speech::Xai,
                "https://api.x.ai/v1/responses",
                bearer,
            ),
            (
                "anthropic",
                Value::Null,
                Speech::Messages,
                "https://api.anthropic.com/v1/messages",
                Some(("x-api-key", "key")),
            ),
            (
                "google",
                Value::Null,
                Speech::Google,
                "https://generativelanguage.googleapis.com/v1beta/models/test-model:generateContent",
                Some(("x-goog-api-key", "key")),
            ),
            (
                "anthropic",
                json!({ "kind": "bedrock", "protocol": "bedrock", "auth": "bearer",
                        "region": "us-west-2" }),
                Speech::Bedrock,
                "https://bedrock-runtime.us-west-2.amazonaws.com/model/test-model/converse",
                bearer,
            ),
            (
                "openai",
                gateway("chat", "bearer"),
                Speech::Chat,
                "https://gateway.example/v1/chat/completions",
                bearer,
            ),
            (
                "openai",
                gateway("responses", "bearer"),
                Speech::Responses,
                "https://gateway.example/v1/responses",
                bearer,
            ),
            (
                "anthropic",
                gateway("messages", "api_key"),
                Speech::Messages,
                "https://gateway.example/v1/messages",
                Some(("x-api-key", "key")),
            ),
            (
                "openai",
                json!({ "kind": "local", "protocol": "chat", "auth": "none",
                        "baseUrl": "http://localhost:8080/v1" }),
                Speech::Chat,
                "http://localhost:8080/v1/chat/completions",
                None,
            ),
            (
                "anthropic",
                json!({ "kind": "openrouter", "protocol": "messages", "auth": "bearer" }),
                Speech::Messages,
                "https://openrouter.ai/api/v1/messages",
                bearer,
            ),
        ] {
            let (done, call) = asked(provider, routing, "test-model", with(from(speech))).await;
            assert_eq!(call.url, url);
            let sent = call.credential.as_ref();
            assert_eq!(sent.map(|(name, value)| (*name, value.as_str())), key);
            assert_eq!(done.text.as_deref(), Some(ACK), "{url}");
            let tokens = (done.receipt.input_tokens, done.receipt.output_tokens);
            assert_eq!(tokens, (Some(100), Some(15)), "{url}");
            // Nobody knows what this model costs.
            assert_eq!(done.receipt.sub_cents, None);
            let is_named = call.headers.contains(&("x-title", "Paperclip"));
            assert_eq!(is_named, url.contains("openrouter.ai"));
            assert!(call.body.to_string().contains("256"));
        }
    }

    #[tokio::test]
    async fn the_cost_is_what_the_provider_says_or_its_price_list() {
        let mut body = from(Speech::OpenRouter);
        body["usage"]["cost"] = json!(0.00001);
        let (done, _) = asked("openrouter", Value::Null, "m", with(body)).await;
        assert_eq!(done.receipt.cents().as_deref(), Some("0.0010000"));
        assert_eq!(done.receipt.status(), "reported");
        let body = from(Speech::Responses);
        let (done, call) = asked("openai", Value::Null, "gpt-6-luna", with(body)).await;
        // 100 at 0.10 and 15 at 0.50 dollars a million.
        assert_eq!(done.receipt.cents().as_deref(), Some("0.0017500"));
        assert_eq!(done.receipt.status(), "estimated");
        assert_eq!(call.body["reasoning"]["effort"], "low");
        assert_eq!(call.body["input"][0]["role"], "developer");
    }

    #[tokio::test]
    async fn what_fails_or_does_not_fit_is_no_text() {
        let refused = Ok(Reply {
            status: 401,
            request_id: None,
            body: json!({ "error": { "message": "SECRET" } }),
        });
        let (done, _) = asked("openai", Value::Null, "m", refused).await;
        assert_eq!(done.error, Some("provider_auth_failed"));
        assert!(done.is_free && !format!("{done:?}").contains("SECRET"));
        let broken = Ok(Reply {
            status: 500,
            request_id: None,
            body: Value::Null,
        });
        let (done, _) = asked("openai", Value::Null, "m", broken).await;
        assert_eq!((done.is_free, done.receipt.sub_cents), (false, None));
        let (done, _) = asked("openai", Value::Null, "m", Err(Lost::TimedOut)).await;
        assert_eq!(done.error, Some("timeout"));

        let mut long = from(Speech::OpenRouter);
        long["choices"][0]["message"]["content"] = json!("x".repeat(100));
        long["usage"]["cost"] = json!(0.1);
        let mut cut = from(Speech::OpenRouter);
        cut["choices"][0]["finish_reason"] = json!("length");
        for body in [long, cut] {
            let (done, _) = asked("openrouter", Value::Null, "m", with(body)).await;
            assert_eq!((done.text, done.error), (None, Some("invalid_output")));
            assert_eq!(done.receipt.input_tokens, Some(100));
        }
    }

    #[tokio::test]
    async fn models_think_as_little_as_they_can() {
        for (model, thinking) in [
            ("claude-haiku-5-5", json!({ "type": "disabled" })),
            ("claude-sonnet-5-5", json!({ "type": "between_tools" })),
            ("claude-opus-5-5", Value::Null),
        ] {
            let body = with(from(Speech::Messages));
            let (_, call) = asked("anthropic", Value::Null, model, body).await;
            assert_eq!(call.body["thinking"], thinking, "{model}");
        }
    }

    #[test]
    fn a_name_stays_in_its_part_of_the_path() {
        assert_eq!(in_path("anthropic.claude-v1:0"), "anthropic.claude-v1%3A0");
        assert_eq!(in_path("../x?y"), "..%2Fx%3Fy");
        for (model, may) in [
            ("..", false),
            ("models/../x", false),
            ("a.b/c", true),
            ("", false),
        ] {
            assert_eq!(is_name(model), may, "{model}");
        }
    }

    #[test]
    fn a_cost_is_booked_for_the_kind_of_connection() {
        let label = |provider: &str, routing: Option<Value>| {
            let provider = provider.to_owned();
            Route { provider, routing }.label().to_owned()
        };
        assert_eq!(label("openai", None), "openai");
        assert_eq!(label("google", None), "antigravity");
        let gateway = json!({ "kind": "gateway", "protocol": "chat" });
        assert_eq!(label("openai", Some(gateway)), "chat-completions-api");
        let bedrock = json!({ "kind": "bedrock", "protocol": "bedrock" });
        assert_eq!(label("anthropic", Some(bedrock)), "bedrock");
    }
}
