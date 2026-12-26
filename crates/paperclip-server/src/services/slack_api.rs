//! What this server asks Slack for (P115; TS `chat-channels/slack/`). Only
//! Slack's own address is called, and never one that it sends us on to.

use std::time::Duration;

use paperclip_db::chat_sending::NotSent;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER};
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::routes_github_oauth::form_urlencoded_body;

const ORIGIN: &str = "https://slack.com";
/// Where Slack keeps files. The token of a bot goes nowhere else for them.
const FILES: &str = "https://files.slack.com";
const TIMEOUT: Duration = Duration::from_secs(20);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const LONGEST_CODE: usize = 60;
const LONGEST_ANSWER: usize = 1024 * 1024;
const LONGEST_PAGE: usize = 4 * 1024 * 1024;
/// In seconds, when Slack does not say how long.
const USUAL_WAIT: i64 = 60;
/// Slack said nothing by which one can tell whether it did what was asked.
pub(crate) const UNCLEAR: &str = "slack_provider_failure";
/// Slack did not do it, for a reason that is none of ours.
pub(crate) const REFUSED: &str = "slack_refused";
const LONGEST_WAIT: u64 = 24 * 60 * 60;
/// What the app of an agent has to be allowed (TS `SLACK_CHAT_BOT_SCOPES`).
pub(crate) const SCOPES: [&str; 17] = [
    "app_mentions:read",
    "assistant:write",
    "channels:history",
    "channels:read",
    "chat:write",
    "commands",
    "files:read",
    "files:write",
    "groups:history",
    "groups:read",
    "im:history",
    "im:read",
    "mpim:history",
    "mpim:read",
    "reactions:read",
    "reactions:write",
    "users:read",
];

/// Why something could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Trouble {
    /// Slack names it so.
    Refused(String),
    /// Not for so many seconds.
    Later(i64),
    /// Nothing was sent, as there was no way to Slack.
    NoWay,
    Unclear,
}

/// Slack, or what stands for it in a test.
#[derive(Debug, Clone)]
pub struct Slack {
    pub(crate) origin: String,
    pub(crate) files: String,
}

impl Default for Slack {
    fn default() -> Self {
        Self {
            origin: ORIGIN.to_owned(),
            files: FILES.to_owned(),
        }
    }
}

/// Whose a token is.
#[derive(Debug)]
pub struct Identity {
    pub team: String,
    pub user: String,
    pub name: Option<String>,
}

/// Why a message is not there, with words for people.
pub type Failure = (NotSent, String);

struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Option<Value>,
}

fn bearer(token: &str) -> Option<HeaderValue> {
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    value.set_sensitive(true);
    Some(value)
}

/// What Slack calls the matter, if that is a word that can be shown.
fn code_in(body: &Value) -> &str {
    let code = body["error"].as_str().unwrap_or_default();
    let is_word = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    match (1..=LONGEST_CODE).contains(&code.len()) && code.bytes().all(is_word) {
        true => code,
        false => "unknown_error",
    }
}

fn wait_before(tries: i64) -> time::Duration {
    let power = u32::try_from(tries.clamp(0, 6)).unwrap_or(6);
    time::Duration::seconds(2_i64.pow(power).min(60))
}

fn asked_wait(headers: &HeaderMap) -> Option<time::Duration> {
    let seconds: u64 = headers.get(RETRY_AFTER)?.to_str().ok()?.parse().ok()?;
    let seconds = i64::try_from(seconds.clamp(1, LONGEST_WAIT)).ok()?;
    Some(time::Duration::seconds(seconds))
}

/// What came of a message, by Slack's answer. The id of the message when it is
/// there.
fn outcome_of(answer: &Answer, tries: i64) -> Result<String, Failure> {
    let nothing = Value::Null;
    let body = answer.body.as_ref().unwrap_or(&nothing);
    let code = code_in(body);
    if answer.status == 429 || matches!(code, "ratelimited" | "rate_limited") {
        let after = asked_wait(&answer.headers).unwrap_or_else(|| wait_before(tries + 1));
        let later = NotSent::Later {
            after,
            is_asked: true,
        };
        return Err((
            later,
            "Slack asks to wait before the next message.".to_owned(),
        ));
    }
    let unknown = || {
        let why = "Slack did not say whether it took the message. Look in the chat.";
        Err((NotSent::Unknown, why.to_owned()))
    };
    if answer.status >= 500 {
        return unknown();
    }
    if answer.status >= 300 {
        let why = format!("Slack refused the message ({}).", answer.status);
        return Err((NotSent::Refused, why));
    }
    if body["ok"] == true {
        // It is there, but nothing can be said about it later on.
        return body["ts"]
            .as_str()
            .map_or_else(unknown, |ts| Ok(ts.to_owned()));
    }
    if body["ok"] != false {
        return unknown();
    }
    let outcome = match code {
        // Slack says of these that some of it can have been done.
        "fatal_error" | "internal_error" | "service_unavailable" => return unknown(),
        "invalid_auth" | "not_authed" | "account_inactive" | "token_revoked" | "token_expired" => {
            NotSent::SignInFailed
        }
        "channel_not_found"
        | "is_archived"
        | "channel_is_archived"
        | "thread_not_found"
        | "message_not_found" => NotSent::NoPlace,
        _ => NotSent::Refused,
    };
    Err((outcome, format!("Slack refused the message: {code}")))
}

impl Slack {
    async fn ask(&self, method: &str, token: &str, body: &Value) -> Result<Answer, Failure> {
        let failed = |outcome, why: &str| (outcome, why.to_owned());
        let Some(token) = bearer(token) else {
            return Err(failed(
                NotSent::SignInFailed,
                "The saved token of the bot cannot be used.",
            ));
        };
        let later = || {
            let outcome = NotSent::Later {
                after: wait_before(1),
                is_asked: false,
            };
            failed(outcome, "Slack could not be reached.")
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| later())?;
        let sent = client
            .post(format!("{}/api/{method}", self.origin))
            .header(AUTHORIZATION, token)
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .body(body.to_string())
            .send()
            .await;
        // Without a connection nothing went out. After that nobody knows.
        let answer = sent.map_err(|err| match err.is_connect() || err.is_builder() {
            true => later(),
            false => failed(
                NotSent::Unknown,
                "The connection to Slack broke off. Look in the chat whether the message is there.",
            ),
        })?;
        let (status, headers) = (answer.status().as_u16(), answer.headers().clone());
        let body = answer.bytes().await.ok();
        let body = body.and_then(|body| serde_json::from_slice(&body).ok());
        Ok(Answer {
            status,
            headers,
            body,
        })
    }

    /// Sends a form. Without a connection nothing went out. After that nobody
    /// knows, when nothing comes back that can be used.
    async fn form(
        &self,
        method: &str,
        fields: &[(&str, &str)],
        token: Option<HeaderValue>,
        longest: usize,
    ) -> Result<Answer, Trouble> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| Trouble::NoWay)?;
        let mut request = client
            .post(format!("{}/api/{method}", self.origin))
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form_urlencoded_body(fields));
        if let Some(token) = token {
            request = request.header(AUTHORIZATION, token);
        }
        let answer = request.send().await;
        let mut answer = answer.map_err(|err| match err.is_connect() || err.is_builder() {
            true => Trouble::NoWay,
            false => Trouble::Unclear,
        })?;
        let (status, headers) = (answer.status().as_u16(), answer.headers().clone());
        let mut body = Vec::new();
        while let Some(part) = answer.chunk().await.map_err(|_| Trouble::Unclear)? {
            body.extend_from_slice(&part);
            if body.len() > longest {
                return Err(Trouble::Unclear);
            }
        }
        let body = serde_json::from_slice(&body).ok();
        Ok(Answer {
            status,
            headers,
            body,
        })
    }

    /// Reads something with the bot of a connection.
    pub(crate) async fn read(
        &self,
        method: &str,
        fields: &[(&str, &str)],
        token: &str,
    ) -> Result<Value, Trouble> {
        Ok(self.read_with(method, fields, token).await?.0)
    }

    async fn read_with(
        &self,
        method: &str,
        fields: &[(&str, &str)],
        token: &str,
    ) -> Result<(Value, HeaderMap), Trouble> {
        let refused = |code: &str| Trouble::Refused(code.to_owned());
        let token = bearer(token).ok_or_else(|| refused("invalid_auth"))?;
        let answer = self.form(method, fields, Some(token), LONGEST_PAGE);
        let answer = answer.await?;
        let body = answer.body.unwrap_or_default();
        let code = code_in(&body);
        if answer.status == 429 || matches!(code, "ratelimited" | "rate_limited") {
            let wait = asked_wait(&answer.headers).map(time::Duration::whole_seconds);
            return Err(Trouble::Later(wait.unwrap_or(USUAL_WAIT)));
        }
        match (answer.status, body["ok"] == true) {
            (200, true) => Ok((body, answer.headers)),
            (200, false) if body["ok"] == false => Err(refused(code)),
            _ => Err(Trouble::Unclear),
        }
    }

    /// An address where Slack keeps files, if it is one.
    fn place_of_file(&self, address: &str) -> Option<reqwest::Url> {
        reqwest::Url::parse(address).ok().filter(|url| {
            let is_plain = url.username().is_empty() && url.password().is_none();
            is_plain && url.origin().ascii_serialization() == self.files
        })
    }

    /// What is in a file.
    pub(crate) async fn file(
        &self,
        address: &str,
        token: &str,
        longest: usize,
    ) -> Result<Vec<u8>, &'static str> {
        const FAILED: &str = "Slack file content is unavailable";
        let url = self.place_of_file(address);
        let url = url.ok_or("Unsupported Slack file download destination")?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| FAILED)?;
        let token = bearer(token).ok_or(FAILED)?;
        let answer = client.get(url).header(AUTHORIZATION, token).send().await;
        let mut answer = answer.map_err(|_| FAILED)?;
        if !answer.status().is_success() {
            return Err(FAILED);
        }
        let mut content = Vec::new();
        while let Some(part) = answer.chunk().await.map_err(|_| FAILED)? {
            content.extend_from_slice(&part);
            if content.len() > longest {
                return Err("Slack text file exceeds the read limit");
            }
        }
        Ok(content)
    }

    /// Brings a file to where Slack said. Nobody sees it there before it is
    /// shared, and what is not is thrown away.
    pub(crate) async fn bring(&self, address: &str, content: Vec<u8>) -> Result<(), &'static str> {
        const FAILED: &str = "Slack upload did not complete. Nothing was shared";
        let url = self.place_of_file(address);
        let url = url.ok_or("Slack returned an unsupported upload destination")?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(UPLOAD_TIMEOUT)
            .build()
            .map_err(|_| FAILED)?;
        let sent = client
            .post(url)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(content)
            .send()
            .await;
        match sent {
            Ok(answer) if answer.status().is_success() => Ok(()),
            _ => Err(FAILED),
        }
    }

    /// What the app of this token is allowed.
    pub(crate) async fn granted(&self, token: &str) -> Result<Vec<String>, Trouble> {
        let (_, headers) = self.read_with("auth.test", &[], token).await?;
        let scopes = headers.get("x-oauth-scopes");
        let scopes = scopes.and_then(|all| all.to_str().ok()).unwrap_or_default();
        let scopes = scopes.split(',').map(str::trim);
        let scopes = scopes.filter(|scope| !scope.is_empty());
        Ok(scopes.map(str::to_owned).collect())
    }

    /// Asks Slack for something of the setup of an app, with what it calls
    /// `fields`. Of what Slack answers only a code of ours is told.
    pub(crate) async fn call(
        &self,
        method: &str,
        fields: &[(&str, &str)],
        token: Option<&str>,
    ) -> Result<Value, &'static str> {
        const FAILED: &str = UNCLEAR;
        let token = token.map(|token| bearer(token).ok_or("slack_configuration_token_invalid"));
        let answer = self.form(method, fields, token.transpose()?, LONGEST_ANSWER);
        let answer = answer.await.map_err(|_| FAILED)?;
        let (status, body) = (answer.status, answer.body.unwrap_or_default());
        if status == 200 && body["ok"] == true {
            return Ok(body);
        }
        Err(match code_in(&body) {
            _ if status == 429 => "slack_setup_rate_limited",
            "ratelimited" | "rate_limited" => "slack_setup_rate_limited",
            "invalid_auth"
            | "token_expired"
            | "token_revoked"
            | "not_authed"
            | "not_allowed_token_type" => "slack_configuration_token_invalid",
            "invalid_manifest" | "invalid_app" => "slack_manifest_invalid",
            "no_permission" | "missing_scope" => "slack_setup_permission_denied",
            "app_approval_request_eligible" | "admin_approval_required" => {
                "slack_approval_required"
            }
            "app_approval_request_pending" => "slack_approval_pending",
            "app_approval_request_denied" => "slack_approval_denied",
            "unknown_error"
            | "fatal_error"
            | "internal_error"
            | "service_unavailable"
            | "request_timeout" => FAILED,
            _ if status == 200 => REFUSED,
            _ => FAILED,
        })
    }

    /// Whose token this is, when its app may do what it needs to.
    pub async fn identity(&self, token: &str) -> Result<Identity, ApiError> {
        let refused = |why: String| ApiError::validation(format!("Slack {why}"));
        let answer = self.ask("auth.test", token, &json!({})).await;
        let answer = answer.map_err(|_| refused("could not be asked about the token".into()))?;
        let body = answer.body.unwrap_or_default();
        if answer.status != 200 || body["ok"] != true {
            let code = code_in(&body);
            return Err(refused(format!("rejected the bot token: {code}")));
        }
        let granted = answer.headers.get("x-oauth-scopes");
        let granted = granted
            .and_then(|all| all.to_str().ok())
            .unwrap_or_default();
        let granted: Vec<_> = granted.split(',').map(str::trim).collect();
        let missing = SCOPES.iter().filter(|scope| !granted.contains(scope));
        let missing: Vec<_> = missing.copied().collect();
        if !missing.is_empty() {
            return Err(ApiError::detailed(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "Slack app is missing required bot scopes: {}",
                    missing.join(", ")
                ),
                "chat_provider_permissions_missing",
                json!({ "provider": "slack", "missingScopes": missing }),
            ));
        }
        let told = |key: &str| body[key].as_str().map(str::to_owned);
        let (Some(team), Some(user)) = (told("team_id"), told("user_id")) else {
            return Err(refused("did not say whose token it is".into()));
        };
        Ok(Identity {
            team,
            user,
            name: told("user"),
        })
    }

    /// Writes into a thread. The id of the message, or why it is not there.
    pub async fn write(
        &self,
        token: &str,
        (channel, thread): (&str, &str),
        text: &str,
        tries: i64,
    ) -> Result<String, Failure> {
        let mut body = json!({
            "channel": channel,
            "markdown_text": text,
            "unfurl_links": false,
            "unfurl_media": false,
        });
        if !thread.is_empty() {
            body["thread_ts"] = json!(thread);
        }
        let answer = self.ask("chat.postMessage", token, &body).await?;
        outcome_of(&answer, tries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(status: u16, body: Value) -> Result<String, NotSent> {
        let answer = Answer {
            status,
            headers: HeaderMap::new(),
            body: Some(body),
        };
        outcome_of(&answer, 0).map_err(|(outcome, _)| outcome)
    }

    #[test]
    fn only_a_clear_no_counts_as_not_sent() {
        let no = |code: &str| outcome(200, json!({ "ok": false, "error": code }));
        assert_eq!(
            outcome(200, json!({ "ok": true, "ts": "1.2" })),
            Ok("1.2".to_owned())
        );
        for unsure in [
            outcome(200, json!({ "ok": true })),
            outcome(200, Value::Null),
            outcome(503, json!({})),
            no("fatal_error"),
            no("internal_error"),
        ] {
            assert_eq!(unsure, Err(NotSent::Unknown));
        }
        assert_eq!(no("token_revoked"), Err(NotSent::SignInFailed));
        assert_eq!(no("is_archived"), Err(NotSent::NoPlace));
        assert_eq!(no("not_in_channel"), Err(NotSent::Refused));
        assert_eq!(outcome(404, json!({})), Err(NotSent::Refused));
    }

    #[test]
    fn slack_says_how_long_to_wait() {
        let mut answer = Answer {
            status: 429,
            headers: HeaderMap::from_iter([(RETRY_AFTER, HeaderValue::from_static("30"))]),
            body: None,
        };
        let later = |seconds: i64| NotSent::Later {
            after: time::Duration::seconds(seconds),
            is_asked: true,
        };
        assert_eq!(outcome_of(&answer, 0).unwrap_err().0, later(30));
        answer.headers.clear();
        assert_eq!(outcome_of(&answer, 2).unwrap_err().0, later(8));
    }

    #[test]
    fn what_slack_calls_a_matter_is_only_shown_as_a_word() {
        assert_eq!(code_in(&json!({ "error": "no_text" })), "no_text");
        for odd in [
            json!("<b>x</b>"),
            json!("x".repeat(61)),
            json!(7),
            json!(""),
        ] {
            assert_eq!(code_in(&json!({ "error": odd })), "unknown_error");
        }
    }
}
