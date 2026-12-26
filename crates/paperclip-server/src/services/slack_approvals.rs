//! Asks a person before something is done in Slack (P124, plan
//! `docs/plans/parity/p124-approved-actions.md`).
//!
//! The card says in words what will happen, with all of the text that is sent.
//! What is done after a yes is only what was signed here.

use axum::http::StatusCode;
use paperclip_db::ToolActionRequestRow;
use paperclip_db::approved_actions::NewSlackRequest;
use paperclip_db::chat_slack_reading::SlackRights;
use paperclip_domain::new_id;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::run_wake::{one_line, quoted};
use super::slack_documents::{
    ADD_ITEM, CHANGE_ITEM, CREATE_CANVAS, CREATE_LIST, EDIT_CANVAS, EDIT_LIST, REPLACE_SECTION,
    SHARE_LIST, UPLOAD, name_of,
};
use super::slack_reading::{Reader, has_private, list_in, text_in, words};
use super::slack_writing::{Ready, key_is_used, name_in_rules, quiet, users_in};
use crate::auth::sha256_hex;
use crate::error::ApiError;
use crate::routes_tool_gateway_execution::sign_tool_arguments;
use crate::routes_tool_profiles::{stable_stringify, summarize_and_redact};

/// What the button of a card is about.
fn title_of(name: &str) -> &'static str {
    match name {
        "slack_open_dm" => "Open a direct chat in Slack",
        "slack_post_message" => "Post a message in Slack",
        "slack_update_message" => "Change a message in Slack",
        "slack_delete_message" => "Delete a message in Slack",
        "slack_add_reaction" => "Add a reaction in Slack",
        "slack_remove_reaction" => "Remove a reaction in Slack",
        "slack_add_pin" => "Pin a message in Slack",
        "slack_remove_pin" => "Unpin a message in Slack",
        "slack_add_bookmark" => "Add a bookmark in Slack",
        "slack_remove_bookmark" => "Remove a bookmark in Slack",
        "slack_set_topic" => "Set the topic of a Slack channel",
        "slack_set_purpose" => "Set the purpose of a Slack channel",
        "slack_create_channel" => "Create a Slack channel",
        "slack_invite" => "Invite people to a Slack channel",
        UPLOAD => "Upload a file to Slack",
        CREATE_CANVAS => "Create a canvas in Slack",
        EDIT_CANVAS => "Add to a canvas in Slack",
        REPLACE_SECTION => "Replace a part of a canvas in Slack",
        CREATE_LIST => "Create a list in Slack",
        ADD_ITEM => "Add to a list in Slack",
        CHANGE_ITEM => "Change a list in Slack",
        EDIT_LIST => "Rename a list in Slack",
        SHARE_LIST => "Share a list in Slack",
        _ => "Do something in Slack",
    }
}

/// A text as it stands on a card, where all who read the task see it.
fn shown(text: &str) -> String {
    let left_out = summarize_and_redact(&json!(text)).plan["redactedFieldCount"] != 0;
    match left_out {
        true => "[Left out here, as it seems to hold a secret.]".to_owned(),
        false => quoted(text),
    }
}

fn line(name: &str, value: &str) -> String {
    // One line that ends no formatting around it.
    format!("**{name}:** {}", in_line(value))
}

fn in_line(value: &str) -> String {
    let value = one_line(value).replace('`', "'");
    format!("`{value}`")
}

/// The same in another workspace, or for somebody else, is something else.
fn hash_of(name: &str, args: &Map<String, Value>, rights: &SlackRights) -> String {
    let mut meant = args.clone();
    meant.remove("endpointId");
    meant.remove("idempotencyKey");
    let whose = (rights.endpoint.id, &rights.account);
    sha256_hex(&stable_stringify(&json!([name, meant, whose])))
}

/// What an agent is told that asked for the same before.
fn told_before(request: &ToolActionRequestRow, task: &str) -> ApiError {
    let conflict = |code: &str, why: &str| {
        let status = StatusCode::CONFLICT;
        ApiError::detailed(status, why, code, json!({ "actionRequestId": request.id }))
    };
    match request.status.as_str() {
        "pending" => waits(request.id, task),
        "approved" | "executing" => conflict(
            "action_already_consumed",
            "A person approved this and it is being done. Do not ask again. You are woken with \
             what came of it.",
        ),
        "rejected" => conflict(
            "action_declined",
            "A person declined this. Do not ask for it again by yourself. When somebody wants it \
             later, ask with a new key.",
        ),
        "executed" => conflict(
            "action_already_consumed",
            "A person approved this and it was done. Do not do it again.",
        ),
        _ => conflict(
            "action_not_approved",
            "This was not done, and cannot be with this key any more. Look on the card on the \
             task why. When it is still wanted, ask with a new key.",
        ),
    }
}

fn waits(request: Uuid, task: &str) -> ApiError {
    let why = format!(
        "Tool action requires approval. A human approval card was posted on task {task}. Do not \
         retry this call now. Wrap up other work and end your run noting you are waiting on tool \
         approval (status in_review). You will be woken when it is decided; if approved, the \
         action runs automatically and your wake includes the result."
    );
    let details = json!({ "actionRequestId": request });
    ApiError::detailed(StatusCode::CONFLICT, why, "approval_required", details)
}

impl Reader<'_> {
    /// Puts a card on the task that asks for something. What it gives is what
    /// the agent is told, as nothing is done yet.
    pub(super) async fn ask_first(
        &self,
        name: &str,
        args: &Map<String, Value>,
        why: &str,
    ) -> Result<ApiError, ApiError> {
        let store = &self.state.store;
        let task = store.get_issue(self.of.task).await?;
        let task = task.identifier.unwrap_or_else(|| task.id.to_string());
        let (tool_name, hash) = (name_in_rules(name), hash_of(name, args, &self.rights));
        // Whoever it is for belongs to it.
        let key = format!(
            "slack:{}:{}:{}:{}",
            self.rights.endpoint.id,
            self.of.task,
            self.rights.account,
            text_in(args, "idempotencyKey"),
        );
        if let Some(before) = self.asked_before(&tool_name, (&key, &hash)).await? {
            return told_or_used(before, &hash, &task);
        }
        let ready = self.ready(name, args).await?;
        let preview = self.described(name, args, &ready).await?;
        let summary = summarize_and_redact(&Value::Object(args.clone())).summary;
        let (request, invocation, card) = (new_id(), new_id(), new_id());
        let signed = json!({
            "arguments": args,
            "endpoint": self.rights.endpoint.id,
            "account": self.rights.account,
        });
        let signed = sign_tool_arguments(invocation, &tool_name, &stable_stringify(&signed));
        let asks = json!({
            "version": 1,
            "prompt": format!("{}?", title_of(name)),
            "acceptLabel": "Approve action",
            "rejectLabel": "Reject action",
            "rejectRequiresReason": false,
            "allowDeclineReason": true,
            "supersedeOnUserComment": false,
            "detailsMarkdown": preview,
            "target": {
                "type": "custom",
                "key": format!("tool-action:{request}"),
                "revisionId": hash,
                "label": tool_name,
            },
            "toolAction": {
                "version": 1,
                "actionRequestId": request,
                "invocationId": invocation,
                "toolName": tool_name,
                "toolDisplayName": title_of(name),
                "connectionId": null,
                "applicationId": null,
                "appDisplayName": "Slack",
                "risk": "write",
                "previewMarkdown": preview,
                "argumentsSummaryJson": summary["summary"],
                "argumentsHash": hash,
                "expiresAt": null,
            },
        });
        let new = NewSlackRequest {
            request,
            invocation,
            card,
            tool: name,
            tool_name: &tool_name,
            key: &key,
            hash: &hash,
            summary: &summary,
            signed: &signed,
            why,
            preview: &preview,
            asks: &asks,
        };
        if !store.file_slack_request(self.of, new).await? {
            let before = self.asked_before(&tool_name, (&key, &hash)).await?;
            let before = before.ok_or_else(key_is_used)?;
            return told_or_used(before, &hash, &task);
        }
        let (agent, on) = (self.of.agent.to_string(), self.of.task.to_string());
        let details = json!({
            "interactionId": card,
            "interactionKind": "request_confirmation",
            "actionRequestId": request,
            "tool": name,
        });
        let filed = store.log_activity(
            self.of.company,
            "agent",
            &agent,
            "issue.thread_interaction_created",
            "issue",
            &on,
            Some(self.of.agent),
            Some(self.of.run),
            &details,
        );
        if let Err(err) = filed.await {
            tracing::error!(%err, %request, "that an agent asks for approval is not in the log");
        }
        self.state.log_bell.ring(self.of.company);
        Ok(waits(request, &task))
    }

    async fn asked_before(
        &self,
        tool_name: &str,
        by: (&str, &str),
    ) -> Result<Option<(ToolActionRequestRow, String)>, ApiError> {
        let store = &self.state.store;
        Ok(store.slack_request_before(self.of, tool_name, by).await?)
    }

    /// What will be done, for whoever decides on it.
    async fn described(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ready: &Ready,
    ) -> Result<String, ApiError> {
        let mut told = vec![format!("**{}**", title_of(name))];
        let text = |field: &str| text_in(args, field);
        let endpoint = &self.rights.endpoint;
        let bot = endpoint
            .name
            .as_deref()
            .or(endpoint.bot_username.as_deref());
        told.push(line("Slack connection", bot.unwrap_or("Slack")));
        // The card tells it to all who read the task, as if the agent had read
        // it there.
        let is_open = match &ready.channel {
            // Were it noted that this was told, nothing could be written in the
            // document any more.
            Some(channel) if ready.document.is_some() && has_private(channel) => false,
            Some(channel) if self.may_be_told(channel) => {
                if args.contains_key("ts") || name == "slack_remove_bookmark" {
                    self.note(channel).await?;
                }
                true
            }
            Some(_) => false,
            None => true,
        };
        match &ready.channel {
            Some(channel) if channel["is_im"] == true => {
                let whom = self.person(&self.rights.account).await?;
                told.push(format!("In the direct chat with {whom}."));
            }
            Some(_) if !is_open => {
                told.push("In a private channel, whose name is not shown here.".to_owned());
            }
            Some(channel) => {
                let private = match channel["is_private"] == true {
                    true => " (private)",
                    false => "",
                };
                let name = format!("#{}{private}", words(channel, "name"));
                told.push(line("Channel", &name));
            }
            None if name == "slack_open_dm" => {
                let whom = self.person(&self.rights.account).await?;
                told.push(format!("With {whom}."));
            }
            None => {}
        }
        if args.contains_key("thread_ts") {
            told.push("In a thread.".to_owned());
        }
        if args.contains_key("ts") {
            let found;
            let message = match &ready.message {
                Some(message) => message,
                None => {
                    found = self.one(args).await?;
                    &found["messages"][0]
                }
            };
            if message.is_null() {
                return Err(ApiError::validation(
                    "This message was not found. For a reply, also supply its parent thread_ts",
                ));
            }
            let text = match is_open {
                true => shown(words(message, "text")),
                false => "[In a private channel, so its text is not shown here.]".to_owned(),
            };
            let which = match ready.document {
                Some(_) => "The message that links it",
                None => "The message",
            };
            told.push(format!("{which}:\n\n{text}"));
        }
        if let Some(document) = &ready.document {
            told.push(match is_open {
                true => format!("The document:\n\n{}", shown(name_of(document))),
                false => {
                    "[A document in a private channel, so its name is not shown here.]".to_owned()
                }
            });
        }
        match name {
            "slack_post_message" => {
                told.push(format!("The text:\n\n{}", shown(&quiet(text("text")))));
            }
            "slack_update_message" => {
                told.push(format!("The new text:\n\n{}", shown(&quiet(text("text")))));
            }
            "slack_add_reaction" | "slack_remove_reaction" => {
                told.push(line("Reaction", text("name")));
            }
            "slack_add_bookmark" => {
                told.push(format!("The title:\n\n{}", shown(&quiet(text("title")))));
                told.push(format!("The link:\n\n{}", shown(text("link"))));
            }
            "slack_remove_bookmark" => {
                let of = [("channel_id", text("channel"))];
                let all = self.get("bookmarks.list", &of).await?;
                let mark = list_in(&all, "bookmarks").find(|one| one["id"] == text("bookmark_id"));
                let mark =
                    mark.ok_or_else(|| ApiError::validation("This bookmark was not found"))?;
                told.push(match is_open {
                    true => {
                        let (title, link) = (words(mark, "title"), words(mark, "link"));
                        format!("The bookmark:\n\n{}\n\n{}", shown(title), shown(link))
                    }
                    false => "[In a private channel, so its title and link are not shown here.]"
                        .to_owned(),
                });
            }
            "slack_set_topic" => {
                told.push(format!("The topic:\n\n{}", shown(&quiet(text("topic")))))
            }
            "slack_set_purpose" => {
                told.push(format!(
                    "The purpose:\n\n{}",
                    shown(&quiet(text("purpose")))
                ));
            }
            "slack_create_channel" => {
                told.push(line("Name", &format!("#{}", text("name"))));
                told.push(match args["is_private"] == true {
                    true => "Only who is invited sees it.".to_owned(),
                    false => "Everybody in the workspace can see and join it.".to_owned(),
                });
                told.push("The agent answers there once it is switched on in Settings.".to_owned());
            }
            "slack_invite" => {
                for user in users_in(args) {
                    told.push(format!("**Person:** {}", self.person(user).await?));
                }
            }
            UPLOAD => {
                let file = self.attachment(args).await?;
                let name = file.original_filename.as_deref().unwrap_or("attachment");
                let about = format!("{name} ({}, {} bytes)", file.content_type, file.byte_size);
                told.push(line("The attachment", &about));
                if args.contains_key("title") {
                    told.push(format!("The title:\n\n{}", shown(text("title"))));
                }
            }
            CREATE_CANVAS => {
                told.push(format!("The title:\n\n{}", shown(text("title"))));
                told.push(format!("The text:\n\n{}", shown(text("markdown"))));
            }
            EDIT_CANVAS => {
                told.push(format!("Added at its end:\n\n{}", shown(text("markdown"))));
            }
            REPLACE_SECTION => {
                told.push(line("Part", text("section_id")));
                told.push(format!("The new text:\n\n{}", shown(text("markdown"))));
            }
            CREATE_LIST | EDIT_LIST => {
                told.push(format!("The name:\n\n{}", shown(text("name"))));
            }
            ADD_ITEM | CHANGE_ITEM => {
                if name == CHANGE_ITEM {
                    told.push(line("Row", text("row_id")));
                }
                told.push(line("Column", text("column_id")));
                told.push(format!("The text:\n\n{}", shown(text("text"))));
            }
            SHARE_LIST => told.push(match text("access_level") {
                "write" => "Everybody in the channel can read and change it.".to_owned(),
                _ => "Everybody in the channel can read it.".to_owned(),
            }),
            _ => {}
        }
        Ok(told.join("\n\n"))
    }

    /// Somebody in Slack by name, as it stands on a card.
    async fn person(&self, user: &str) -> Result<String, ApiError> {
        let found = self.get("users.info", &[("user", user)]).await?;
        let found = &found["user"];
        let name = match words(found, "real_name") {
            "" => words(found, "name"),
            name => name,
        };
        Ok(in_line(&format!("{name} ({user})")))
    }
}

fn told_or_used(
    (before, is): (ToolActionRequestRow, String),
    hash: &str,
    task: &str,
) -> Result<ApiError, ApiError> {
    match is == hash {
        true => Ok(told_before(&before, task)),
        false => Err(key_is_used()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::approved_actions::{carry_out, go_on, tell_agents};
    use super::super::slack_api::Slack;
    use super::super::slack_app::tests::AppMaker;
    use super::super::slack_reading::tests::{is_channel, private_one};
    use super::super::slack_writing::tests::{may_write, says};
    use super::*;
    use crate::routes_mcp4::accept_interaction;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::routes_tool_gateway_execution::decline_action_request_inner;
    use axum::Json;
    use axum::extract::{Path, State};
    use paperclip_db::approved_actions::Decided;
    use paperclip_db::chat_slack_reading::RunOnTask;

    fn yes(person: &str) -> Decided<'_> {
        Decided {
            is_yes: true,
            person,
            reason: None,
            remembers: false,
        }
    }

    fn wrote(writer: &str, text: &str) -> Value {
        json!({ "ok": true, "messages": [{ "ts": "1.2", "user": writer, "text": text }] })
    }

    fn to_delete() -> Value {
        json!({ "channel": "C1", "ts": "1.2", "idempotencyKey": Uuid::new_v4() })
    }

    /// The request that an agent is told of.
    fn asked_for(told: Result<Value, ApiError>) -> Uuid {
        match told {
            Err(ApiError::Detailed { code, details, .. }) if code == "approval_required" => {
                id_in(&details["actionRequestId"])
            }
            other => panic!("not asked for: {other:?}"),
        }
    }

    impl World {
        async fn request(&self, id: Uuid) -> ToolActionRequestRow {
            let store = &self.state.store;
            let found = store.get_action_request_in_company(self.company, id).await;
            found.unwrap().unwrap()
        }

        /// Ann says yes, and it is done.
        async fn says_yes(&self, id: Uuid, slack: &Slack) -> ToolActionRequestRow {
            let ann = crate::routes_issues::board_user_id(&self.ann);
            let store = &self.state.store;
            let decided = store.decide_tool_action(self.company, id, yes(&ann));
            let decided = decided.await.unwrap().unwrap();
            carry_out(&self.state, &decided, slack).await.unwrap();
            self.request(id).await
        }

        async fn card_of(&self, of: RunOnTask, request: &ToolActionRequestRow) -> Value {
            let store = &self.state.store;
            let card =
                store.get_interaction(self.company, of.task, request.interaction_id.unwrap());
            card.await.unwrap().unwrap()
        }

        /// What the runs that were started for approvals are about.
        async fn heard(&self) -> Vec<Value> {
            let sql = "SELECT context_snapshot FROM heartbeat_runs \
                       WHERE invocation_source = 'issue.interaction.tool_action'";
            let all: Vec<String> = sqlx::query_scalar(sql)
                .fetch_all(self.state.store.pool())
                .await
                .unwrap();
            all.iter()
                .map(|one| serde_json::from_str(one).unwrap())
                .collect()
        }
    }

    async fn with_a_message() -> (World, RunOnTask, AppMaker, Slack) {
        let (w, of, maker, slack) = may_write().await;
        maker.says("conversations.history", wrote("UBOT", "Old words"));
        (w, of, maker, slack)
    }

    #[tokio::test]
    async fn what_a_person_approved_is_done_once_and_told() {
        let (w, of, maker, slack) = with_a_message().await;
        let wanted = to_delete();
        let delete = async |wanted: Value| {
            w.reads_slack(of, "slack_delete_message", wanted, &slack)
                .await
        };
        let id = asked_for(delete(wanted.clone()).await);
        let card = w.card_of(of, &w.request(id).await).await;
        assert_eq!(card["status"], "pending");
        let shown = card["payload"]["toolAction"]["previewMarkdown"].as_str();
        let shown = shown.unwrap();
        assert!(
            shown.contains("#general") && shown.contains("Old words"),
            "{shown}"
        );
        // Asked again, there is still one card.
        assert_eq!(asked_for(delete(wanted.clone()).await), id);
        assert_eq!(asked_for(delete(to_delete()).await), id);
        let mut other = wanted.clone();
        other["ts"] = json!("1.3");
        assert_eq!(status_of(delete(other).await), 409);
        assert_eq!(maker.times("chat.delete"), 0);

        let done = w.says_yes(id, &slack).await;
        assert_eq!(done.status, "executed");
        let (_, sent, token) = maker.last("chat.delete");
        assert_eq!(
            (sent["channel"].as_str(), sent["ts"].as_str()),
            ("C1", "1.2")
        );
        assert_eq!(token, "Bearer xoxb-good");
        let card = w.card_of(of, &done).await;
        assert_eq!(card["status"], "accepted");
        assert_eq!(card["result"]["toolAction"]["status"], "executed");
        carry_out(&w.state, &done, &slack).await.unwrap();
        assert_eq!(delete(wanted).await.unwrap()["state"], "delivered");
        assert_eq!(maker.times("chat.delete"), 1);

        // Its agent hears it once the run is over that asked.
        tell_agents(&w.state, None).await;
        assert!(w.heard().await.is_empty());
        w.end_runs().await;
        tell_agents(&w.state, None).await;
        tell_agents(&w.state, None).await;
        let heard = w.heard().await;
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0]["toolActionRequestIds"], json!([id]));
    }

    #[tokio::test]
    async fn what_a_person_declined_is_not_done() {
        let (w, of, maker, slack) = with_a_message().await;
        let wanted = to_delete();
        let tool = "slack_delete_message";
        let id = asked_for(w.reads_slack(of, tool, wanted.clone(), &slack).await);
        let no = decline_action_request_inner(&w.state, &w.ann, id, w.company, Some("Keep it"));
        no.await.unwrap();
        let told = w.reads_slack(of, tool, wanted, &slack).await.unwrap_err();
        assert_eq!(told.code(), Some("action_declined"));
        // What nobody can approve any more.
        let ann = crate::routes_issues::board_user_id(&w.ann);
        let store = &w.state.store;
        let late = store.decide_tool_action(w.company, id, yes(&ann));
        assert!(late.await.unwrap().is_none());
        carry_out(&w.state, &w.request(id).await, &slack)
            .await
            .unwrap();
        assert_ne!(
            asked_for(w.reads_slack(of, tool, to_delete(), &slack).await),
            id
        );
        assert_eq!(maker.times("chat.delete"), 0);
        // One card still waits, so the agent hears of both later.
        w.end_runs().await;
        tell_agents(&w.state, None).await;
        assert!(w.heard().await.is_empty());
    }

    #[tokio::test]
    async fn what_changed_since_holds_it_back() {
        let (w, of, maker, slack) = with_a_message().await;
        for (change, back) in [
            (
                "UPDATE chat_endpoint_resources SET enabled = 0",
                "UPDATE chat_endpoint_resources SET enabled = 1",
            ),
            (
                "UPDATE chat_identity_links SET status = 'revoked'",
                "UPDATE chat_identity_links SET status = 'linked'",
            ),
            (
                "UPDATE chat_endpoints SET status = 'paused'",
                "UPDATE chat_endpoints SET status = 'active'",
            ),
            (
                "UPDATE issues SET assignee_agent_id = NULL",
                "UPDATE issues SET assignee_agent_id = (SELECT agent_id FROM heartbeat_runs LIMIT 1)",
            ),
        ] {
            let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
            let id = asked_for(told.await);
            w.run(change, &[]).await;
            assert_eq!(w.says_yes(id, &slack).await.status, "failed", "{change}");
            w.run(back, &[]).await;
        }
        let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
        let id = asked_for(told.await);
        w.has_rule("block", json!({ "providerType": "slack" }))
            .await;
        assert_eq!(w.says_yes(id, &slack).await.status, "failed");
        w.run("DELETE FROM tool_policies", &[]).await;

        // The words are signed.
        let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
        let id = asked_for(told.await);
        w.run(
            "UPDATE tool_action_requests SET signed_arguments = 'x'",
            &[],
        )
        .await;
        assert_eq!(w.says_yes(id, &slack).await.status, "failed");

        let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
        let id = asked_for(told.await);
        w.run("UPDATE issues SET status = 'done'", &[]).await;
        assert_eq!(w.says_yes(id, &slack).await.status, "expired");
        assert_eq!(maker.times("chat.delete"), 0);
    }

    #[tokio::test]
    async fn a_rule_has_a_post_approved_and_the_card_shows_all_of_it() {
        let (w, of, maker, slack) = may_write().await;
        w.has_rule("require_approval", json!({ "riskLevel": "write" }))
            .await;
        let text = format!("{} the end", "long ".repeat(500));
        let post = says("C1", &text);
        let id = asked_for(w.reads_slack(of, "slack_post_message", post, &slack).await);
        let preview = w.request(id).await.preview_markdown.unwrap();
        assert!(preview.contains("the end"));
        w.end_runs().await;
        assert_eq!(w.says_yes(id, &slack).await.status, "executed");
        assert_eq!(maker.last("chat.postMessage").1["text"], text);
        assert_eq!(w.heard().await.len(), 1);
    }

    #[tokio::test]
    async fn a_new_channel_is_silent_and_not_for_what_is_private() {
        let (w, of, maker, slack) = may_write().await;
        let channel = json!({ "id": "C9", "name": "news" });
        maker.says(
            "conversations.create",
            json!({ "ok": true, "channel": channel }),
        );
        let new = |name: &str| json!({ "name": name, "is_private": true, "idempotencyKey": Uuid::new_v4() });
        let create = async |name: &str| {
            w.reads_slack(of, "slack_create_channel", new(name), &slack)
                .await
        };
        let id = asked_for(create("news").await);
        assert_eq!(w.says_yes(id, &slack).await.status, "executed");
        assert_eq!(maker.last("conversations.create").1["is_private"], "true");
        let store = &w.state.store;
        let rights = store.slack_rights(of, None).await.unwrap().unwrap();
        let is_on = store.is_slack_channel_on(rights.endpoint.id, "C9").await;
        assert!(!is_on.unwrap());
        let found = store.list_chat_endpoint_resources(rights.endpoint.id).await;
        assert!(found.unwrap().iter().any(|one| one.label == "#news"));

        is_channel(&maker, private_one());
        let members = json!({ "ok": true, "members": ["UANN"] });
        maker.says("conversations.members", members);
        let look = json!({ "channel": "C2" });
        let told = w.reads_slack(of, "slack_history", look, &slack).await;
        assert_eq!(status_of(told), 200);
        assert_eq!(status_of(create("more").await), 403);
    }

    #[tokio::test]
    async fn people_are_invited_by_name_and_the_bot_never() {
        let (w, of, maker, slack) = may_write().await;
        let invite = async |users: Value| {
            let wanted =
                json!({ "channel": "C1", "users": users, "idempotencyKey": Uuid::new_v4() });
            w.reads_slack(of, "slack_invite", wanted, &slack).await
        };
        assert_eq!(status_of(invite(json!(["UBEN", "UBOT"])).await), 403);
        assert_eq!(status_of(invite(json!([])).await), 422);
        let id = asked_for(invite(json!(["UANN", "UBEN"])).await);
        let preview = w.request(id).await.preview_markdown.unwrap();
        assert!(preview.contains("Ann (UANN)"), "{preview}");
        assert_eq!(w.says_yes(id, &slack).await.status, "executed");
        assert_eq!(maker.last("conversations.invite").1["users"], "UANN,UBEN");
    }

    #[tokio::test]
    async fn a_bookmark_is_shown_before_it_goes() {
        let (w, of, maker, slack) = may_write().await;
        let mark = json!({ "id": "Bk1", "title": "Plan", "link": "https://a.example" });
        maker.says("bookmarks.list", json!({ "ok": true, "bookmarks": [mark] }));
        let remove = async |id: &str| {
            let wanted = json!({
                "channel": "C1", "bookmark_id": id, "idempotencyKey": Uuid::new_v4(),
            });
            w.reads_slack(of, "slack_remove_bookmark", wanted, &slack)
                .await
        };
        assert_eq!(status_of(remove("Bk2").await), 422);
        let id = asked_for(remove("Bk1").await);
        let preview = w.request(id).await.preview_markdown.unwrap();
        assert!(preview.contains("https://a.example"), "{preview}");
        assert_eq!(w.says_yes(id, &slack).await.status, "executed");
        assert_eq!(maker.last("bookmarks.remove").1["bookmark_id"], "Bk1");
    }

    #[tokio::test]
    async fn a_restart_does_what_was_approved_and_repeats_nothing() {
        let (w, of, maker, slack) = with_a_message().await;
        let ann = crate::routes_issues::board_user_id(&w.ann);
        let store = &w.state.store;
        let ask = async || {
            let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
            let id = asked_for(told.await);
            let decided = store.decide_tool_action(w.company, id, yes(&ann));
            assert!(decided.await.unwrap().is_some());
            id
        };
        let long_ago = "UPDATE tool_action_requests SET updated_at = '2026-01-01T00:00:00.000Z'";
        let left = ask().await;
        go_on(&w.state, &slack).await.unwrap();
        assert_eq!(w.request(left).await.status, "approved");
        w.run(long_ago, &[]).await;
        go_on(&w.state, &slack).await.unwrap();
        assert_eq!(w.request(left).await.status, "executed");
        let begun = ask().await;
        assert!(
            store
                .claim_action_request_executing(w.company, begun)
                .await
                .unwrap()
        );
        w.run(long_ago, &[]).await;
        go_on(&w.state, &slack).await.unwrap();
        assert_eq!(w.request(begun).await.status, "failed");
        assert_eq!(maker.times("chat.delete"), 1);
    }

    #[tokio::test]
    async fn a_yes_on_the_card_of_the_task_counts() {
        let (w, of, _, slack) = with_a_message().await;
        let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
        let id = asked_for(told.await);
        // One that is not done outside of its run, so that nobody is asked here.
        w.run(
            "UPDATE tool_invocations SET provider_type = 'paperclip_plugin'",
            &[],
        )
        .await;
        let card = w.request(id).await.interaction_id.unwrap().to_string();
        let accept = async |by: &crate::auth::Actor, body: Value| {
            let at = Path((of.task.to_string(), card.clone()));
            accept_interaction(State(w.state.clone()), by.clone(), at, Json(body)).await
        };
        let remember = json!({ "rememberAction": true });
        assert_eq!(status_of(accept(&w.ann, remember).await), 422);
        assert_eq!(w.request(id).await.status, "pending");
        assert_eq!(status_of(accept(&w.ann, json!({})).await), 200);
        let request = w.request(id).await;
        assert_eq!(request.status, "failed");
        let card = w.card_of(of, &request).await;
        assert_eq!(card["status"], "accepted");
        let on_card = &card["result"]["toolAction"];
        assert_eq!(on_card["errorCode"], "approved_execution_unsupported");
    }

    /// Ann answers a card of the task with yes.
    async fn answers(
        w: &World,
        of: RunOnTask,
        card: &str,
    ) -> Result<(StatusCode, Json<Value>), ApiError> {
        let at = Path((of.task.to_string(), card.to_owned()));
        accept_interaction(State(w.state.clone()), w.ann.clone(), at, Json(json!({}))).await
    }

    #[tokio::test]
    async fn another_card_that_names_the_request_approves_nothing() {
        let (w, of, maker, slack) = with_a_message().await;
        let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
        let id = asked_for(told.await);
        for kind in ["request_checkbox_confirmation", "request_confirmation"] {
            let card = new_id().to_string();
            let payload = json!({
                "version": 1, "prompt": "Which colour do you like?",
                "options": [{ "id": "a", "label": "Blue" }],
                "toolAction": { "actionRequestId": id },
            });
            w.run(
                "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, payload, \
                   created_at, updated_at) \
                 SELECT ?, company_id, id, ?, ?, created_at, updated_at FROM issues WHERE id = ?",
                &[&card, kind, &payload.to_string(), &of.task.to_string()],
            )
            .await;
            assert_eq!(status_of(answers(&w, of, &card).await), 409, "{kind}");
        }
        assert_eq!(w.request(id).await.status, "pending");
        assert_eq!(maker.times("chat.delete"), 0);
    }

    #[tokio::test]
    async fn while_work_is_paused_nothing_is_told_and_nothing_piles_up() {
        let (w, of, _, slack) = with_a_message().await;
        let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
        let id = asked_for(told.await);
        w.end_runs().await;
        w.run(
            "INSERT INTO issue_tree_holds (id, company_id, root_issue_id, mode, created_at, \
               updated_at) SELECT '01900000-0000-7000-8000-000000000001', company_id, id, \
               'pause', created_at, updated_at FROM issues WHERE id = ?",
            &[&of.task.to_string()],
        )
        .await;
        assert_eq!(w.says_yes(id, &slack).await.status, "executed");
        let count = async || -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM agent_wakeup_requests")
                .fetch_one(w.state.store.pool())
                .await
                .unwrap()
        };
        let before = count().await;
        tell_agents(&w.state, None).await;
        tell_agents(&w.state, None).await;
        assert_eq!((count().await, w.heard().await.len()), (before, 0));
        w.run("UPDATE issue_tree_holds SET status = 'released'", &[])
            .await;
        tell_agents(&w.state, None).await;
        assert_eq!(w.heard().await.len(), 1);
    }

    #[tokio::test]
    async fn what_nobody_can_approve_any_more_leaves_no_card_behind() {
        let (w, of, _, slack) = with_a_message().await;
        let told = w.reads_slack(of, "slack_delete_message", to_delete(), &slack);
        let id = asked_for(told.await);
        w.run(
            "UPDATE tool_action_requests SET signed_arguments = 'x'",
            &[],
        )
        .await;
        let card = w.request(id).await.interaction_id.unwrap().to_string();
        assert_eq!(status_of(answers(&w, of, &card).await), 409);
        let request = w.request(id).await;
        assert_eq!(request.status, "cancelled");
        assert_eq!(w.card_of(of, &request).await["status"], "expired");
    }

    #[tokio::test]
    async fn a_card_shows_all_of_a_link_and_no_secret() {
        let (w, of, _, slack) = may_write().await;
        w.has_rule("require_approval", json!({ "riskLevel": "write" }))
            .await;
        let shown_of = async |link: &str| {
            let mark = json!({
                "channel": "C1", "title": "Plan", "link": link, "idempotencyKey": Uuid::new_v4(),
            });
            let id = asked_for(w.reads_slack(of, "slack_add_bookmark", mark, &slack).await);
            w.request(id).await.preview_markdown.unwrap()
        };
        let long = format!("https://good.example/{}@evil.example", "a".repeat(900));
        assert!(shown_of(&long).await.contains("@evil.example"));
        let secret = "https://a.example/?key=sk-abcdefghijklmnop1234";
        assert!(!shown_of(secret).await.contains("sk-abc"));
    }

    #[test]
    fn a_line_on_a_card_ends_nothing() {
        assert_eq!(line("Title", "a`\n# b"), "**Title:** `a' # b`");
        assert!(shown("x ``` y").starts_with("````"));
    }
}
