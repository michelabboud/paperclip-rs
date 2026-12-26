//! Sends what waits for a chat, one message after the other in each (P115,
//! plan `docs/plans/parity/p115-slack-sending.md`; TS
//! `services/chat-channels/publications/worker.ts`). Only Slack so far.

use std::time::Duration;

use paperclip_db::chat_sending::{NotSent, ToSend};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::chat_listening;
use super::secrets::global_provider;
use super::slack_api::{Failure, Slack};
use super::slack_app;
use crate::AppState;
use crate::error::ApiError;

/// Also when nobody says that a message waits: some wait for their time.
const LOOK: Duration = Duration::from_secs(5);
/// Longer than Slack is waited for, so that nobody else thinks it is lost.
const CLAIM_LASTS: time::Duration = time::Duration::minutes(2);
/// Chats that are written to at once.
const AT_ONCE: i64 = 8;
/// Slack takes 12000 characters in one message.
const LONGEST: usize = 11_000;
const FENCE: &str = "```";

static WAITS: Notify = Notify::const_new();

/// Have the messages of chats looked at at once.
pub(crate) fn message_waits() {
    WAITS.notify_one();
}

/// Where a line that is too long is best cut: after a word, or anywhere.
fn cut_at(line: &str, most: usize) -> usize {
    let end = line
        .char_indices()
        .nth(most)
        .map_or(line.len(), |(at, _)| at);
    match line[..end].rfind(' ') {
        Some(space) if space > end / 2 => space + 1,
        _ => end,
    }
}

/// A text as several messages of at most `most` characters, cut between lines
/// where that can be. Code that is cut stays code in both.
fn parts_of(text: &str, most: usize) -> Vec<String> {
    if text.chars().count() <= most {
        return vec![text.to_owned()];
    }
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut code: Option<String> = None;
    // Room to end and begin code.
    let room = most.saturating_sub(2 * FENCE.len() + 32).max(1);
    let mut rest = text;
    while !rest.is_empty() {
        let line_end = rest.find('\n').map_or(rest.len(), |at| at + 1);
        let line = &rest[..line_end];
        let has = part.chars().count();
        let is_empty = has == 0 || code.as_ref().is_some_and(|fence| part == *fence);
        if has + line.chars().count() > room {
            if !is_empty {
                if code.is_some() {
                    part.push_str(FENCE);
                }
                parts.push(std::mem::take(&mut part));
                part.push_str(code.as_deref().unwrap_or_default());
                continue;
            }
            let cut = cut_at(line, room.saturating_sub(has).max(1));
            part.push_str(&rest[..cut]);
            rest = &rest[cut..];
            if code.is_some() {
                part.push('\n');
            }
            continue;
        }
        if line.trim_start().starts_with(FENCE) {
            code = match code {
                Some(_) => None,
                // With its language, unless that is a whole text.
                None if line.len() <= 24 => Some(format!("{}\n", line.trim_end())),
                None => Some(format!("{FENCE}\n")),
            };
        }
        part.push_str(line);
        rest = &rest[line_end..];
    }
    if !part.trim().is_empty() {
        parts.push(part);
    }
    parts.retain(|part| !part.trim().is_empty());
    parts
}

async fn token_of(state: &AppState, one: &ToSend) -> Result<String, Failure> {
    let missing = || {
        let why = "The saved token of the bot cannot be read. Connect Slack again.";
        (NotSent::SignInFailed, why.to_owned())
    };
    let saved = state
        .store
        .get_active_company_secret(one.company, one.bot_token);
    let saved = saved.await;
    let saved = saved.map_err(|err| {
        tracing::warn!(%err, "the token of a Slack bot could not be looked up");
        let later = NotSent::Later {
            after: time::Duration::seconds(10),
            is_asked: false,
        };
        (
            later,
            "The token of the bot could not be looked up.".to_owned(),
        )
    })?;
    let saved = saved.ok_or_else(missing)?;
    let provider = global_provider(&state.config).map_err(|_| missing())?;
    let company = one.company.to_string();
    let token = provider.decrypt(&company, &saved.ciphertext);
    token.map_err(|_| missing())
}

/// Sends one message. True when another look is worth it at once.
async fn send(state: &AppState, slack: &Slack, one: &ToSend) -> Result<bool, ApiError> {
    let store = &state.store;
    let parts = parts_of(&one.text, LONGEST);
    if parts.len() > 1 {
        return Ok(store.split_message(one, &parts).await?);
    }
    let claim = Uuid::now_v7();
    let began = paperclip_domain::now();
    let until = began + CLAIM_LASTS;
    if !store.claim_message(one, claim, until).await? {
        return Ok(false);
    }
    let sent = match token_of(state, one).await {
        Ok(token) => {
            let to = (one.channel.as_str(), one.thread.as_str());
            slack.write(&token, to, &one.text, one.tries).await
        }
        Err(failure) => Err(failure),
    };
    match sent {
        // When this cannot be saved, its claim runs out and a person is asked.
        Ok(message) => {
            let is_kept = store.message_sent(one, claim, &message).await?;
            if !is_kept {
                tracing::error!(publication = %one.id, endpoint = %one.endpoint, slack_message = %message, "a message is in Slack, and its claim had run out");
            }
            Ok(is_kept)
        }
        Err((outcome, why)) => {
            tracing::warn!(publication = %one.id, endpoint = %one.endpoint, ?outcome, "a message did not go out to Slack");
            let outcome = (&outcome, why.as_str());
            store.message_not_sent(one, claim, outcome, began).await?;
            Ok(false)
        }
    }
}

/// Sends what is due until nothing is.
pub(crate) async fn send_due(
    state: &AppState,
    slack: &Slack,
    stop: &CancellationToken,
) -> Result<(), ApiError> {
    state.store.settle_lost_messages().await?;
    while !stop.is_cancelled() {
        let mut under_way = JoinSet::new();
        for one in state.store.slack_messages_to_send(AT_ONCE).await? {
            let (state, slack) = (state.clone(), slack.clone());
            under_way.spawn(async move { send(&state, &slack, &one).await });
        }
        let mut goes_on = false;
        while let Some(done) = under_way.join_next().await {
            match done {
                Ok(Ok(more)) => goes_on |= more,
                Ok(Err(err)) => tracing::error!(?err, "a message to a chat could not be handled"),
                Err(err) => tracing::error!(%err, "sending a message to a chat broke off"),
            }
        }
        if !goes_on {
            break;
        }
    }
    Ok(())
}

/// Send messages until the server stops. What is being sent then is waited for.
pub async fn watch(state: AppState, shutdown: CancellationToken) {
    let slack = Slack::default();
    let mut tick = tokio::time::interval(LOOK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
            () = WAITS.notified() => {}
        }
        let Some(_under_way) = state.drain.planned() else {
            continue;
        };
        // First what is said to agents and what they say, which is sent below.
        if let Err(err) = chat_listening::wake_agents(&state).await {
            tracing::error!(%err, "the messages from chats could not be looked through");
        }
        if let Err(err) = chat_listening::tell_chats(&state).await {
            tracing::error!(%err, "the runs that chats wait for could not be looked through");
        }
        if let Err(err) = slack_app::greet(&state, &slack, &shutdown).await {
            tracing::error!(%err, "who installed an app for Slack could not be greeted");
        }
        if let Err(err) = send_due(&state, &slack, &shutdown).await {
            tracing::error!(?err, "the messages to chats could not be looked through");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::http::{HeaderMap, StatusCode, Uri, header};
    use axum::response::{IntoResponse, Response};
    use paperclip_db::chat_sending::Settled;
    use serde_json::{Value, json};

    use super::*;
    use crate::auth::Actor;
    use crate::routes_chat::connect_slack;
    use crate::routes_summary_slots::tests::World;

    const SCOPES: &str = "app_mentions:read,assistant:write,channels:history,channels:read,\
        chat:write,commands,files:read,files:write,groups:history,groups:read,im:history,\
        im:read,mpim:history,mpim:read,reactions:read,reactions:write,users:read";

    /// Stands for Slack. It answers as told, and else takes each message.
    #[derive(Clone, Default)]
    pub(crate) struct FakeSlack {
        said: Arc<Mutex<Vec<Value>>>,
        answers: Arc<Mutex<Vec<(u16, Value)>>>,
    }

    impl FakeSlack {
        pub(crate) async fn serve(&self) -> Slack {
            let me = self.clone();
            let app = axum::Router::new().fallback(
                move |uri: Uri, headers: HeaderMap, body: String| async move {
                    me.answer(&uri, &headers, &body)
                },
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Slack {
                files: origin.clone(),
                origin,
            }
        }

        fn answer(&self, uri: &Uri, headers: &HeaderMap, body: &str) -> Response {
            let token = headers[header::AUTHORIZATION].to_str().unwrap();
            if uri.path() == "/api/auth.test" {
                let team = if token.ends_with("elsewhere") {
                    "T2"
                } else {
                    "T1"
                };
                let user = if token.ends_with("other") {
                    "UOTHER"
                } else {
                    "UBOT"
                };
                let who = json!({ "ok": true, "team_id": team, "user_id": user, "user": "bot" });
                let scopes = if token.ends_with("weak") {
                    "chat:write"
                } else {
                    SCOPES
                };
                return ([("x-oauth-scopes", scopes)], Json(who)).into_response();
            }
            assert_eq!(uri.path(), "/api/chat.postMessage");
            assert_eq!(token, "Bearer xoxb-good");
            let mut said = self.said.lock().unwrap();
            said.push(serde_json::from_str(body).unwrap());
            let taken = json!({ "ok": true, "ts": format!("9.{}", said.len()) });
            let answer = self.answers.lock().unwrap().pop();
            let (status, body) = answer.unwrap_or((200, taken));
            (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
        }

        fn answers_once(&self, status: u16, body: Value) {
            self.answers.lock().unwrap().push((status, body));
        }

        pub(crate) fn texts(&self) -> Vec<String> {
            let said = self.said.lock().unwrap();
            let text = |one: &Value| one["markdown_text"].as_str().unwrap().to_owned();
            said.iter().map(text).collect()
        }
    }

    /// A chat in Slack about a task.
    pub(crate) struct Chat {
        pub(crate) endpoint: Uuid,
        conversation: Uuid,
        task: Uuid,
    }

    impl World {
        pub(crate) async fn slack_chat(&self) -> Chat {
            let store = &self.state.store;
            let made = store.create_chat_endpoint(
                self.company,
                "slack",
                self.writer,
                None,
                None,
                None,
                None,
                None,
            );
            let endpoint = made.await.unwrap().id;
            let task = self.files_task(&self.ann, json!({ "title": "Chat" })).await;
            let made = store.create_chat_conversation(
                self.company,
                endpoint,
                task,
                "C1",
                "1.0",
                1,
                "C1",
                None,
                false,
            );
            let made = made.await.unwrap();
            Chat {
                endpoint,
                conversation: made["id"].as_str().unwrap().parse().unwrap(),
                task,
            }
        }

        pub(crate) async fn signs_in_slack(
            &self,
            by: &Actor,
            chat: &Chat,
            token: &str,
            slack: &Slack,
        ) -> Result<String, ApiError> {
            let endpoint = self.state.store.get_chat_endpoint(chat.endpoint).await?;
            let sent = json!({ "botToken": token, "signingSecret": "shh" });
            let made = connect_slack(&self.state, by, &endpoint, &sent, slack).await?;
            Ok(made.status)
        }

        async fn writes_in(&self, chat: &Chat, key: &str, text: &str) -> Uuid {
            let body = json!({ "text": text });
            let made = self.state.store.create_chat_publication(
                self.company,
                chat.endpoint,
                chat.conversation,
                chat.task,
                None,
                key,
                &body,
            );
            made.await.unwrap().0.id
        }

        pub(crate) async fn sends_all(&self, slack: &Slack) {
            let stop = CancellationToken::new();
            send_due(&self.state, slack, &stop).await.unwrap();
        }

        async fn message(&self, chat: &Chat, id: Uuid) -> paperclip_db::ChatPublicationRow {
            let store = &self.state.store;
            let found = store.get_chat_publication(self.company, chat.endpoint, None, id);
            found.await.unwrap().unwrap()
        }
    }

    #[tokio::test]
    async fn messages_go_to_the_thread_in_turn() {
        let w = World::new().await;
        let fake = FakeSlack::default();
        let slack = fake.serve().await;
        let chat = w.slack_chat().await;
        let early = w.writes_in(&chat, "early", "Before").await;
        w.sends_all(&slack).await;
        let status = w.signs_in_slack(&w.ann, &chat, "xoxb-good", &slack).await;
        assert_eq!(status.unwrap(), "verifying");
        assert_eq!(w.message(&chat, early).await.state, "failed");

        let one = w.writes_in(&chat, "one", "One").await;
        let two = w.writes_in(&chat, "two", "Two").await;
        w.sends_all(&slack).await;
        assert_eq!(fake.texts(), ["One", "Two"]);
        let said = fake.said.lock().unwrap()[0].clone();
        assert_eq!(
            (&said["channel"], &said["thread_ts"]),
            (&json!("C1"), &json!("1.0"))
        );
        let one = w.message(&chat, one).await;
        assert_eq!((one.state.as_str(), one.attempts), ("published", 1));
        assert_eq!(one.provider_message_id.as_deref(), Some("9.1"));
        assert!(w.message(&chat, two).await.published_at.is_some());

        // What was too early goes out when somebody still wants it.
        let store = &w.state.store;
        store.replay_message(w.company, early).await.unwrap();
        w.sends_all(&slack).await;
        assert_eq!(fake.texts(), ["One", "Two", "Before"]);

        // Not while it is paused.
        w.run("UPDATE chat_endpoints SET status = 'paused'", &[])
            .await;
        w.writes_in(&chat, "three", "Three").await;
        w.sends_all(&slack).await;
        assert_eq!(fake.texts().len(), 3);
    }

    #[tokio::test]
    async fn nothing_is_said_twice_when_slack_is_unclear() {
        let w = World::new().await;
        let fake = FakeSlack::default();
        let slack = fake.serve().await;
        let chat = w.slack_chat().await;
        w.signs_in_slack(&w.ann, &chat, "xoxb-good", &slack)
            .await
            .unwrap();
        fake.answers_once(500, json!({}));
        let one = w.writes_in(&chat, "one", "One").await;
        let two = w.writes_in(&chat, "two", "Two").await;
        for _ in 0..2 {
            w.sends_all(&slack).await;
        }
        assert_eq!(fake.texts(), ["One"]);
        assert_eq!(w.message(&chat, one).await.state, "delivery_unknown");
        assert_eq!(w.message(&chat, two).await.state, "pending");
        let store = &w.state.store;
        assert!(store.replay_message(w.company, one).await.is_err());
        let settled = store.settle_message(w.company, one, Settled::IsThere, "ann");
        settled.await.unwrap();
        w.sends_all(&slack).await;
        assert_eq!(fake.texts(), ["One", "Two"]);
        let again = store.settle_message(w.company, one, Settled::SendAgain, "ann");
        assert!(again.await.is_err());

        // A server that stopped meanwhile leaves the same doubt.
        let three = w.writes_in(&chat, "three", "Three").await;
        w.run(
            "UPDATE chat_publications SET state = 'streaming', claim = 'x', \
             claimed_until = '2026-01-01T00:00:00Z' WHERE state = 'pending'",
            &[],
        )
        .await;
        w.sends_all(&slack).await;
        assert_eq!(w.message(&chat, three).await.state, "delivery_unknown");
        assert_eq!(fake.texts().len(), 2);
    }

    #[tokio::test]
    async fn a_refusal_is_told_and_can_be_tried_again() {
        let w = World::new().await;
        let fake = FakeSlack::default();
        let slack = fake.serve().await;
        let chat = w.slack_chat().await;
        w.signs_in_slack(&w.ann, &chat, "xoxb-good", &slack)
            .await
            .unwrap();
        fake.answers_once(200, json!({ "ok": false, "error": "not_in_channel" }));
        let one = w.writes_in(&chat, "one", "One").await;
        w.sends_all(&slack).await;
        let told = w.message(&chat, one).await;
        assert_eq!(told.state, "failed");
        assert!(told.redacted_error.unwrap().contains("not_in_channel"));
        w.state.store.replay_message(w.company, one).await.unwrap();
        w.sends_all(&slack).await;
        assert_eq!(w.message(&chat, one).await.state, "published");

        // Where it is turned off, nothing goes out, also not later by itself.
        w.run("UPDATE chat_conversations SET is_direct_message = 1", &[])
            .await;
        w.run("UPDATE chat_endpoints SET allow_direct_messages = 0", &[])
            .await;
        let off = w.writes_in(&chat, "off", "Off").await;
        w.sends_all(&slack).await;
        w.run("UPDATE chat_endpoints SET allow_direct_messages = 1", &[])
            .await;
        w.sends_all(&slack).await;
        assert_eq!(w.message(&chat, off).await.state, "failed");
        assert_eq!(fake.texts(), ["One", "One"]);

        // Asked to wait, it waits, and that is no try.
        fake.answers_once(429, json!({ "ok": false, "error": "ratelimited" }));
        let two = w.writes_in(&chat, "two", "Two").await;
        w.sends_all(&slack).await;
        let told = w.message(&chat, two).await;
        assert_eq!((told.state.as_str(), told.attempts), ("retry", 0));
        assert!(told.next_attempt_at.is_some());
        w.run("UPDATE chat_publications SET next_attempt_at = NULL", &[])
            .await;

        fake.answers_once(200, json!({ "ok": false, "error": "token_revoked" }));
        w.sends_all(&slack).await;
        assert_eq!(w.message(&chat, two).await.state, "failed");
        let store = &w.state.store;
        let endpoint = store.get_chat_endpoint(chat.endpoint).await.unwrap();
        assert_eq!(endpoint.status, "attention");
        let status = w.signs_in_slack(&w.ann, &chat, "xoxb-good", &slack).await;
        assert_eq!(status.unwrap(), "verifying");
    }

    #[tokio::test]
    async fn slack_is_connected_by_who_may_and_with_a_fitting_token() {
        let w = World::new().await;
        let slack = FakeSlack::default().serve().await;
        let chat = w.slack_chat().await;
        for token in ["xoxb-weak", "xoxb\n-odd"] {
            let told = w.signs_in_slack(&w.ann, &chat, token, &slack).await;
            assert!(matches!(
                told,
                Err(ApiError::Detailed { .. } | ApiError::Validation(_))
            ));
        }
        w.signs_in_slack(&w.ann, &chat, "xoxb-good", &slack)
            .await
            .unwrap();
        for token in ["xoxb-elsewhere", "xoxb-other"] {
            let told = w.signs_in_slack(&w.ann, &chat, token, &slack).await;
            assert!(matches!(told, Err(ApiError::Conflict(_))));
        }
        // The bot of one agent is not that of another, and nothing is left of it.
        let second = w.slack_chat().await;
        for _ in 0..2 {
            let told = w.signs_in_slack(&w.ann, &second, "xoxb-good", &slack).await;
            let Err(ApiError::Conflict(told)) = told else {
                panic!("the bot has two agents");
            };
            assert!(told.contains("already represents"), "{told}");
        }
        // Left blank, the token stays.
        w.signs_in_slack(&w.ann, &chat, " ", &slack).await.unwrap();
        let store = &w.state.store;
        let endpoint = store.get_chat_endpoint(chat.endpoint).await.unwrap();
        let token = endpoint.bot_token_secret_id.unwrap();
        assert_eq!(endpoint.bot_external_id.as_deref(), Some("UBOT"));
        // It is kept as what a connection signs in with.
        let kept = store.secret_ever_signed_in(w.company, token).await;
        assert!(kept.unwrap().is_some());
        let saved = store.get_secret(token).await.unwrap().unwrap();
        assert!(!saved.ciphertext.contains("xoxb-good"));
    }

    #[test]
    fn a_long_text_is_cut_between_lines_and_code_stays_code() {
        assert_eq!(parts_of("short", 80), ["short"]);
        let line = "words of a line\n".repeat(20);
        let parts = parts_of(&line, 80);
        assert!(parts.iter().all(|part| part.chars().count() <= 80));
        assert_eq!(parts.concat(), line);

        let code = format!("```rust\n{}```\nEnd", "let a = 1;\n".repeat(20));
        let parts = parts_of(&code, 80);
        assert!(parts.len() > 2);
        for part in &parts[..parts.len() - 1] {
            assert!(
                part.starts_with("```rust\n") && part.ends_with("```"),
                "{part}"
            );
        }
        let long = "ä".repeat(500);
        let parts = parts_of(&long, 80);
        assert!(parts.iter().all(|part| part.chars().count() <= 80));
        assert_eq!(parts.concat(), long);
    }
}
