//! Has agents write in Slack with the bot of their connection (P122, plan
//! `docs/plans/parity/p122-slack-writing.md`; TS `connectors/slack-writes.ts`
//! and `slack-delivery.ts`).
//!
//! All of it is filed before Slack is asked. What may or may not have arrived is
//! never sent again by itself.

use paperclip_db::chat_slack_reading::{RunOnTask, SlackRights};
use paperclip_db::chat_slack_writing::{Became, Begun, NewSlackWrite, SlackWrite};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::agent_files::to_the_end;
use super::slack_api::{Slack, Trouble};
use super::slack_documents::{
    ADD_ITEM, CHANGE_ITEM, CREATE_CANVAS, CREATE_LIST, EDIT_CANVAS, EDIT_LIST, REPLACE_SECTION,
    SHARE_LIST, UPLOAD, call_for_document,
};
use super::slack_reading::{Reader, Tool, list_in, next_of, text_in, words};
use crate::AppState;
use crate::auth::sha256_hex;
use crate::error::ApiError;
use crate::routes_tool_profiles::{
    DecideInput, DecideRunContext, decide_tool_access, is_left_out, stable_stringify,
};

pub(super) const LONGEST_TEXT: usize = 12_000;
pub(super) const LONGEST_TOPIC: usize = 250;
/// What no channel is called.
pub(super) const NEW_CHANNEL: &str = "new-channel";
/// Where a message is looked for whose fate is not certain.
const MOST_PAGES: usize = 5;
/// What reads what became of something.
pub(super) const DELIVERY: &str = "slack_delivery";
const OPEN_DM: &str = "slack_open_dm";
const POST: &str = "slack_post_message";
const DELETE: &str = "slack_delete_message";
const UNMARK: &str = "slack_remove_bookmark";
const CREATE: &str = "slack_create_channel";
const INVITE: &str = "slack_invite";
/// What a person has to approve each time, whatever the rules say.
const NEEDS_A_YES: [&str; 5] = [DELETE, UNMARK, CREATE, INVITE, SHARE_LIST];
const UPDATE: &str = "slack_update_message";
const TOPIC_SCOPES: &str = "channels:write.topic|groups:write.topic";
const MANAGE_SCOPES: &str = "channels:manage|groups:write";
const NO_SECOND: &str = "Delivery remains uncertain. No duplicate was sent. Inspect Slack and \
    resolve the receipt before attempting another operation.";

/// How to write there, for the program of an agent.
pub(crate) const GUIDANCE: &str = " Write in Slack only where and what you were asked to. \
    Paperclip delivers your normal final reply to the current chat by itself, so do not post it a \
    second time. Give each operation a new UUID as idempotencyKey and use the same one when you \
    try it again. Queued or uncertain is not delivered: look with slack_delivery, and never send \
    it again with another key. Some of it a person has to approve first. A card on the task asks \
    for that by itself: do not try again then, and end your run once nothing else is left. You are \
    woken with what came of it.";

pub(super) static TOOLS: [Tool; 24] = [
    Tool {
        name: OPEN_DM,
        what: "Open or resume this bot's DM with the current task's linked requester. Returns a \
               channel ID for slack_post_message. Never opens another person's DM.",
        needs: &["idempotencyKey"],
        takes: &[],
        scopes: &["im:write"],
    },
    Tool {
        name: DELIVERY,
        what: "Inspect a durable Slack operation receipt. Queued or uncertain is not delivered; \
               never retry with a new idempotency key.",
        needs: &["actionId"],
        takes: &[],
        scopes: &[],
    },
    Tool {
        name: POST,
        what: "Send an explicitly requested message or thread reply as the bot in an allowed \
               destination. Paperclip delivers the normal final reply to the current chat \
               automatically; do not post a second copy here. Preserve the same idempotency key \
               and arguments on retries; inspect slack_delivery for queued or uncertain \
               operations.",
        needs: &["channel", "text", "idempotencyKey"],
        takes: &["thread_ts"],
        scopes: &["chat:write"],
    },
    Tool {
        name: UPDATE,
        what: "Edit a message authored by this bot.",
        needs: &["channel", "ts", "text", "idempotencyKey"],
        takes: &["thread_ts"],
        scopes: &["chat:write"],
    },
    Tool {
        name: "slack_add_reaction",
        what: "Add a bot reaction to an authorized message.",
        needs: &["channel", "ts", "name", "idempotencyKey"],
        takes: &["thread_ts"],
        scopes: &["reactions:write"],
    },
    Tool {
        name: "slack_remove_reaction",
        what: "Remove the bot's own reaction.",
        needs: &["channel", "ts", "name", "idempotencyKey"],
        takes: &["thread_ts"],
        scopes: &["reactions:write"],
    },
    Tool {
        name: "slack_add_pin",
        what: "Pin a message in an allowed channel.",
        needs: &["channel", "ts", "idempotencyKey"],
        takes: &["thread_ts"],
        scopes: &["pins:write"],
    },
    Tool {
        name: "slack_remove_pin",
        what: "Unpin a message in an allowed channel.",
        needs: &["channel", "ts", "idempotencyKey"],
        takes: &["thread_ts"],
        scopes: &["pins:write"],
    },
    Tool {
        name: "slack_add_bookmark",
        what: "Add a link bookmark to an allowed channel.",
        needs: &["channel", "title", "link", "idempotencyKey"],
        takes: &[],
        scopes: &["bookmarks:write"],
    },
    Tool {
        name: "slack_set_topic",
        what: "Update an allowed channel's topic.",
        needs: &["channel", "topic", "idempotencyKey"],
        takes: &[],
        scopes: &[TOPIC_SCOPES],
    },
    Tool {
        name: "slack_set_purpose",
        what: "Update an allowed channel's purpose.",
        needs: &["channel", "purpose", "idempotencyKey"],
        takes: &[],
        scopes: &[TOPIC_SCOPES],
    },
    Tool {
        name: DELETE,
        what: "Delete a message authored by this bot after approval.",
        needs: &["channel", "ts", "idempotencyKey"],
        takes: &["thread_ts"],
        scopes: &["chat:write"],
    },
    Tool {
        name: UNMARK,
        what: "Remove a channel bookmark after approval.",
        needs: &["channel", "bookmark_id", "idempotencyKey"],
        takes: &[],
        scopes: &["bookmarks:write"],
    },
    Tool {
        name: CREATE,
        what: "Create a channel after approval. It remains disabled for ongoing responses until a \
               person enables it in Settings.",
        needs: &["name", "is_private", "idempotencyKey"],
        takes: &[],
        scopes: &[MANAGE_SCOPES],
    },
    Tool {
        name: INVITE,
        what: "Invite people to an allowed channel after approval. Cannot invite this bot or \
               expand its own access.",
        needs: &["channel", "users", "idempotencyKey"],
        takes: &[],
        scopes: &[MANAGE_SCOPES],
    },
    Tool {
        name: UPLOAD,
        what: "Upload an existing task attachment to an explicitly requested allowed Slack destination. Use a Paperclip attachment ID, never a local path or arbitrary URL.",
        needs: &["channel", "attachmentId", "idempotencyKey"],
        takes: &["title", "thread_ts"],
        scopes: &["files:write"],
    },
    Tool {
        name: CREATE_CANVAS,
        what: "Create a canvas in an allowed channel. Availability depends on Slack plan and app permissions.",
        needs: &["channel", "title", "markdown", "idempotencyKey"],
        takes: &[],
        scopes: &["canvases:write"],
    },
    Tool {
        name: EDIT_CANVAS,
        what: "Append markdown to a canvas linked from an authorized message or created in this task.",
        needs: &["channel", "file", "markdown", "idempotencyKey"],
        takes: &["ts", "thread_ts"],
        scopes: &["canvases:write", "files:read"],
    },
    Tool {
        name: REPLACE_SECTION,
        what: "Replace one canvas section with markdown. Obtain its ID with slack_canvas_sections.",
        needs: &[
            "channel",
            "file",
            "section_id",
            "markdown",
            "idempotencyKey",
        ],
        takes: &["ts", "thread_ts"],
        scopes: &["canvases:write", "files:read"],
    },
    Tool {
        name: CREATE_LIST,
        what: "Create a bot-owned Slack list for an allowed channel; use slack_share_list after approval to grant channel access.",
        needs: &["channel", "name", "idempotencyKey"],
        takes: &[],
        scopes: &["lists:write"],
    },
    Tool {
        name: ADD_ITEM,
        what: "Create a text record in a Slack list linked from an authorized message or created in this task.",
        needs: &["channel", "file", "column_id", "text", "idempotencyKey"],
        takes: &["ts", "thread_ts"],
        scopes: &["lists:write", "files:read"],
    },
    Tool {
        name: CHANGE_ITEM,
        what: "Update a text cell of a Slack list record.",
        needs: &[
            "channel",
            "file",
            "row_id",
            "column_id",
            "text",
            "idempotencyKey",
        ],
        takes: &["ts", "thread_ts"],
        scopes: &["lists:write", "files:read"],
    },
    Tool {
        name: EDIT_LIST,
        what: "Rename a Slack list linked from a message or created in this task.",
        needs: &["channel", "file", "name", "idempotencyKey"],
        takes: &["ts", "thread_ts"],
        scopes: &["lists:write", "files:read"],
    },
    Tool {
        name: SHARE_LIST,
        what: "Share a list with its authorized channel after approval. Cannot grant workspace-wide access or ownership.",
        needs: &["channel", "file", "access_level", "idempotencyKey"],
        takes: &["ts", "thread_ts"],
        scopes: &["lists:write", "files:read"],
    },
];

/// Whether a person has to approve each use.
pub(super) fn needs_a_yes(name: &str) -> bool {
    NEEDS_A_YES.contains(&name)
}

/// Whether a tool changes something in Slack.
pub(super) fn is_write(name: &str) -> bool {
    name != DELIVERY && TOOLS.iter().any(|tool| tool.name == name)
}

const ALWAYS_ASKED: &str =
    "Slack destructive actions, channel creation, sharing and invitations require approval.";

/// As TS has a tool in its catalog. Rules can name either.
pub(super) fn name_in_rules(name: &str) -> String {
    format!("slack_bot:{name}")
}

/// Asks the rules for tools of the company whether a run may use a tool now, and
/// says why a person has to approve it, if so.
///
/// The connections of chats stand in no catalog. That an agent has one is what
/// lets it use these tools, so only what somebody made a rule of counts here.
pub(super) async fn heed_rules(
    state: &AppState,
    of: RunOnTask,
    name: &str,
    args: &Map<String, Value>,
    counts: bool,
) -> Result<Option<String>, ApiError> {
    let agent = of.agent.to_string();
    let changes = is_write(name);
    let input = DecideInput {
        company_id: of.company,
        actor_type: "agent".to_owned(),
        actor_id: agent.clone(),
        agent_id: Some(agent),
        run: Some(DecideRunContext {
            heartbeat_run_id: Some(of.run.to_string()),
            issue_id: Some(of.task.to_string()),
            ..Default::default()
        }),
        application_id: None,
        connection_id: None,
        catalog_entry_id: None,
        provider_type: Some("slack".to_owned()),
        application_key: Some("slack".to_owned()),
        upstream_tool_name: Some(name.to_owned()),
        risk_level: Some(if changes { "write" } else { "read" }.to_owned()),
        tool_name: name_in_rules(name),
        arguments: Value::Object(args.clone()),
        side_effecting: changes,
        consume_rate_limit: counts,
    };
    let outcome = decide_tool_access(&state.store, &input).await?;
    let decided = &outcome.decision;
    let why = words(decided, "explanation");
    // Nothing has to let these tools in, but a profile can leave one out.
    if is_left_out(&state.store, &outcome).await? {
        return Err(ApiError::forbidden("A tool profile leaves this tool out"));
    }
    match (words(decided, "decision"), words(decided, "reasonCode")) {
        ("allow", _) | ("deny", "deny_default") => {
            Ok(needs_a_yes(name).then(|| ALWAYS_ASKED.to_owned()))
        }
        // What is read would stand on the card, for all who read the task.
        ("require_approval", _) if !changes => Err(ApiError::forbidden(format!(
            "{why} Approval cannot be given to read in Slack, so this was not done."
        ))),
        ("require_approval", _) => Ok(Some(why.to_owned())),
        ("rate_limited", _) => Err(ApiError::too_many_requests(why)),
        _ => Err(ApiError::forbidden(why)),
    }
}

/// What a text is once it calls nobody and its links go where they say. People
/// and channels can be named, but not everybody at once.
pub(super) fn quiet(text: &str) -> String {
    let text = text.replace("<!", "&lt;!");
    let mut quiet = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find('<') {
        let (before, after) = rest.split_at(at + 1);
        quiet.push_str(before);
        rest = after;
        if let Some((to, words)) = link_in(rest)
            && seems_elsewhere(to, words)
        {
            quiet.push_str(to);
            rest = &rest[to.len() + 1 + words.len()..];
        }
    }
    quiet.push_str(rest);
    quiet
}

/// Where a link goes and with which words, if a text goes on with one after its
/// `<`.
fn link_in(text: &str) -> Option<(&str, &str)> {
    let link = &text[..text.find(['>', '<', '\n'])?];
    let is_whole = text[link.len()..].starts_with('>');
    let (to, words) = link.split_once('|')?;
    let is_link = bare(to).len() < to.len();
    (is_whole && is_link).then_some((to, words))
}

const KINDS: [&str; 3] = ["http://", "https://", "mailto:"];

/// An address without what kind it is.
fn bare(address: &str) -> &str {
    let kind = KINDS.iter().find(|kind| {
        let start = address.get(..kind.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(kind))
    });
    kind.map_or(address, |kind| &address[kind.len()..])
}

/// Whether the words of a link look like an address, and not like the beginning
/// of its own. That they stand somewhere else in it says nothing.
fn seems_elsewhere(to: &str, words: &str) -> bool {
    let (to, words) = (to.to_lowercase(), words.trim().to_lowercase());
    let plain = |address: &str| {
        let address = bare(address);
        let address = address.strip_prefix("www.").unwrap_or(address);
        address.trim_end_matches('/').to_owned()
    };
    let (its, shown) = (plain(&to), plain(&words));
    let is_start = its.strip_prefix(&shown).is_some_and(|rest| {
        // A port, and not a name before an `@`.
        let port = rest.strip_prefix(':').unwrap_or("");
        let after = port.trim_start_matches(|c: char| c.is_ascii_digit());
        let rest = if port.len() > after.len() {
            after
        } else {
            rest
        };
        rest.is_empty() || rest.starts_with(['/', '?', '#'])
    });
    let is_name = !words.contains(char::is_whitespace)
        && words
            .rsplit_once('.')
            .is_some_and(|(_, end)| end.starts_with(|c: char| c.is_alphabetic()));
    (is_name || words.contains("://") || words.contains("www.")) && !is_start
}

/// What Slack is asked for, by which name.
fn call_for(name: &str, args: &Map<String, Value>, account: &str) -> (&'static str, Fields) {
    let of = |field: &str| text_in(args, field).to_owned();
    let channel = ("channel", of("channel"));
    if let Some(call) = call_for_document(name, args) {
        return call;
    }
    match name {
        OPEN_DM => ("conversations.open", vec![("users", account.to_owned())]),
        POST => {
            let mut fields = vec![
                channel,
                ("text", quiet(&of("text"))),
                ("client_msg_id", of("idempotencyKey")),
                ("unfurl_links", "false".to_owned()),
                ("unfurl_media", "false".to_owned()),
            ];
            if args.contains_key("thread_ts") {
                fields.push(("thread_ts", of("thread_ts")));
            }
            ("chat.postMessage", fields)
        }
        UPDATE => {
            let text = ("text", quiet(&of("text")));
            ("chat.update", vec![channel, ("ts", of("ts")), text])
        }
        "slack_add_reaction" | "slack_remove_reaction" => {
            let method = match name {
                "slack_add_reaction" => "reactions.add",
                _ => "reactions.remove",
            };
            let at = ("timestamp", of("ts"));
            (method, vec![channel, at, ("name", of("name"))])
        }
        "slack_add_pin" => ("pins.add", vec![channel, ("timestamp", of("ts"))]),
        "slack_remove_pin" => ("pins.remove", vec![channel, ("timestamp", of("ts"))]),
        "slack_add_bookmark" => (
            "bookmarks.add",
            vec![
                ("channel_id", of("channel")),
                ("title", quiet(&of("title"))),
                ("type", "link".to_owned()),
                ("link", of("link")),
            ],
        ),
        "slack_set_topic" => (
            "conversations.setTopic",
            vec![channel, ("topic", quiet(&of("topic")))],
        ),
        DELETE => ("chat.delete", vec![channel, ("ts", of("ts"))]),
        UNMARK => (
            "bookmarks.remove",
            vec![
                ("channel_id", of("channel")),
                ("bookmark_id", of("bookmark_id")),
            ],
        ),
        CREATE => {
            let is_private = args.get("is_private").is_some_and(|is| *is == true);
            let is_private = ("is_private", is_private.to_string());
            (
                "conversations.create",
                vec![("name", of("name")), is_private],
            )
        }
        INVITE => {
            let users: Vec<_> = users_in(args).collect();
            (
                "conversations.invite",
                vec![channel, ("users", users.join(","))],
            )
        }
        _ => (
            "conversations.setPurpose",
            vec![channel, ("purpose", quiet(&of("purpose")))],
        ),
    }
}

pub(super) type Fields = Vec<(&'static str, String)>;

pub(super) fn users_in(args: &Map<String, Value>) -> impl Iterator<Item = &str> {
    let users = args.get("users").and_then(Value::as_array);
    users.into_iter().flatten().filter_map(Value::as_str)
}

/// What is kept of Slack's answer.
fn receipt_of(answer: &Value) -> Value {
    let channel = match &answer["channel"] {
        Value::String(id) => json!(id),
        channel => channel["id"].clone(),
    };
    let all = [
        ("channel", channel),
        ("ts", answer["ts"].clone()),
        ("bookmarkId", answer["bookmark"]["id"].clone()),
        ("canvasId", answer["canvas_id"].clone()),
        ("listId", answer["list_id"].clone()),
        // Without its columns nothing can be written into a list.
        ("listSchema", answer["list_metadata"]["schema"].clone()),
        ("itemId", answer["item"]["id"].clone()),
        ("fileIds", files_in(answer)),
    ];
    let known = all.into_iter().filter(|(_, value)| !value.is_null());
    known
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

fn files_in(answer: &Value) -> Value {
    let ids: Vec<_> = list_in(answer, "files").map(|file| &file["id"]).collect();
    match ids.is_empty() {
        true => Value::Null,
        false => json!(ids),
    }
}

/// Whether Slack, when it says this, can have done it all the same.
fn is_unclear(code: &str) -> bool {
    matches!(
        code,
        "fatal_error"
            | "internal_error"
            | "service_unavailable"
            | "request_timeout"
            | "unknown_error"
    )
}

/// What an agent is told of something that was to be done.
fn shown(write: &SlackWrite) -> Value {
    let state = match write.status.as_str() {
        "done" => "delivered",
        "sending" => "processing",
        other => other,
    };
    let mut told = json!({
        "actionId": write.id,
        "state": state,
        "receipt": write.receipt,
    });
    let instruction = match state {
        "delivered" => return told,
        "processing" => "It is under way. Look with slack_delivery what became of it.",
        "uncertain" => NO_SECOND,
        _ => {
            told["code"] = json!(write.code);
            told["retryAt"] = json!(write.retry_at);
            match write.retry_at {
                Some(_) => "It was not done. Try again after retryAt with the same key.",
                None => "Slack did not do it. A changed operation needs a new key.",
            }
        }
    };
    told["instruction"] = json!(instruction);
    told
}

fn hash_of(name: &str, args: &Map<String, Value>) -> String {
    let mut meant = args.clone();
    meant.remove("endpointId");
    sha256_hex(&stable_stringify(&json!([name, meant])))
}

pub(super) fn key_is_used() -> ApiError {
    ApiError::conflict("Idempotency key already belongs to a different Slack operation")
}

/// What an agent is told that asks for the same again.
pub(super) async fn was_asked(
    state: &AppState,
    of: RunOnTask,
    rights: &SlackRights,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Option<Value>, ApiError> {
    let (key, hash) = (text_in(args, "idempotencyKey"), hash_of(name, args));
    let before = state
        .store
        .slack_write_before(rights, of.task, (key, &hash));
    match before.await? {
        Some(Begun::Before(before)) => Ok(Some(shown(&before))),
        Some(Begun::KeyIsUsed) => Err(key_is_used()),
        Some(Begun::Go(_)) | None => Ok(None),
    }
}

/// What something is about that may be done.
pub(super) struct Ready {
    pub(super) channel: Option<Value>,
    /// The message of this bot that is to be changed.
    pub(super) message: Option<Value>,
    /// The canvas or list.
    pub(super) document: Option<Value>,
}

impl Reader<'_> {
    /// A channel that may be written to, for whoever the run works for.
    pub(super) async fn writable(&self, id: &str, user: &Value) -> Result<Value, ApiError> {
        let channel = self.seen_channel(id, user).await?;
        if channel["is_archived"] == true {
            return Err(ApiError::forbidden("This Slack channel is archived"));
        }
        let (store, endpoint) = (&self.state.store, &self.rights.endpoint);
        let is_theirs = channel["is_im"] == true;
        if is_theirs && !endpoint.allow_direct_messages {
            return Err(ApiError::forbidden("Direct messages are disabled"));
        }
        if !is_theirs && !store.is_slack_channel_on(endpoint.id, id).await? {
            return Err(ApiError::forbidden(
                "Responses are disabled in this channel. Enable it in connection Settings first.",
            ));
        }
        let may = store.may_tell_in_slack(&self.rights, self.of.task, id, is_theirs);
        if !may.await? {
            return Err(ApiError::forbidden(
                "Private research may only be delivered in its source channel or a DM with the \
                 requester. This task, or another part of the same work, read something private.",
            ));
        }
        Ok(channel)
    }

    /// Whether something may be done now, for whoever the run works for.
    pub(super) async fn ready(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Ready, ApiError> {
        let store = &self.state.store;
        let mode = store.task_work_mode(self.of.task).await?;
        if mode.is_some_and(|mode| mode != "standard") {
            return Err(ApiError::forbidden(
                "Slack writes require standard work mode",
            ));
        }
        let user = self.account().await?;
        // What was said there is known to the agent before it reads anything.
        if let Some((here, false)) = &self.rights.chat {
            self.channel(here, &user).await?;
        }
        let channel = match args.get("channel").and_then(Value::as_str) {
            Some(channel) => Some(self.writable(channel, &user).await?),
            None if name == CREATE => {
                // Everybody that is asked there would read it.
                let may = store.may_tell_in_slack(&self.rights, self.of.task, NEW_CHANNEL, false);
                if !may.await? {
                    return Err(ApiError::forbidden(
                        "Create channels in a separate task before reading private research; its \
                         content cannot be published to a new destination",
                    ));
                }
                None
            }
            None if !self.rights.endpoint.allow_direct_messages => {
                return Err(ApiError::forbidden("Direct messages are disabled"));
            }
            None => None,
        };
        let bot = self.rights.endpoint.bot_external_id.as_deref();
        if name == INVITE && users_in(args).any(|user| Some(user) == bot) {
            return Err(ApiError::forbidden("The bot cannot expand its own access"));
        }
        let document = match args.contains_key("file") {
            true => Some(self.writable_document(args, &user).await?),
            false => None,
        };
        if name == UPLOAD {
            self.attachment(args).await?;
        }
        let mut message = None;
        if name == UPDATE || name == DELETE {
            let mut found = self.one(args).await?;
            if found["messages"][0].is_null() {
                return Err(ApiError::validation(
                    "This message was not found. For a reply, also supply its parent thread_ts",
                ));
            }
            let writer = found["messages"][0]["user"].as_str();
            if writer.is_none() || writer != bot {
                return Err(ApiError::forbidden(
                    "Only this bot's own messages can be changed",
                ));
            }
            message = Some(found["messages"][0].take());
        }
        Ok(Ready {
            channel,
            message,
            document,
        })
    }

    /// Does something in Slack, once for each key.
    pub(super) async fn write(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, ApiError> {
        self.ready(name, args).await?;
        let mut call = None;
        if name == UPLOAD {
            // Nobody sees the file yet, so when that fails nothing was done. As it
            // takes a while, all is looked at again.
            call = Some(self.upload(args).await?);
            self.still_may().await?;
            self.ready(name, args).await?;
        }
        let store = &self.state.store;
        let channel = args.get("channel").and_then(Value::as_str);
        let hash = hash_of(name, args);
        let new = NewSlackWrite {
            tool: name,
            key: text_in(args, "idempotencyKey"),
            hash: &hash,
            channel,
            thread: args.get("thread_ts").and_then(Value::as_str),
        };
        let id = match store.begin_slack_write(self.of, &self.rights, new).await? {
            Begun::Go(id) => id,
            Begun::Before(before) => return Ok(shown(&before)),
            Begun::KeyIsUsed => return Err(key_is_used()),
        };
        let call = call.unwrap_or_else(|| call_for(name, args, &self.rights.account));
        let (method, fields) = call;
        let sent = Sent {
            state: self.state.clone(),
            slack: self.slack.clone(),
            token: self.token.clone(),
            of: self.of,
            endpoint: self.rights.endpoint.id,
            tool: name.to_owned(),
            id,
        };
        // Also when whoever asked does not wait for it.
        to_the_end(sent.go(method, fields)).await?;
        self.found(id).await.map(|write| shown(&write))
    }

    async fn found(&self, id: Uuid) -> Result<SlackWrite, ApiError> {
        let store = &self.state.store;
        let write = store.slack_write(&self.rights, self.of.task, id).await?;
        write.ok_or_else(|| {
            ApiError::forbidden("Slack delivery does not belong to this requester's task")
        })
    }

    /// What became of something. When that is not certain, a message is looked
    /// for in Slack. That it is not found proves nothing.
    pub(super) async fn delivery(&self, args: &Map<String, Value>) -> Result<Value, ApiError> {
        let id = Uuid::parse_str(text_in(args, "actionId"));
        let id = id.map_err(|_| ApiError::validation("actionId must be a UUID"))?;
        let write = self.found(id).await?;
        let (true, Some(channel)) = (write.status == "uncertain", &write.channel) else {
            return Ok(shown(&write));
        };
        if write.tool != POST {
            return Ok(shown(&write));
        }
        let user = self.account().await?;
        self.seen_channel(channel, &user).await?;
        if let Some(ts) = self.message_with(&write, channel).await? {
            let receipt = json!({ "channel": channel, "ts": ts, "reconciled": true });
            let store = &self.state.store;
            store.end_slack_write(id, Became::Done(&receipt)).await?;
        }
        self.found(id).await.map(|write| shown(&write))
    }

    /// When the message of this bot was written that has this key.
    async fn message_with(
        &self,
        write: &SlackWrite,
        channel: &str,
    ) -> Result<Option<String>, ApiError> {
        let bot = self.rights.endpoint.bot_external_id.as_deref();
        let mut cursor = String::new();
        for _ in 0..MOST_PAGES {
            let mut fields = vec![("channel", channel), ("limit", "100")];
            let method = match &write.thread {
                Some(thread) => {
                    fields.push(("ts", thread));
                    "conversations.replies"
                }
                None => "conversations.history",
            };
            if !cursor.is_empty() {
                fields.push(("cursor", &cursor));
            }
            let page = self.get(method, &fields).await?;
            let is_it = |message: &&Value| {
                message["client_msg_id"] == write.key.as_str()
                    && bot.is_some()
                    && message["user"].as_str() == bot
            };
            if let Some(found) = list_in(&page, "messages").find(is_it) {
                return Ok(found["ts"].as_str().map(str::to_owned));
            }
            let next = next_of(&page).to_owned();
            if next.is_empty() || next == cursor {
                break;
            }
            cursor = next;
        }
        Ok(None)
    }
}

/// Something that is on its way to Slack.
struct Sent {
    state: AppState,
    slack: Slack,
    token: String,
    of: RunOnTask,
    endpoint: Uuid,
    tool: String,
    id: Uuid,
}

impl Sent {
    /// Notes a channel that was just made, as one where the agent is silent.
    async fn keep(&self, channel: &Value) {
        let (id, name) = (words(channel, "id"), words(channel, "name"));
        if id.is_empty() {
            tracing::error!(action = %self.id, "Slack did not say which channel it made");
            return;
        }
        let whose = (self.of.company, self.endpoint);
        let kept = self.state.store.keep_new_slack_channel(whose, id, name);
        if let Err(err) = kept.await {
            tracing::error!(%err, action = %self.id, "a new channel is not in the settings");
        }
    }

    async fn go(self, method: &'static str, fields: Fields) -> Result<(), ApiError> {
        let fields: Vec<_> = fields
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let answer = self.slack.read(method, &fields, &self.token).await;
        let store = &self.state.store;
        let receipt;
        let became = match &answer {
            Ok(answer) => {
                if self.tool == CREATE {
                    self.keep(&answer["channel"]).await;
                }
                receipt = receipt_of(answer);
                Became::Done(&receipt)
            }
            Err(Trouble::Later(seconds)) => Became::Failed {
                code: "slack_rate_limited",
                again_in: Some(*seconds),
            },
            Err(Trouble::NoWay) => Became::Failed {
                code: "slack_unreachable",
                again_in: Some(0),
            },
            Err(Trouble::Refused(code)) if !is_unclear(code) => Became::Failed {
                code,
                again_in: None,
            },
            Err(_) => Became::Uncertain,
        };
        store.end_slack_write(self.id, became).await?;
        if answer.is_ok() {
            let details = json!({ "actionId": self.id, "tool": self.tool });
            let (agent, endpoint) = (self.of.agent.to_string(), self.endpoint.to_string());
            let filed = store.log_activity(
                self.of.company,
                "agent",
                &agent,
                "chat.slack_tool.executed",
                "chat_endpoint",
                &endpoint,
                Some(self.of.agent),
                Some(self.of.run),
                &details,
            );
            if let Err(err) = filed.await {
                tracing::error!(%err, action = %self.id, "what an agent did in Slack is not in the log");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::slack_app::tests::AppMaker;
    use super::super::slack_reading::tests::{at_work, is_channel, open_one, private_one};
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    const LATER: &str = "2026-01-01T00:00:00.000Z";

    /// Something to say in a channel, with a new key.
    pub(in crate::services) fn says(channel: &str, text: &str) -> Value {
        json!({ "channel": channel, "text": text, "idempotencyKey": Uuid::new_v4() })
    }

    impl World {
        /// Answers are switched on in this channel.
        async fn opens_channel(&self, of: RunOnTask, channel: &str) {
            let store = &self.state.store;
            let rights = store.slack_rights(of, None).await.unwrap().unwrap();
            let nothing = json!({});
            let made = store.create_chat_endpoint_resource(
                of.company,
                rights.endpoint.id,
                "channel",
                channel,
                None,
                channel,
                None,
                None,
                "available",
                true,
                None,
                &nothing,
            );
            made.await.unwrap();
        }

        pub(in crate::services) async fn has_rule(&self, kind: &'static str, selectors: Value) {
            let (id, company) = (Uuid::new_v4().to_string(), self.company.to_string());
            self.run("DELETE FROM tool_policies", &[]).await;
            self.run(
                "INSERT INTO tool_policies (id, company_id, name, description, policy_type, \
                   selectors, created_at, updated_at) VALUES (?, ?, 'r', 'By rule.', ?, ?, ?, ?)",
                &[&id, &company, kind, &selectors.to_string(), LATER, LATER],
            )
            .await;
        }
    }

    /// An agent at work, with a channel where it may answer.
    pub(in crate::services) async fn may_write() -> (World, RunOnTask, AppMaker, Slack) {
        let (w, of, maker, slack) = at_work().await;
        is_channel(&maker, open_one());
        w.opens_channel(of, "C1").await;
        (w, of, maker, slack)
    }

    #[tokio::test]
    async fn an_agent_posts_once_for_each_key() {
        let (w, of, maker, slack) = may_write().await;
        let mut hello = says("C1", "Hello <!channel> <@U1>");
        hello["thread_ts"] = json!("1.0");
        let told = w
            .reads_slack(of, POST, hello.clone(), &slack)
            .await
            .unwrap();
        assert_eq!(told["state"], "delivered");
        assert_eq!(told["receipt"]["ts"], "1.1");
        let (_, sent, token) = maker.last("chat.postMessage");
        assert_eq!(token, "Bearer xoxb-good");
        assert_eq!(sent["channel"], "C1");
        assert_eq!(sent["thread_ts"], "1.0");
        assert_eq!(sent["text"], "Hello &lt;!channel> <@U1>");
        assert_eq!(sent["client_msg_id"], hello["idempotencyKey"]);
        assert_eq!(sent["unfurl_links"], "false");

        let again = w.reads_slack(of, POST, hello.clone(), &slack).await;
        assert_eq!(again.unwrap(), told);
        assert_eq!(maker.times("chat.postMessage"), 1);
        hello["text"] = json!("Something else");
        let other = w.reads_slack(of, POST, hello, &slack).await;
        assert_eq!(status_of(other), 409);
        assert_eq!(maker.times("chat.postMessage"), 1);
        let look = json!({ "actionId": told["actionId"] });
        let found = w.reads_slack(of, DELIVERY, look, &slack).await.unwrap();
        assert_eq!(found, told);
    }

    #[tokio::test]
    async fn it_writes_only_where_answers_are_on() {
        let (w, of, maker, slack) = at_work().await;
        is_channel(&maker, open_one());
        let post = async || {
            let told = w.reads_slack(of, POST, says("C1", "Hi"), &slack).await;
            status_of(told)
        };
        assert_eq!(post().await, 403);
        w.opens_channel(of, "C1").await;
        assert_eq!(post().await, 200);
        let mut old = open_one();
        old["is_archived"] = json!(true);
        is_channel(&maker, old);
        assert_eq!(post().await, 403);
        is_channel(&maker, open_one());
        w.run("UPDATE issues SET work_mode = 'planning'", &[]).await;
        assert_eq!(post().await, 403);
        w.run("UPDATE issues SET work_mode = 'standard'", &[]).await;
        w.run("UPDATE chat_endpoint_resources SET enabled = 0", &[])
            .await;
        assert_eq!(post().await, 403);
        assert_eq!(maker.times("chat.postMessage"), 1);
    }

    #[tokio::test]
    async fn to_look_for_a_channel_does_not_keep_it_from_writing() {
        let (w, of, maker, slack) = may_write().await;
        w.is_about(of, of, "D1", true).await;
        let members = json!({ "ok": true, "members": ["UANN"] });
        maker.says("conversations.members", members);
        let direct = json!({ "id": "D1", "is_im": true, "user": "UANN" });
        let all = json!({ "ok": true, "channels": [open_one(), private_one(), direct] });
        maker.says("conversations.list", all);
        let told = w.reads_slack(of, "slack_channels", json!({}), &slack).await;
        assert_eq!(told.unwrap()["channels"].as_array().unwrap().len(), 3);
        let told = w.reads_slack(of, POST, says("C1", "Done"), &slack).await;
        assert_eq!(told.unwrap()["state"], "delivered");
        // To look into one does.
        is_channel(&maker, private_one());
        let look = json!({ "channel": "C2" });
        let told = w.reads_slack(of, "slack_history", look, &slack).await;
        assert_eq!(status_of(told), 200);
        is_channel(&maker, open_one());
        let told = w.reads_slack(of, POST, says("C1", "Done"), &slack).await;
        assert_eq!(status_of(told), 403);
    }

    #[tokio::test]
    async fn two_that_ask_at_once_send_one() {
        let (w, of, maker, slack) = may_write().await;
        let hello = says("C1", "Hi");
        let (one, two) = tokio::join!(
            w.reads_slack(of, POST, hello.clone(), &slack),
            w.reads_slack(of, POST, hello.clone(), &slack),
        );
        assert_eq!(one.unwrap()["actionId"], two.unwrap()["actionId"]);
        assert_eq!(maker.times("chat.postMessage"), 1);
    }

    #[tokio::test]
    async fn without_a_way_to_slack_it_can_be_tried_again() {
        let (w, of, maker, slack) = may_write().await;
        let hello = says("C1", "Hi");
        let rights = w.state.store.slack_rights(of, None).await.unwrap().unwrap();
        let args = hello.as_object().unwrap();
        let hash = hash_of(POST, args);
        let new = NewSlackWrite {
            tool: POST,
            key: text_in(args, "idempotencyKey"),
            hash: &hash,
            channel: Some("C1"),
            thread: None,
        };
        let begun = w.state.store.begin_slack_write(of, &rights, new);
        let Begun::Go(id) = begun.await.unwrap() else {
            panic!("not begun");
        };
        let nowhere = Sent {
            state: w.state.clone(),
            slack: Slack {
                origin: "http://127.0.0.1:1".to_owned(),
                files: "http://127.0.0.1:1".to_owned(),
            },
            token: "xoxb-good".to_owned(),
            of,
            endpoint: Uuid::new_v4(),
            tool: POST.to_owned(),
            id,
        };
        nowhere.go("chat.postMessage", Vec::new()).await.unwrap();
        let told = w.reads_slack(of, POST, hello, &slack).await.unwrap();
        assert_eq!(told["state"], "delivered");
        assert_eq!(told["actionId"], json!(id));
        assert_eq!(maker.times("chat.postMessage"), 1);
    }

    #[test]
    fn a_text_calls_nobody_and_its_links_say_where_they_go() {
        for (text, is) in [
            ("a < b <", "a < b <"),
            (
                "p95 <200ms | dashboard: <https://g.example/d|Grafana> | ok",
                "p95 <200ms | dashboard: <https://g.example/d|Grafana> | ok",
            ),
            (
                "Load < 5 | see https://s.example\nBuild -> done",
                "Load < 5 | see https://s.example\nBuild -> done",
            ),
            ("<<!channel|www.x>", "<&lt;!channel|www.x>"),
            ("<https://a.example|B.example>", "<https://a.example>"),
            (
                "<https://a.example/f/report.pdf|report.pdf>",
                "<https://a.example/f/report.pdf>",
            ),
            (
                "<https://www.a.example/f|a.example> <mailto:a@b.example|a@b.example>",
                "<https://www.a.example/f|a.example> <mailto:a@b.example|a@b.example>",
            ),
            (
                "<https://a.example/?b.example|b.example>",
                "<https://a.example/?b.example>",
            ),
            (
                "<HTTPS://b.example@a.example|https://b.example>",
                "<HTTPS://b.example@a.example>",
            ),
            ("<!here> <@U1> <#C1|news>", "&lt;!here> <@U1> <#C1|news>"),
            ("<!subteam^S1|@all>", "&lt;!subteam^S1|@all>"),
            (
                "<https://a.example|the page>",
                "<https://a.example|the page>",
            ),
            (
                "<https://a.example|https://b.example>!",
                "<https://a.example>!",
            ),
            (
                "<https://b.example:x@a.example|b.example>",
                "<https://b.example:x@a.example>",
            ),
            (
                "<https://b.example:80@a.example|b.example>",
                "<https://b.example:80@a.example>",
            ),
            (
                "<https://b.example:8080/x|b.example>",
                "<https://b.example:8080/x|b.example>",
            ),
            (
                "<https://a.example|www.b.example> <!channel>",
                "<https://a.example> &lt;!channel>",
            ),
        ] {
            assert_eq!(quiet(text), is);
        }
    }

    #[tokio::test]
    async fn what_is_private_goes_back_only_to_where_it_was() {
        let (w, of, maker, slack) = may_write().await;
        w.opens_channel(of, "C2").await;
        let members = json!({ "ok": true, "members": ["UANN"] });
        maker.says("conversations.members", members);
        // Another part of the same task read it.
        let above = w.files_task(&w.ann, json!({ "title": "Above" })).await;
        let part = json!({ "title": "Beside", "parentId": above });
        let beside = w.files_task(&w.ann, part).await;
        w.run(
            "UPDATE issues SET parent_id = ? WHERE id = ?",
            &[&above.to_string(), &of.task.to_string()],
        )
        .await;
        let rights = w.state.store.slack_rights(of, None).await.unwrap().unwrap();
        let noted = w.state.store.note_slack_source(&rights, beside, "C2");
        noted.await.unwrap();
        let post = async |channel: &str| {
            let told = w.reads_slack(of, POST, says(channel, "Hi"), &slack).await;
            status_of(told)
        };
        assert_eq!(post("C1").await, 403);
        is_channel(&maker, private_one());
        assert_eq!(post("C2").await, 200);
        let direct = |whose: &str| json!({ "id": "D1", "is_im": true, "user": whose });
        is_channel(&maker, direct("UANN"));
        assert_eq!(post("D1").await, 200);
        is_channel(&maker, direct("UBEN"));
        assert_eq!(post("D1").await, 403);
        is_channel(&maker, direct("UANN"));
        w.run("UPDATE chat_endpoints SET allow_direct_messages = 0", &[])
            .await;
        assert_eq!(post("D1").await, 403);
        assert_eq!(maker.times("chat.postMessage"), 2);
    }

    #[tokio::test]
    async fn a_task_about_a_private_channel_says_nothing_elsewhere() {
        let (w, of, maker, slack) = may_write().await;
        w.is_about(of, of, "C2", false).await;
        let members = json!({ "ok": true, "members": ["UANN"] });
        maker.says("conversations.members", members);
        // Slack is asked about one and the other, and tells of the private one.
        is_channel(&maker, private_one());
        let told = w.reads_slack(of, POST, says("C1", "Hi"), &slack).await;
        assert_eq!(status_of(told), 403);
        assert_eq!(w.slack_sources().await, [("C2".to_owned(), None)]);
        is_channel(&maker, open_one());
        let rights = w.state.store.slack_rights(of, None).await.unwrap().unwrap();
        let may = w
            .state
            .store
            .may_tell_in_slack(&rights, of.task, "C1", false);
        assert!(!may.await.unwrap());
        assert_eq!(maker.times("chat.postMessage"), 0);
    }

    #[tokio::test]
    async fn what_is_not_certain_is_looked_for_and_not_sent_again() {
        let (w, of, maker, slack) = may_write().await;
        maker.says(
            "chat.postMessage",
            json!({ "ok": false, "error": "fatal_error" }),
        );
        let hello = says("C1", "Hi");
        let told = w
            .reads_slack(of, POST, hello.clone(), &slack)
            .await
            .unwrap();
        assert_eq!(told["state"], "uncertain");
        let again = w.reads_slack(of, POST, hello.clone(), &slack).await;
        assert_eq!(again.unwrap()["state"], "uncertain");
        assert_eq!(maker.times("chat.postMessage"), 1);
        let look = json!({ "actionId": told["actionId"] });
        let of_somebody = |user: &str| {
            let message = json!({
                "ts": "3.3", "user": user, "client_msg_id": hello["idempotencyKey"],
            });
            json!({ "ok": true, "messages": [message] })
        };
        maker.says("conversations.history", of_somebody("UBEN"));
        let found = w.reads_slack(of, DELIVERY, look.clone(), &slack).await;
        assert_eq!(found.unwrap()["state"], "uncertain");
        maker.says("conversations.history", of_somebody("UBOT"));
        let found = w.reads_slack(of, DELIVERY, look, &slack).await.unwrap();
        assert_eq!(found["state"], "delivered");
        assert_eq!(found["receipt"]["ts"], "3.3");
        assert_eq!(maker.times("chat.postMessage"), 1);
    }

    #[tokio::test]
    async fn one_that_was_left_behind_is_not_certain() {
        let (w, of, maker, slack) = may_write().await;
        let hello = says("C1", "Hi");
        w.reads_slack(of, POST, hello.clone(), &slack)
            .await
            .unwrap();
        let sql = "UPDATE chat_slack_writes SET status = 'sending', updated_at = ?";
        w.run(sql, &[LATER]).await;
        let told = w.reads_slack(of, POST, hello, &slack).await.unwrap();
        assert_eq!(told["state"], "uncertain");
        assert_eq!(maker.times("chat.postMessage"), 1);
    }

    #[tokio::test]
    async fn only_what_slack_was_too_busy_for_is_tried_again() {
        let (w, of, maker, slack) = may_write().await;
        let hello = says("C1", "Hi");
        let post = async || {
            let told = w.reads_slack(of, POST, hello.clone(), &slack).await;
            told.unwrap()
        };
        maker.says(
            "chat.postMessage",
            json!({ "ok": false, "error": "ratelimited" }),
        );
        let told = post().await;
        assert_eq!(told["state"], "failed");
        assert!(told["retryAt"].is_string());
        maker.says(
            "chat.postMessage",
            json!({ "ok": false, "error": "no_text" }),
        );
        assert_eq!(post().await, told);
        w.run("UPDATE chat_slack_writes SET retry_at = ?", &[LATER])
            .await;
        assert_eq!(post().await["code"], "no_text");
        assert_eq!(post().await["code"], "no_text");
        assert_eq!(maker.times("chat.postMessage"), 2);
    }

    #[tokio::test]
    async fn only_its_own_messages_are_changed() {
        let (w, of, maker, slack) = may_write().await;
        let change = async || {
            let mut new = says("C1", "Better");
            new["ts"] = json!("2.2");
            let told = w.reads_slack(of, UPDATE, new, &slack).await;
            status_of(told)
        };
        let of_somebody =
            |user: &str| json!({ "ok": true, "messages": [{ "ts": "2.2", "user": user }] });
        for (user, status) in [("UANN", 403), ("UBOT", 200)] {
            maker.says("conversations.history", of_somebody(user));
            assert_eq!(change().await, status, "{user}");
        }
        maker.says(
            "conversations.history",
            json!({ "ok": true, "messages": [] }),
        );
        assert_eq!(change().await, 422);
        assert_eq!(maker.times("chat.update"), 1);
    }

    #[tokio::test]
    async fn the_rules_of_the_company_hold() {
        let (w, of, maker, slack) = may_write().await;
        let post = async || w.reads_slack(of, POST, says("C1", "Hi"), &slack).await;
        let read = async || {
            let told = w.reads_slack(of, "slack_channel_info", json!({ "channel": "C1" }), &slack);
            status_of(told.await)
        };
        w.has_rule("block", json!({ "toolName": POST })).await;
        assert_eq!(status_of(post().await), 403);
        assert_eq!(read().await, 200);
        w.has_rule("require_approval", json!({ "riskLevel": "write" }))
            .await;
        let asked = post().await.unwrap_err();
        assert_eq!(asked.code(), Some("approval_required"));
        assert_eq!(read().await, 200);
        w.has_rule("require_approval", json!({ "providerType": "slack" }))
            .await;
        assert_eq!(read().await, 403);
        w.has_rule("block", json!({ "providerType": "slack" }))
            .await;
        assert_eq!(read().await, 403);
        w.has_rule(
            "block",
            json!({ "toolName": "slack_bot:slack_post_message" }),
        )
        .await;
        assert_eq!(status_of(post().await), 403);
        w.has_rule("rate_limit", json!({ "toolName": POST })).await;
        w.run(
            "UPDATE tool_policies SET config = '{\"limit\":1,\"windowSeconds\":3600}'",
            &[],
        )
        .await;
        let first = says("C1", "Hi");
        for (what, status) in [(&first, 200), (&says("C1", "Ho"), 429), (&first, 200)] {
            let told = w.reads_slack(of, POST, what.clone(), &slack).await;
            assert_eq!(status_of(told), status);
        }
        w.has_rule("block", json!({ "toolName": "github_search" }))
            .await;
        assert_eq!(status_of(post().await), 200);
        assert_eq!(maker.times("chat.postMessage"), 2);

        // A profile that lets all in but this one.
        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()].map(|id| id.to_string());
        let company = w.company.to_string();
        w.run(
            "INSERT INTO tool_profiles (id, company_id, profile_key, name, default_action, \
               status, created_at, updated_at) VALUES (?, ?, 'p', 'P', 'allow', 'active', ?, ?)",
            &[&ids[0], &company, LATER, LATER],
        )
        .await;
        w.run(
            "INSERT INTO tool_profile_entries (id, company_id, profile_id, selector_type, \
               effect, tool_name, created_at, updated_at) \
             VALUES (?, ?, ?, 'tool_name', 'exclude', 'slack_bot:slack_post_message', ?, ?)",
            &[&ids[1], &company, &ids[0], LATER, LATER],
        )
        .await;
        w.run(
            "INSERT INTO tool_profile_bindings (id, company_id, profile_id, target_type, \
               target_id, created_at, updated_at) VALUES (?, ?, ?, 'company', ?, ?, ?)",
            &[&ids[2], &company, &ids[0], &company, LATER, LATER],
        )
        .await;
        assert_eq!(status_of(post().await), 403);
        assert_eq!(read().await, 200);
        let rename = "UPDATE tool_profile_entries SET tool_name = ?";
        w.run(rename, &["slack_channel_info"]).await;
        assert_eq!(status_of(post().await), 200);
        assert_eq!(read().await, 403);
    }

    #[tokio::test]
    async fn everything_else_is_asked_for_by_its_name() {
        let (w, of, maker, slack) = may_write().await;
        for (tool, more, method, field) in [
            (
                "slack_add_reaction",
                json!({ "ts": "1.2", "name": "eyes" }),
                "reactions.add",
                ("timestamp", "1.2"),
            ),
            (
                "slack_remove_reaction",
                json!({ "ts": "1.2", "name": "eyes" }),
                "reactions.remove",
                ("name", "eyes"),
            ),
            (
                "slack_add_pin",
                json!({ "ts": "1.2" }),
                "pins.add",
                ("timestamp", "1.2"),
            ),
            (
                "slack_remove_pin",
                json!({ "ts": "1.2" }),
                "pins.remove",
                ("timestamp", "1.2"),
            ),
            (
                "slack_add_bookmark",
                json!({ "title": "A", "link": "https://a.example/" }),
                "bookmarks.add",
                ("channel_id", "C1"),
            ),
            (
                "slack_set_topic",
                json!({ "topic": "News" }),
                "conversations.setTopic",
                ("topic", "News"),
            ),
            (
                "slack_set_purpose",
                json!({ "purpose": "Why" }),
                "conversations.setPurpose",
                ("purpose", "Why"),
            ),
        ] {
            let mut args = more;
            args["channel"] = json!("C1");
            args["idempotencyKey"] = json!(Uuid::new_v4());
            let told = w.reads_slack(of, tool, args, &slack).await.unwrap();
            assert_eq!(told["state"], "delivered", "{tool}");
            let (_, sent, _) = maker.last(method);
            assert_eq!(sent[field.0], field.1, "{tool}");
        }
        let open = json!({ "idempotencyKey": Uuid::new_v4() });
        maker.says(
            "conversations.open",
            json!({ "ok": true, "channel": { "id": "D7" } }),
        );
        let told = w.reads_slack(of, OPEN_DM, open, &slack).await.unwrap();
        assert_eq!(told["receipt"]["channel"], "D7");
        assert_eq!(maker.last("conversations.open").1["users"], "UANN");
    }
}
