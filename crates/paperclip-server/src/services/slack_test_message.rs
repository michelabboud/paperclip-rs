//! Sends somebody a message in Slack to try a connection (P120, plan
//! `docs/plans/parity/p120-slack-test-message.md`; TS
//! `connectors/slack/test-message.ts`).
//!
//! Choosing an account from the list does not prove whose it is. So an account
//! that is not known yet only gets an invitation, which its owner answers.

use axum::http::StatusCode;
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use paperclip_db::ChatEndpointRow;
use paperclip_db::chat_slack_test::{SlackTestOf, SlackTestTurn};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::slack_api::Slack;
use super::slack_app::{is_a_person, is_name, known_as, origin};
use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_chat::{ingress_plaintext, obj, reject_unknown_keys};
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;

const LONGEST_CURSOR: usize = 512;
const LONGEST_ACCOUNT: usize = 64;
const ACCOUNTS_ON_A_PAGE: &str = "200";
const INVITED_FOR: Duration = Duration::minutes(10);

#[derive(Debug)]
pub(crate) struct Asked {
    request: Uuid,
    account: Option<String>,
    /// Where the list of accounts goes on.
    cursor: Option<String>,
}

pub(crate) fn read(body: &Value) -> Result<Asked, ApiError> {
    let sent = obj(body)?;
    reject_unknown_keys(sent, &["requestId", "slackUserId", "accountCursor"])?;
    let field = |name: &str, is_good: fn(&str) -> bool| match sent.get(name) {
        None => Ok(None),
        Some(Value::String(text)) if is_good(text) => Ok(Some(text.clone())),
        Some(_) => Err(ApiError::validation(format!("{name} is not valid"))),
    };
    let request = field("requestId", |_| true)?.and_then(|id| Uuid::parse_str(&id).ok());
    Ok(Asked {
        request: request.ok_or_else(|| ApiError::validation("requestId must be a UUID"))?,
        account: field("slackUserId", |id| {
            id.len() <= LONGEST_ACCOUNT && is_name(id, b"UW")
        })?,
        cursor: field("accountCursor", |at| {
            (1..=LONGEST_CURSOR).contains(&at.len())
        })?,
    })
}

/// A connection that can send, with the token of its bot.
struct Sender<'a> {
    state: &'a AppState,
    actor: &'a Actor,
    endpoint: &'a ChatEndpointRow,
    workspace: &'a str,
    agent: String,
    person: String,
    token: String,
    slack: &'a Slack,
}

impl Sender<'_> {
    async fn call(&self, method: &str, fields: &[(&str, &str)]) -> Result<Value, ApiError> {
        let answer = self.slack.call(method, fields, Some(&self.token)).await;
        answer.map_err(|code| {
            tracing::warn!(code, method, endpoint = %self.endpoint.id, "Slack did not do it");
            ApiError::validation(
                "Slack could not complete this request. Check the connection and try again.",
            )
        })
    }

    /// Whom somebody can say they are.
    async fn accounts(&self, cursor: Option<&str>) -> Result<Value, ApiError> {
        let mut fields = vec![("limit", ACCOUNTS_ON_A_PAGE)];
        fields.extend(cursor.map(|at| ("cursor", at)));
        let page = self.call("users.list", &fields).await?;
        let named = |user: &Value| {
            let mut names = ["real_name", "name", "id"].into_iter();
            let name = names.find_map(|name| user[name].as_str().filter(|name| !name.is_empty()));
            json!({ "id": user["id"], "name": name })
        };
        let people = page["members"].as_array().into_iter().flatten();
        let people = people.filter(|user| is_a_person(user, self.workspace));
        let next = page["response_metadata"]["next_cursor"].as_str();
        Ok(json!({
            "status": "connection_required",
            "accounts": people.map(named).collect::<Vec<_>>(),
            "nextCursor": next.filter(|next| !next.is_empty()),
        }))
    }

    /// Writes to an account. The chat where the message is.
    async fn write(&self, fields: &[(&str, &str)]) -> Result<String, ApiError> {
        let mut all = vec![("unfurl_links", "false"), ("unfurl_media", "false")];
        all.extend(fields);
        let answer = self.call("chat.postMessage", &all).await?;
        let chat = answer["channel"].as_str().filter(|id| is_name(id, b"D"));
        match (chat, answer["ts"].as_str()) {
            (Some(chat), Some(_)) => Ok(chat.to_owned()),
            _ => Err(ApiError::validation("Slack did not confirm the message")),
        }
    }

    async fn note(&self, what: &str, account: &str) {
        let (company, id) = (self.endpoint.company_id, self.endpoint.id);
        let details = json!({ "endpointId": id, "slackUserId": account });
        let (action, entity) = (format!("chat_slack.{what}"), ("chat_endpoint", id));
        note_change(self.state, self.actor, company, &action, entity, &details).await;
    }

    /// The turn to send something, which only one gets.
    async fn turn(&self, of: SlackTestOf<'_>, account: &str) -> Result<Uuid, ApiError> {
        match self.state.store.begin_slack_test(of, account).await? {
            SlackTestTurn::Yours(id) => Ok(id),
            SlackTestTurn::TooMany => Err(ApiError::too_many_requests(
                "Wait a minute before sending another test message",
            )),
            SlackTestTurn::Taken => Err(maybe_sent()),
        }
    }

    /// Asks whose account it is to say so here, by a link that only they get.
    async fn invite(
        &self,
        of: SlackTestOf<'_>,
        (account, principal): (&str, Uuid),
    ) -> Result<OffsetDateTime, ApiError> {
        let (store, origin) = (&self.state.store, origin(self.state)?);
        let turn = self.turn(of, account).await?;
        let until = paperclip_domain::now() + INVITED_FOR;
        let sent = async {
            let mut raw = [0_u8; 32];
            getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
            let secret = BASE64_URL_SAFE_NO_PAD.encode(raw);
            let hash = sha256_hex(&secret);
            let whose = (principal, self.person.as_str());
            let made = store.invite_slack_account(self.endpoint, whose, (&hash, until));
            if !made.await? {
                return Err(has_a_link());
            }
            let what = format!(
                "Connect your Slack account to {} in Paperclip to receive your test message.",
                self.agent
            );
            let link = format!(
                "<{origin}/chat-identity/confirm?token={secret}|Connect my account> to receive \
                 your test message."
            );
            let blocks = json!([
                { "type": "section", "text": { "type": "plain_text", "text": what } },
                { "type": "section", "text": { "type": "mrkdwn", "text": link } },
            ])
            .to_string();
            let fields = [
                ("channel", account),
                ("text", what.as_str()),
                ("blocks", blocks.as_str()),
            ];
            self.write(&fields).await
        };
        let sent: Result<String, ApiError> = sent.await;
        let kept = sent.as_deref().ok().map(|chat| (chat, Some(until)));
        store.end_slack_test(turn, kept).await?;
        sent.map_err(|err| {
            if matches!(err, ApiError::Conflict(_)) {
                // Nothing went out.
                return err;
            }
            tracing::error!(%err, endpoint = %self.endpoint.id, "an invitation was not confirmed");
            ApiError::validation(
                "Invitation delivery was not confirmed. Check Slack before requesting another.",
            )
        })?;
        self.note("test_message_invited", account).await;
        Ok(until)
    }
}

fn has_a_link() -> ApiError {
    ApiError::conflict("This Slack account has an existing link")
}

fn maybe_sent() -> ApiError {
    ApiError::conflict(
        "This message may already have been sent. Check your Slack DMs before sending another.",
    )
}

fn where_it_is(workspace: &str, chat: &str) -> Value {
    let url = format!("https://app.slack.com/client/{workspace}/{chat}");
    json!({ "status": "sent", "slackUrl": url })
}

fn waits_for_them(principal: Uuid, until: &str) -> Value {
    json!({ "status": "connection_pending", "principalId": principal, "expiresAt": until })
}

/// Sends the message, or tells what is missing for it: whose account it is, or
/// that they agree.
pub(crate) async fn send(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
    asked: &Asked,
    slack: &Slack,
) -> Result<Value, ApiError> {
    let store = &state.store;
    let is_open = matches!(endpoint.status.as_str(), "active" | "verifying");
    let workspace = endpoint.provider_account_id.as_deref();
    let (true, true, Some(workspace)) = (is_open, endpoint.allow_direct_messages, workspace) else {
        return Err(ApiError::conflict(
            "Enable direct messages on an active Slack connection first",
        ));
    };
    let person = board_user_id(actor);
    let member = store.find_membership(endpoint.company_id, "user", &person);
    let is_member = member.await?.is_some_and(|one| {
        one["status"] == "active" && one["membershipRole"].as_str().unwrap_or_default() != "viewer"
    });
    if !is_member {
        return Err(ApiError::forbidden(
            "An active Paperclip account is required",
        ));
    }
    let message = SlackTestOf {
        endpoint,
        person: &person,
        request: asked.request,
        is_invitation: false,
    };
    if let Some(before) = store.slack_test(message).await? {
        let chat = before.chat.filter(|_| before.is_sent);
        return Ok(where_it_is(workspace, &chat.ok_or_else(maybe_sent)?));
    }
    let invitation = SlackTestOf {
        is_invitation: true,
        ..message
    };
    let invited = store.slack_test(invitation).await?;
    let to_whom = invited.as_ref().map(|one| one.account.clone());
    if let (Some(to_whom), Some(account)) = (&to_whom, &asked.account)
        && to_whom != account
    {
        return Err(ApiError::conflict(
            "This request already invited a different Slack account",
        ));
    }
    let token = ingress_plaintext(state, endpoint, endpoint.bot_token_secret_id).await;
    let sender = Sender {
        state,
        actor,
        endpoint,
        workspace,
        agent: store.get_agent(endpoint.assigned_agent_id).await?.name,
        person: person.clone(),
        token: token.ok_or_else(|| {
            ApiError::conflict("Reconnect this Slack app before sending a message")
        })?,
        slack,
    };
    let known = store.slack_accounts_of(endpoint, &person).await?;
    let only = match known.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    };
    let Some(account) = asked.account.clone().or(to_whom).or(only) else {
        return sender.accounts(asked.cursor.as_deref()).await;
    };
    let fields = [("user", account.as_str())];
    let user = sender.call("users.info", &fields).await?["user"].take();
    if user["id"] != json!(account) || !is_a_person(&user, workspace) {
        return Err(ApiError::validation(
            "Choose your personal Slack account in this workspace",
        ));
    }
    let principal = known_as(state, endpoint.company_id, workspace, &user).await?;
    if !known.contains(&account) {
        if store
            .is_slack_account_taken(endpoint, principal, &sender.person)
            .await?
        {
            return Err(has_a_link());
        }
        let Some(invited) = invited else {
            let until = sender.invite(invitation, (&account, principal)).await?;
            let until = paperclip_db::fmt_time(until);
            return Ok(waits_for_them(principal, &until));
        };
        let until = invited.until.filter(|_| invited.is_sent).ok_or_else(|| {
            ApiError::conflict(
                "The invitation may already have been sent. Check Slack before requesting \
                 another.",
            )
        })?;
        if until <= paperclip_db::fmt_time(paperclip_domain::now()) {
            return Err(ApiError::conflict(
                "The Slack invitation expired. Request a new test message.",
            ));
        }
        return Ok(waits_for_them(principal, &until));
    }
    let whose = (endpoint.company_id, endpoint.id);
    store.link_slack_account(whose, principal, &person).await?;
    let turn = sender.turn(message, &account).await?;
    let text = format!(
        "Hi, I’m {}. This is your test message. Reply here to talk to me.",
        sender.agent
    );
    let fields = [("channel", account.as_str()), ("text", text.as_str())];
    let sent = sender.write(&fields).await;
    let kept = sent.as_deref().ok().map(|chat| (chat, None));
    store.end_slack_test(turn, kept).await?;
    let chat = sent.map_err(|_| {
        ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Delivery was not confirmed. Check your Slack DMs before sending another test message.",
            "slack_test_message_unconfirmed",
            json!({}),
        )
    })?;
    sender.note("test_message_sent", &account).await;
    Ok(where_it_is(workspace, &chat))
}

#[cfg(test)]
mod tests {
    use super::super::slack_app::tests::{AppMaker, installed};
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        async fn tests_slack(
            &self,
            by: &Actor,
            endpoint: Uuid,
            asked: Value,
            slack: &Slack,
        ) -> Result<Value, ApiError> {
            let endpoint = self.state.store.get_chat_endpoint(endpoint).await?;
            send(&self.state, by, &endpoint, &read(&asked)?, slack).await
        }
    }

    fn list_ann(maker: &AppMaker) {
        let ann = json!({
            "id": "UANN", "team_id": "T1", "real_name": "Ann", "is_bot": false,
        });
        let mut bot = ann.clone();
        bot["id"] = json!("UHELPER");
        bot["is_bot"] = json!(true);
        let mut guest = ann.clone();
        guest["id"] = json!("UGUEST");
        guest["team_id"] = json!("T2");
        maker.says(
            "users.list",
            json!({
                "ok": true,
                "members": [ann, bot, guest],
                "response_metadata": { "next_cursor": "more" },
            }),
        );
    }

    #[tokio::test]
    async fn a_test_message_goes_out_once() {
        let (w, id, maker, slack) = installed().await;
        let asked = json!({ "requestId": Uuid::now_v7() });
        for _ in 0..2 {
            let sent = w.tests_slack(&w.ann, id, asked.clone(), &slack).await;
            let there = json!({
                "status": "sent",
                "slackUrl": "https://app.slack.com/client/T1/D1",
            });
            assert_eq!(sent.unwrap(), there);
        }
        assert_eq!(maker.times("chat.postMessage"), 1);
        let (_, sent, token) = maker.last("chat.postMessage");
        assert_eq!(sent["channel"], "UANN");
        assert_eq!(token, "Bearer xoxb-good");

        // Nor again when nobody knows what became of it.
        maker.says(
            "chat.postMessage",
            json!({ "ok": false, "error": "fatal_error" }),
        );
        let asked = json!({ "requestId": Uuid::now_v7() });
        let told = w.tests_slack(&w.ann, id, asked.clone(), &slack).await;
        assert_eq!(status_of(told), 422);
        maker.is_itself_again();
        let told = w.tests_slack(&w.ann, id, asked, &slack).await;
        assert_eq!(status_of(told), 409);
        assert_eq!(maker.times("chat.postMessage"), 2);

        // And not too many.
        for status in [200, 200, 200, 429] {
            let asked = json!({ "requestId": Uuid::now_v7() });
            let told = w.tests_slack(&w.ann, id, asked, &slack).await;
            assert_eq!(status_of(told), status);
        }
        assert_eq!(maker.times("chat.postMessage"), 5);
    }

    #[tokio::test]
    async fn an_account_is_only_linked_by_whose_it_is() {
        let (w, id, maker, slack) = installed().await;
        list_ann(&maker);
        let request = Uuid::now_v7();
        let asked = json!({ "requestId": request });
        let told = w.tests_slack(&w.ben, id, asked, &slack).await.unwrap();
        assert_eq!(told["status"], "connection_required");
        assert_eq!(told["accounts"], json!([{ "id": "UANN", "name": "Ann" }]));
        assert_eq!(told["nextCursor"], "more");

        // It is Ann's.
        let chosen = json!({ "requestId": request, "slackUserId": "UANN" });
        let told = w.tests_slack(&w.ben, id, chosen.clone(), &slack).await;
        assert_eq!(status_of(told), 409);
        assert_eq!(maker.times("chat.postMessage"), 0);

        // Nobody's yet: whoever has the account has to agree.
        w.run("DELETE FROM chat_identity_links", &[]).await;
        for _ in 0..2 {
            let told = w.tests_slack(&w.ben, id, chosen.clone(), &slack).await;
            assert_eq!(told.unwrap()["status"], "connection_pending");
        }
        assert_eq!(maker.times("chat.postMessage"), 1);
        let (_, sent, _) = maker.last("chat.postMessage");
        assert_eq!(sent["channel"], "UANN");
        assert!(!sent["text"].contains("token="));
        let (_, secret) = sent["blocks"].split_once("confirm?token=").unwrap();
        let (secret, _) = secret.split_once('|').unwrap();
        let store = &w.state.store;
        let hash = sha256_hex(secret);
        let link = store.get_pending_identity_link_by_token_hash(&hash);
        let link = link.await.unwrap().unwrap();
        assert_eq!((link.endpoint_id, link.paperclip_user_id), (id, None));
        let other = json!({ "requestId": request, "slackUserId": "UOTHER" });
        let told = w.tests_slack(&w.ben, id, other, &slack).await;
        assert_eq!(status_of(told), 409);

        // One that was taken off the connection stays off it.
        w.run("UPDATE chat_identity_links SET status = 'revoked'", &[])
            .await;
        let again = json!({ "requestId": Uuid::now_v7(), "slackUserId": "UANN" });
        let told = w.tests_slack(&w.ben, id, again, &slack).await;
        assert_eq!(status_of(told), 409);
        assert_eq!(maker.times("chat.postMessage"), 1);
    }

    #[tokio::test]
    async fn a_resting_connection_sends_no_test() {
        let (w, id, maker, slack) = installed().await;
        let asked = || json!({ "requestId": Uuid::now_v7() });
        for sql in [
            "UPDATE chat_endpoints SET allow_direct_messages = 0",
            "UPDATE chat_endpoints SET allow_direct_messages = 1, status = 'paused'",
        ] {
            w.run(sql, &[]).await;
            let told = w.tests_slack(&w.ann, id, asked(), &slack).await;
            assert_eq!(status_of(told), 409);
        }
        w.run("UPDATE chat_endpoints SET status = 'active'", &[])
            .await;
        w.run(
            "UPDATE company_memberships SET membership_role = 'viewer'",
            &[],
        )
        .await;
        let told = w.tests_slack(&w.ann, id, asked(), &slack).await;
        assert_eq!(status_of(told), 403);
        assert_eq!(maker.times("chat.postMessage"), 0);
        for bad in [
            json!({}),
            json!({ "requestId": "one" }),
            json!({ "requestId": Uuid::now_v7(), "slackUserId": "ann" }),
            json!({ "requestId": Uuid::now_v7(), "accountCursor": "" }),
            json!({ "requestId": Uuid::now_v7(), "text": "Hi" }),
        ] {
            assert_eq!(status_of(read(&bad)), 422, "{bad}");
        }
    }
}
