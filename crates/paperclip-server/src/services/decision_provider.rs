//! Small questions for a model that answers with numbers instead of text
//! (W4-25; TS `services/decision-model-provider.ts`).
//!
//! What a provider says when it fails is never passed on: it can repeat the
//! question or the credential.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use paperclip_db::decision_model::Receipt;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::{Map, Value, json};

const TIMEOUT: Duration = Duration::from_secs(30);
const MOST_BYTES: usize = 1_000_000;
/// OpenAI takes 10 cents for a million tokens of these, as of 2026-10-07.
const OPENAI_SUB_CENTS_PER_TOKEN: i64 = 100;
/// That price is for questions up to this length.
const OPENAI_MOST_TOKENS: i64 = 32_000;
const MOST_TOKENS: i64 = 2_147_483_647;
const SUB_CENTS_PER_DOLLAR: f64 = 1e9;
/// No question costs this much, so it is not believed.
const MOST_DOLLARS: f64 = 10_000.0;
const MOST_ID: usize = 250;
/// Both providers round to two digits.
const ROUNDED: f64 = 0.005;
const TOLERANCE: f64 = 1e-6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionProvider {
    OpenAi,
    OpenRouter,
}

impl DecisionProvider {
    /// The one behind a connection. Only the providers themselves have such
    /// models, not what stands in for them.
    pub fn of(provider: &str, method: &str, routing: Option<&Value>) -> Option<Self> {
        if method != "api_key" {
            return None;
        }
        match (provider, routing) {
            ("openai", None) => Some(Self::OpenAi),
            ("openrouter", None) => Some(Self::OpenRouter),
            ("openrouter", Some(routing)) => {
                let is_own = routing["kind"] == "openrouter" && routing["baseUrl"].is_null();
                is_own.then_some(Self::OpenRouter)
            }
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
        }
    }

    pub fn model(self) -> &'static str {
        match self {
            Self::OpenAi => "gpt-6-luna",
            Self::OpenRouter => "typesafe/jev-1.13",
        }
    }

    fn url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1/decisions",
            Self::OpenRouter => "https://openrouter.ai/api/alpha/decisions",
        }
    }

    /// Who asks, which OpenRouter wants to know.
    fn headers(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::OpenAi => &[],
            Self::OpenRouter => &[
                ("http-referer", "https://paperclip.ing"),
                ("x-title", "Paperclip"),
                ("x-openrouter-title", "Paperclip"),
                ("x-openrouter-categories", "cloud-agent,programming-app"),
            ],
        }
    }
}

/// What may be answered.
#[derive(Debug)]
pub enum Ask {
    /// How likely it is.
    Boolean,
    /// One of these, each with what it means.
    Choice(&'static [(&'static str, &'static str)]),
    /// Where on this scale, from 0.
    Score(&'static [&'static str]),
}

impl Ask {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Boolean => "boolean",
            Self::Choice(_) => "choice",
            Self::Score(_) => "score",
        }
    }
}

#[derive(Debug)]
pub struct Question {
    pub id: &'static str,
    pub instructions: &'static str,
    pub ask: Ask,
}

/// Questions about one text.
#[derive(Debug)]
pub struct DecisionRequest {
    pub state: &'static str,
    pub questions: &'static [Question],
}

/// How it ended.
#[derive(Debug)]
pub struct Outcome {
    pub answers: Option<Map<String, Value>>,
    pub error: Option<&'static str>,
    /// The provider refused it before it did anything.
    pub is_free: bool,
    pub receipt: Receipt,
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

/// One question on its way. No `Debug`: it carries the credential.
pub struct DecisionCall {
    pub url: &'static str,
    pub key: String,
    pub headers: &'static [(&'static str, &'static str)],
    pub body: Value,
}

pub type DecisionFuture = Pin<Box<dyn Future<Output = Result<Reply, Lost>> + Send>>;

/// Injection slot (`AiKeyVerifier` precedent): tests assign a fake on
/// `AppState`.
pub trait DecisionHttp: Send + Sync {
    fn send(self: Arc<Self>, call: DecisionCall) -> DecisionFuture;
}

pub struct HttpDecisions;

async fn sent(call: DecisionCall) -> Result<Reply, Lost> {
    let lost = |err: reqwest::Error| match err.is_timeout() {
        true => Lost::TimedOut,
        false => Lost::Failed,
    };
    let bearer = HeaderValue::from_str(&format!("Bearer {}", call.key));
    let mut bearer = bearer.map_err(|_| Lost::Failed)?;
    bearer.set_sensitive(true);
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .map_err(lost)?;
    let mut request = client
        .post(call.url)
        .header(AUTHORIZATION, bearer)
        .header(CONTENT_TYPE, "application/json")
        .body(call.body.to_string());
    for (name, value) in call.headers {
        request = request.header(*name, *value);
    }
    let mut response = request.send().await.map_err(lost)?;
    let status = response.status().as_u16();
    let request_id = response.headers().get("x-request-id");
    let request_id = request_id.and_then(|id| id.to_str().ok().map(str::to_owned));
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(lost)? {
        if body.len() + chunk.len() > MOST_BYTES {
            return Err(Lost::Failed);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Reply {
        status,
        request_id,
        body: serde_json::from_slice(&body).unwrap_or_default(),
    })
}

impl DecisionHttp for HttpDecisions {
    fn send(self: Arc<Self>, call: DecisionCall) -> DecisionFuture {
        Box::pin(sent(call))
    }
}

/// Ask once. It is never asked again, as each time costs.
pub async fn ask(
    http: Arc<dyn DecisionHttp>,
    provider: DecisionProvider,
    key: String,
    request: &DecisionRequest,
) -> Outcome {
    let call = DecisionCall {
        url: provider.url(),
        key,
        headers: provider.headers(),
        body: body_of(provider, request),
    };
    outcome(provider, request, http.send(call).await)
}

fn body_of(provider: DecisionProvider, request: &DecisionRequest) -> Value {
    let model = provider.model();
    match provider {
        DecisionProvider::OpenAi => {
            let one = |question: &Question| {
                let mut one = json!({
                    "name": question.id, "instructions": question.instructions,
                });
                match question.ask {
                    Ask::Boolean => one["type"] = json!("predicate"),
                    Ask::Choice(choices) => {
                        let choice = |(value, means): &(&str, &str)| json!({ "value": value, "description": means });
                        one["type"] = json!("choice");
                        one["choices"] = choices.iter().map(choice).collect();
                    }
                    Ask::Score(levels) => {
                        let level = |(at, means): (usize, &&str)| json!({ "label": at.to_string(), "description": means });
                        one["type"] = json!("score");
                        one["levels"] = levels.iter().enumerate().map(level).collect();
                    }
                }
                one
            };
            let questions: Vec<Value> = request.questions.iter().map(one).collect();
            json!({ "model": model, "input": request.state, "questions": questions })
        }
        DecisionProvider::OpenRouter => {
            let one = |question: &Question| {
                let mut one = json!({ "instructions": question.instructions });
                match question.ask {
                    Ask::Boolean => one["type"] = json!("noul"),
                    Ask::Choice(choices) => {
                        one["type"] = json!("choice");
                        one["criteria"] = choices
                            .iter()
                            .map(|(value, means)| ((*value).to_owned(), json!(means)))
                            .collect::<Map<_, _>>()
                            .into();
                    }
                    Ask::Score(levels) => {
                        one["type"] = json!("score");
                        one["criteria"] = json!(levels);
                    }
                }
                (question.id.to_owned(), one)
            };
            let questions: Map<_, _> = request.questions.iter().map(one).collect();
            json!({ "model": model, "state": request.state, "questions": questions })
        }
    }
}

/// What it cost, as far as the provider says.
fn receipt(provider: DecisionProvider, reply: &Reply) -> Receipt {
    let usage = &reply.body["usage"];
    let tokens = |name: &str| {
        let count = usage[name].as_i64();
        count.filter(|count| (0..=MOST_TOKENS).contains(count))
    };
    let input = tokens("input_tokens");
    let request_id = reply.body["id"].as_str().or(reply.request_id.as_deref());
    let reported = usage["cost"].as_f64();
    let reported = reported.filter(|cost| (0.0..=MOST_DOLLARS).contains(cost));
    let (sub_cents, is_reported) = match provider {
        DecisionProvider::OpenRouter => {
            let cost = reported.map(|cost| (cost * SUB_CENTS_PER_DOLLAR).round() as i64);
            (cost, true)
        }
        DecisionProvider::OpenAi => {
            let priced = input.filter(|input| *input <= OPENAI_MOST_TOKENS);
            (
                priced.map(|input| input * OPENAI_SUB_CENTS_PER_TOKEN),
                false,
            )
        }
    };
    Receipt {
        input_tokens: input,
        output_tokens: tokens("output_tokens"),
        request_id: request_id.map(|id| id.chars().take(MOST_ID).collect()),
        sub_cents,
        is_reported,
    }
}

fn share(value: &Value) -> Option<f64> {
    value.as_f64().filter(|share| (0.0..=1.0).contains(share))
}

/// How likely each of the answers is, in their order. `Some(None)` when it is
/// not said, `None` when it cannot be true: each has one, and they make 1.
fn shares(raw: &Value, names: &[String]) -> Option<Option<Vec<f64>>> {
    let found: Vec<(String, f64)> = match raw {
        Value::Null => return Some(None),
        Value::Array(all) => {
            let one = |one: &Value| {
                let name = match &one["value"] {
                    Value::String(name) => name.clone(),
                    Value::Number(level) => level.to_string(),
                    _ => return None,
                };
                Some((name, share(&one["probability"])?))
            };
            all.iter().map(one).collect::<Option<_>>()?
        }
        Value::Object(all) => {
            let one = |(name, raw): (&String, &Value)| Some((name.clone(), share(raw)?));
            all.iter().map(one).collect::<Option<_>>()?
        }
        _ => return None,
    };
    if found.len() != names.len() {
        return None;
    }
    let in_order = names.iter().map(|name| {
        let found = found.iter().find(|(known, _)| known == name)?;
        Some(found.1)
    });
    let in_order: Vec<f64> = in_order.collect::<Option<_>>()?;
    let sum: f64 = in_order.iter().sum();
    let off = names.len() as f64 * ROUNDED + TOLERANCE;
    ((sum - 1.0).abs() <= off).then_some(Some(in_order))
}

fn by_name(names: &[String], shares: &[f64]) -> Value {
    let named = names.iter().zip(shares);
    let named: Map<_, _> = named
        .map(|(name, share)| (name.clone(), json!(share)))
        .collect();
    Value::Object(named)
}

/// The answer to a question, when it is one that was asked for.
fn answer(question: &Question, raw: &Value) -> Option<Value> {
    let kind = raw["type"].as_str()?;
    let mut found = match question.ask {
        Ask::Boolean => {
            let field = match kind {
                "predicate" => "probability",
                "noul" => "noul",
                _ => return None,
            };
            json!({ "type": "boolean", "probability": share(&raw[field])? })
        }
        Ask::Choice(choices) if kind == "choice" => {
            let names: Vec<String> = choices.iter().map(|one| one.0.to_owned()).collect();
            let choice = raw["choice"].as_str()?;
            let at = names.iter().position(|name| name == choice)?;
            let mut found = json!({ "type": "choice", "choice": choice });
            if let Some(shares) = shares(&raw["probabilities"], &names)? {
                // It chose what is most likely.
                if shares.iter().any(|share| *share > shares[at] + TOLERANCE) {
                    return None;
                }
                found["probabilities"] = by_name(&names, &shares);
            }
            found
        }
        Ask::Score(levels) if kind == "score" => {
            let names: Vec<String> = (0..levels.len()).map(|at| at.to_string()).collect();
            let most = levels.len().saturating_sub(1) as f64;
            let score = raw["score"].as_f64();
            let score = score.filter(|score| (0.0..=most).contains(score))?;
            let mut found = json!({ "type": "score", "score": score });
            if let Some(shares) = shares(&raw["probabilities"], &names)? {
                // It is the middle of the levels, as likely as they are.
                let at = |(at, share): (usize, &f64)| at as f64 * share;
                let mean: f64 = shares.iter().enumerate().map(at).sum();
                let off: f64 = (0..levels.len()).map(|at| at as f64 * ROUNDED).sum();
                if (mean - score).abs() > off + ROUNDED + TOLERANCE {
                    return None;
                }
                found["probabilities"] = by_name(&names, &shares);
            }
            found
        }
        _ => return None,
    };
    if let Some(confidence) = share(&raw["confidence"]) {
        found["confidence"] = json!(confidence);
    }
    Some(found)
}

/// One answer for each question and no other, or none at all.
fn answers(request: &DecisionRequest, raw: &Value) -> Option<Map<String, Value>> {
    let by_id: Vec<(&str, &Value)> = match raw {
        Value::Array(all) => {
            let named = all.iter().map(|one| Some((one["name"].as_str()?, one)));
            named.collect::<Option<_>>()?
        }
        Value::Object(all) => all.iter().map(|(id, one)| (id.as_str(), one)).collect(),
        _ => return None,
    };
    if by_id.len() != request.questions.len() {
        return None;
    }
    let one = |question: &Question| {
        let (_, raw) = by_id.iter().find(|(id, _)| *id == question.id)?;
        Some((question.id.to_owned(), answer(question, raw)?))
    };
    request.questions.iter().map(one).collect()
}

fn is_refused(body: &Value) -> bool {
    let is_refusal = |one: &Value| one["type"] == "refusal";
    is_refusal(&body["error"])
        || match &body["answers"] {
            Value::Array(all) => all.iter().any(is_refusal),
            Value::Object(all) => all.values().any(is_refusal),
            _ => false,
        }
}

fn outcome(
    provider: DecisionProvider,
    request: &DecisionRequest,
    reply: Result<Reply, Lost>,
) -> Outcome {
    let failed = |error, receipt| Outcome {
        answers: None,
        error: Some(error),
        is_free: false,
        receipt,
    };
    let reply = match reply {
        Ok(reply) => reply,
        Err(Lost::TimedOut) => return failed("timeout", Receipt::default()),
        Err(Lost::Failed) => return failed("provider_failed", Receipt::default()),
    };
    let receipt = receipt(provider, &reply);
    let is_refused = is_refused(&reply.body);
    if (200..300).contains(&reply.status) {
        return match answers(request, &reply.body["answers"]) {
            _ if is_refused => failed("refused", receipt),
            None => failed("provider_failed", receipt),
            answers => Outcome {
                answers,
                error: None,
                is_free: false,
                receipt,
            },
        };
    }
    let error = match reply.status {
        _ if is_refused => "refused",
        401 | 403 => "provider_auth_failed",
        429 => "provider_rate_limited",
        _ => "provider_failed",
    };
    // These are said before a model does anything. After other errors nobody
    // knows what it cost.
    let is_early = matches!(reply.status, 400 | 401 | 403 | 404 | 422 | 429);
    if receipt.sub_cents.is_some() || !is_early {
        return failed(error, receipt);
    }
    Outcome {
        is_free: true,
        ..failed(
            error,
            Receipt {
                input_tokens: Some(0),
                output_tokens: Some(0),
                sub_cents: Some(0),
                is_reported: false,
                ..receipt
            },
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::services::decision_model::TEST_REQUEST;

    pub(crate) fn from_openai() -> Value {
        json!({ "usage": { "input_tokens": 123, "output_tokens": 0 }, "answers": [
            { "type": "predicate", "name": "billing", "probability": 0.99 },
            { "type": "choice", "name": "team", "choice": "billing", "confidence": 0.9,
              "probabilities": [{ "value": "billing", "probability": 0.9 },
                                { "value": "technical", "probability": 0.1 }] },
            { "type": "score", "name": "severity", "score": 0.1,
              "probabilities": [{ "value": 0, "probability": 0.9 }, { "value": 1, "probability": 0.1 },
                                { "value": 2, "probability": 0 }] },
        ] })
    }

    fn from_openrouter() -> Value {
        json!({ "id": "decision-1", "usage": { "input_tokens": 123, "output_tokens": 0,
            "cost": 0.000005166 }, "answers": {
            "billing": { "type": "noul", "noul": 0.99 },
            "team": { "type": "choice", "choice": "billing", "confidence": 0.85,
                      "probabilities": { "billing": 0.9, "technical": 0.1 } },
            "severity": { "type": "score", "score": 0.1, "probabilities": { "0": 0.9, "1": 0.1, "2": 0 } },
        } })
    }

    fn after(provider: DecisionProvider, status: u16, body: Value) -> Outcome {
        let reply = Reply {
            status,
            request_id: Some("header-1".to_owned()),
            body,
        };
        outcome(provider, &TEST_REQUEST, Ok(reply))
    }

    #[test]
    fn both_providers_are_understood() {
        for (provider, body, cents, id, confidence) in [
            (
                DecisionProvider::OpenAi,
                from_openai(),
                "0.0012300",
                "header-1",
                0.9,
            ),
            (
                DecisionProvider::OpenRouter,
                from_openrouter(),
                "0.0005166",
                "decision-1",
                0.85,
            ),
        ] {
            let found = after(provider, 200, body);
            let answers = found.answers.unwrap();
            assert_eq!(
                answers["billing"],
                json!({ "type": "boolean", "probability": 0.99 })
            );
            assert_eq!(answers["team"]["choice"], "billing");
            assert_eq!(answers["team"]["confidence"], confidence);
            assert_eq!(answers["team"]["probabilities"]["technical"], 0.1);
            assert_eq!(answers["severity"]["score"], 0.1);
            assert_eq!(answers["severity"]["probabilities"]["0"], 0.9);
            assert_eq!(found.receipt.cents().as_deref(), Some(cents));
            assert_eq!(found.receipt.request_id.as_deref(), Some(id));
            assert_eq!(found.error, None);
        }
    }

    #[test]
    fn the_questions_are_sent_in_the_words_of_each() {
        let body = body_of(DecisionProvider::OpenAi, &TEST_REQUEST);
        assert_eq!(body["model"], "gpt-6-luna");
        assert!(body["input"].is_string());
        let types: Vec<_> = (0..3).map(|at| &body["questions"][at]["type"]).collect();
        assert_eq!(types, ["predicate", "choice", "score"]);
        assert_eq!(body["questions"][1]["choices"][0]["value"], "billing");
        assert_eq!(body["questions"][2]["levels"][2]["label"], "2");

        let body = body_of(DecisionProvider::OpenRouter, &TEST_REQUEST);
        assert_eq!(body["model"], "typesafe/jev-1.13");
        assert!(body["state"].is_string());
        assert_eq!(body["questions"]["billing"]["type"], "noul");
        assert!(body["questions"]["team"]["criteria"]["technical"].is_string());
        let levels = body["questions"]["severity"]["criteria"].as_array();
        assert_eq!(levels.map(Vec::len), Some(3));
    }

    #[test]
    fn an_answer_that_was_not_asked_for_is_none_but_costs() {
        let wrong = |change: fn(&mut Value)| {
            let mut body = from_openrouter();
            change(&mut body["answers"]);
            let found = after(DecisionProvider::OpenRouter, 200, body);
            assert!(found.answers.is_none());
            assert_eq!(found.receipt.status(), "reported");
            found.error
        };
        let failed = Some("provider_failed");
        assert_eq!(wrong(|all| all["team"]["choice"] = json!("other")), failed);
        assert_eq!(wrong(|all| all["billing"]["noul"] = json!(2)), failed);
        assert_eq!(wrong(|all| all["severity"]["score"] = json!(3)), failed);
        assert_eq!(wrong(|all| all["more"] = json!({})), failed);
        assert_eq!(wrong(|all| *all = json!({})), failed);
        for shares in [
            json!({ "billing": 1 }),
            json!({ "billing": 0.9, "other": 0.1 }),
            json!({ "billing": 0.9, "technical": 0.9 }),
            json!({ "billing": 0.1, "technical": 0.9 }),
        ] {
            let mut body = from_openrouter();
            body["answers"]["team"]["probabilities"] = shares;
            let found = after(DecisionProvider::OpenRouter, 200, body);
            assert_eq!(found.error, failed);
        }
        assert_eq!(wrong(|all| all["severity"]["score"] = json!(1)), failed);
        let refused = wrong(|all| all["billing"] = json!({ "type": "refusal" }));
        assert_eq!(refused, Some("refused"));
    }

    #[test]
    fn what_fails_says_nothing_of_the_provider() {
        for (status, error, is_free) in [
            (401, "provider_auth_failed", true),
            (429, "provider_rate_limited", true),
            (400, "provider_failed", true),
            (500, "provider_failed", false),
            (302, "provider_failed", false),
        ] {
            let body = json!({ "error": { "message": "PRIVATE", "type": "server_error" } });
            let found = after(DecisionProvider::OpenAi, status, body);
            assert_eq!((found.error, found.is_free), (Some(error), is_free));
            let known = if is_free { "estimated" } else { "unpriced" };
            assert_eq!(found.receipt.status(), known, "{status}");
            assert!(!format!("{found:?}").contains("PRIVATE"));
        }
        let body = json!({ "error": { "type": "refusal" } });
        let found = after(DecisionProvider::OpenAi, 400, body);
        assert_eq!((found.error, found.is_free), (Some("refused"), true));
        let lost = outcome(DecisionProvider::OpenAi, &TEST_REQUEST, Err(Lost::TimedOut));
        assert_eq!(lost.error, Some("timeout"));
        assert_eq!(lost.receipt.cents(), None);
    }

    #[test]
    fn no_price_is_made_up() {
        let cost = |provider, usage: Value| {
            let found = after(provider, 200, json!({ "usage": usage }));
            found.receipt.cents()
        };
        let (openai, openrouter) = (DecisionProvider::OpenAi, DecisionProvider::OpenRouter);
        assert_eq!(cost(openai, json!({})), None);
        assert_eq!(cost(openai, json!({ "input_tokens": 100_000 })), None);
        assert_eq!(cost(openrouter, json!({ "input_tokens": 1 })), None);
        assert_eq!(cost(openrouter, json!({ "cost": -1 })), None);
        assert_eq!(cost(openrouter, json!({ "cost": 1e300 })), None);
        let free = cost(openrouter, json!({ "cost": 0 }));
        assert_eq!(free.as_deref(), Some("0.0000000"));
    }

    #[test]
    fn only_the_providers_themselves_have_such_models() {
        let of = DecisionProvider::of;
        assert_eq!(of("openai", "subscription", None), None);
        let gateway = json!({ "kind": "gateway", "baseUrl": "https://example.com" });
        assert_eq!(of("openai", "api_key", Some(&gateway)), None);
        assert_eq!(of("anthropic", "api_key", None), None);
        let own = json!({ "kind": "openrouter" });
        let found = of("openrouter", "api_key", Some(&own));
        assert_eq!(found, Some(DecisionProvider::OpenRouter));
    }
}
