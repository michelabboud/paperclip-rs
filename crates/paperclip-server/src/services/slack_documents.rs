//! Files, canvases and lists in Slack (P125, plan
//! `docs/plans/parity/p125-slack-files.md`; TS `connectors/slack-document.ts`).
//!
//! That an agent knows the id of a document gives it nothing. A message that the
//! person it works for may see has to link it, or it was made on the same task.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use paperclip_db::assets::Asset;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use super::slack_reading::{
    LONGEST_TOLD, MOST_ON_A_PAGE, Reader, given, limit_in, list_in, next_of, text_in, words,
};
use super::slack_writing::{Fields, NEW_CHANNEL};
use super::storage::Storage;
use super::trust_preset::is_low_trust_quarantined;
use crate::error::ApiError;

pub(super) const SECTIONS: &str = "slack_canvas_sections";
pub(super) const ITEMS: &str = "slack_list_items";
pub(super) const UPLOAD: &str = "slack_upload_file";
pub(super) const CREATE_CANVAS: &str = "slack_create_canvas";
pub(super) const EDIT_CANVAS: &str = "slack_edit_canvas";
pub(super) const REPLACE_SECTION: &str = "slack_replace_canvas_section";
pub(super) const CREATE_LIST: &str = "slack_create_list";
pub(super) const ADD_ITEM: &str = "slack_create_list_item";
pub(super) const CHANGE_ITEM: &str = "slack_update_list_item";
pub(super) const EDIT_LIST: &str = "slack_edit_list";
pub(super) const SHARE_LIST: &str = "slack_share_list";

const LONGEST_FILE: usize = 256 * 1024;
/// For what is told of a file besides what is in it.
const ROOM: usize = 16 * 1024;
const LONGEST_UPLOAD: i64 = 20 * 1024 * 1024;
/// Each is looked at before something is written.
const MOST_PLACES: usize = 20;
/// What can be read as it is.
const TEXTS: [&str; 4] = [
    "text/",
    "application/json",
    "application/xml",
    "application/vnd.slack-docs",
];

/// What a document is called.
pub(super) fn name_of(document: &Value) -> &str {
    match words(document, "title") {
        "" => words(document, "name"),
        title => title,
    }
}

/// A text without any formatting, as lists take it.
fn plain(text: &str) -> Value {
    let text = json!({ "type": "text", "text": text });
    let section = json!({ "type": "rich_text_section", "elements": [text] });
    json!([{ "type": "rich_text", "elements": [section] }])
}

/// What Slack is asked for, if a tool is about a canvas or list. Slack takes
/// lists of things in a form as JSON.
pub(super) fn call_for_document(
    name: &str,
    args: &Map<String, Value>,
) -> Option<(&'static str, Fields)> {
    let of = |field: &str| text_in(args, field).to_owned();
    let content = || json!({ "type": "markdown", "markdown": text_in(args, "markdown") });
    let changes = |change: Value| {
        let changes = json!([change]).to_string();
        vec![("canvas_id", of("file")), ("changes", changes)]
    };
    Some(match name {
        CREATE_CANVAS => (
            "canvases.create",
            vec![
                ("channel_id", of("channel")),
                ("title", of("title")),
                ("document_content", content().to_string()),
            ],
        ),
        EDIT_CANVAS => {
            let change = json!({ "operation": "insert_at_end", "document_content": content() });
            ("canvases.edit", changes(change))
        }
        REPLACE_SECTION => {
            let change = json!({
                "operation": "replace",
                "section_id": text_in(args, "section_id"),
                "document_content": content(),
            });
            ("canvases.edit", changes(change))
        }
        CREATE_LIST => ("slackLists.create", vec![("name", of("name"))]),
        ADD_ITEM => {
            let column = text_in(args, "column_id");
            let first = json!([{ "column_id": column, "rich_text": plain(text_in(args, "text")) }]);
            (
                "slackLists.items.create",
                vec![
                    ("list_id", of("file")),
                    ("initial_fields", first.to_string()),
                ],
            )
        }
        CHANGE_ITEM => {
            let cells = json!([{
                "row_id": text_in(args, "row_id"),
                "column_id": text_in(args, "column_id"),
                "rich_text": plain(text_in(args, "text")),
            }]);
            (
                "slackLists.items.update",
                vec![("list_id", of("file")), ("cells", cells.to_string())],
            )
        }
        // Slack calls it `id` only here.
        EDIT_LIST => (
            "slackLists.update",
            vec![("id", of("file")), ("name", of("name"))],
        ),
        SHARE_LIST => {
            let channels = json!([text_in(args, "channel")]).to_string();
            (
                "slackLists.access.set",
                vec![
                    ("list_id", of("file")),
                    ("channel_ids", channels),
                    ("access_level", of("access_level")),
                ],
            )
        }
        _ => return None,
    })
}

/// All places where Slack says that a document is.
fn places_of(document: &Value) -> BTreeSet<&str> {
    let shares = ["public", "private"].into_iter();
    let shares = shares.filter_map(|kind| document["shares"][kind].as_object());
    let shares = shares.flatten().map(|(channel, _)| channel.as_str());
    let lists = ["channels", "groups", "ims"].into_iter();
    let lists = lists.flat_map(|kind| list_in(document, kind).filter_map(Value::as_str));
    shares.chain(lists).collect()
}

impl Reader<'_> {
    /// A document that the agent may know of, and whether it was made on this
    /// task. The channel was looked at before.
    async fn document(&self, args: &Map<String, Value>) -> Result<(Value, bool), ApiError> {
        let (channel, id) = (text_in(args, "channel"), text_in(args, "file"));
        let store = &self.state.store;
        let made = store.is_slack_document_made(&self.rights, self.of.task, (channel, id));
        let made = made.await?;
        if !made {
            if !args.contains_key("ts") {
                return Err(ApiError::forbidden(
                    "Supply the message that links this document",
                ));
            }
            let found = self.one(args).await?;
            if !list_in(&found["messages"][0], "files").any(|file| file["id"] == id) {
                return Err(ApiError::forbidden(
                    "Document must be linked from the authorized message",
                ));
            }
        }
        let document = self.get("files.info", &[("file", id)]).await?["file"].take();
        if document["id"] != id {
            return Err(ApiError::forbidden(
                "Slack did not verify the requested document",
            ));
        }
        Ok((document, made))
    }

    /// What is in a file, canvas or list.
    pub(super) async fn document_told(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, ApiError> {
        let id = text_in(args, "file");
        let (file, _) = self.document(args).await?;
        if name == SECTIONS {
            let criteria = json!({ "contains_text": text_in(args, "contains_text") }).to_string();
            let fields = [("canvas_id", id), ("criteria", criteria.as_str())];
            let found = self.get("canvases.sections.lookup", &fields).await?;
            return Ok(json!({ "sections": found["sections"], "sourceTrust": "untrusted" }));
        }
        if name == ITEMS {
            let limit = limit_in(args, MOST_ON_A_PAGE);
            let mut fields = vec![("list_id", id), ("limit", limit.as_str())];
            fields.extend(given(args, &["cursor"]));
            let page = self.get("slackLists.items.list", &fields).await?;
            return Ok(json!({
                "items": page["items"],
                "nextCursor": next_of(&page),
                "sourceTrust": "untrusted",
            }));
        }
        let content = self.text_of(&file).await?;
        let limitation = content.is_none().then_some(
            "Metadata only. This file type or size is not available as inline text; do not claim \
             to have read its contents.",
        );
        Ok(json!({
            "file": {
                "id": file["id"],
                "name": file["name"],
                "title": file["title"],
                "size": file["size"],
                "mimetype": file["mimetype"],
                "permalink": file["permalink"],
            },
            "content": content,
            "limitation": limitation,
            "sourceTrust": "untrusted",
        }))
    }

    /// The text of a file, if it is one that an agent can keep in mind.
    async fn text_of(&self, file: &Value) -> Result<Option<String>, ApiError> {
        let kind = words(file, "mimetype");
        let address = words(file, "url_private_download");
        let is_short = file["size"]
            .as_u64()
            .is_some_and(|size| size <= LONGEST_FILE as u64);
        if !TEXTS.iter().any(|text| kind.starts_with(text)) || address.is_empty() || !is_short {
            return Ok(None);
        }
        let content = self.slack.file(address, &self.token, LONGEST_FILE).await;
        let content = content.map_err(ApiError::forbidden)?;
        let content = String::from_utf8_lossy(&content).into_owned();
        // What is written in it can take more room once it is told.
        let is_short = json!(content).to_string().len() <= LONGEST_TOLD - ROOM;
        Ok(is_short.then_some(content))
    }

    /// A document that may be written to: everywhere it is, writing is allowed.
    pub(super) async fn writable_document(
        &self,
        args: &Map<String, Value>,
        user: &Value,
    ) -> Result<Value, ApiError> {
        let store = &self.state.store;
        // It can be in places that the bot does not see.
        let may = store.may_tell_in_slack(&self.rights, self.of.task, NEW_CHANNEL, false);
        if !may.await? {
            return Err(ApiError::forbidden(
                "Slack does not expose a complete document sharing audience. Deliver private \
                 research as a message or upload in its source channel or your DM instead.",
            ));
        }
        let (document, made) = self.document(args).await?;
        let (places, here) = (places_of(&document), text_in(args, "channel"));
        if (!made && !places.contains(here)) || places.len() > MOST_PLACES {
            return Err(ApiError::forbidden(
                "Slack did not provide verifiable document destinations",
            ));
        }
        for place in places.into_iter().filter(|place| *place != here) {
            self.writable(place, user).await?;
        }
        Ok(document)
    }

    /// The file of this task that is to be uploaded.
    pub(super) async fn attachment(&self, args: &Map<String, Value>) -> Result<Asset, ApiError> {
        let id = Uuid::parse_str(text_in(args, "attachmentId"));
        let id = id.map_err(|_| ApiError::validation("attachmentId must be a UUID"))?;
        let found = self.state.store.task_file(id).await?.filter(|found| {
            found.issue == self.of.task
                && found.file.company_id == self.of.company
                && (1..=LONGEST_UPLOAD).contains(&found.file.byte_size)
        });
        let found = found.ok_or_else(|| {
            ApiError::forbidden("Upload requires an attachment on this task, at most 20 MB")
        })?;
        if is_low_trust_quarantined(found.source_trust.as_ref()) {
            return Err(ApiError::forbidden(
                "This attachment comes from low-trust work and was not released",
            ));
        }
        Ok(found.file)
    }

    /// Brings a file to Slack. What it gives is how to share it, as nobody sees
    /// it before.
    pub(super) async fn upload(
        &self,
        args: &Map<String, Value>,
    ) -> Result<(&'static str, Fields), ApiError> {
        let file = self.attachment(args).await?;
        let storage = Storage::of(&self.state.config)?;
        let length = file.byte_size.unsigned_abs();
        let kept = storage.read(self.of.company, &file.object_key, 0, length);
        let mut content = Vec::new();
        let read = kept.await?.read_to_end(&mut content).await;
        read.map_err(|err| ApiError::internal(format!("a file was not read: {err}")))?;
        let digest: String = Sha256::digest(&content)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if digest != file.sha256 {
            return Err(ApiError::forbidden("Attachment changed before upload"));
        }
        let name = file.original_filename.as_deref().unwrap_or("attachment");
        let length = length.to_string();
        let fields = [("filename", name), ("length", length.as_str())];
        let way = self.get("files.getUploadURLExternal", &fields).await?;
        let failed = |why: &str| {
            let status = StatusCode::UNPROCESSABLE_ENTITY;
            ApiError::detailed(status, why, "slack_upload_failed", json!({}))
        };
        let id = words(&way, "file_id");
        if id.is_empty() {
            return Err(failed(
                "Slack did not say how to upload. Nothing was shared",
            ));
        }
        let brought = self.slack.bring(words(&way, "upload_url"), content).await;
        brought.map_err(failed)?;
        let title = match text_in(args, "title") {
            "" => name,
            title => title,
        };
        let files = json!([{ "id": id, "title": title }]).to_string();
        let channel = text_in(args, "channel").to_owned();
        let mut fields = vec![("files", files), ("channel_id", channel)];
        if args.contains_key("thread_ts") {
            fields.push(("thread_ts", text_in(args, "thread_ts").to_owned()));
        }
        Ok(("files.completeUploadExternal", fields))
    }
}

#[cfg(test)]
mod tests {
    use paperclip_db::chat_slack_reading::RunOnTask;

    use super::super::slack_api::Slack;
    use super::super::slack_app::tests::AppMaker;
    use super::super::slack_reading::tests::{is_channel, private_one};
    use super::super::slack_writing::tests::may_write;
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    /// The message `1.2` of a channel links `F1`, which is in these channels.
    fn links_one(maker: &AppMaker, slack: &Slack, public: &[&str]) {
        let message = json!({ "ts": "1.2", "user": "UANN", "files": [{ "id": "F1" }] });
        maker.says(
            "conversations.history",
            json!({ "ok": true, "messages": [message] }),
        );
        let places: Map<_, _> = public
            .iter()
            .map(|place| ((*place).to_owned(), json!([])))
            .collect();
        let file = json!({
            "id": "F1",
            "title": "Plan",
            "mimetype": "text/plain",
            "size": 9,
            "url_private_download": format!("{}/files/plan", slack.files),
            "shares": { "public": places },
        });
        maker.says("files.info", json!({ "ok": true, "file": file }));
        maker.says("/files/plan", json!("The plan."));
    }

    fn linked(more: Value) -> Value {
        let mut args = json!({ "channel": "C1", "file": "F1", "ts": "1.2" });
        for (field, value) in more.as_object().unwrap() {
            args[field] = value.clone();
        }
        args
    }

    fn with_key(more: Value) -> Value {
        let mut args = linked(more);
        args["idempotencyKey"] = json!(Uuid::new_v4());
        args
    }

    #[tokio::test]
    async fn a_file_is_read_where_a_message_links_it() {
        let (w, of, maker, slack) = may_write().await;
        links_one(&maker, &slack, &["C1"]);
        let read = async |args: Value| w.reads_slack(of, "slack_file", args, &slack).await;
        let told = read(linked(json!({}))).await.unwrap();
        assert_eq!(told["content"], "The plan.");
        assert_eq!(told["sourceTrust"], "untrusted");
        assert_eq!(maker.last("/files/plan").2, "Bearer xoxb-good");
        // The id alone gives nothing.
        let other = read(linked(json!({ "file": "F2" }))).await;
        assert_eq!(status_of(other), 403);
        assert_eq!(maker.times("files.info"), 1);
        let canvas = json!({ "channel": "C1", "file": "F1" });
        let told = w.reads_slack(of, "slack_read_canvas", canvas, &slack).await;
        assert_eq!(status_of(told), 403);
        // Nor where the person may not look.
        is_channel(&maker, private_one());
        let hidden = read(linked(json!({ "channel": "C2" }))).await;
        assert_eq!(status_of(hidden), 403);
        assert_eq!(maker.times("/files/plan"), 1);
    }

    #[tokio::test]
    async fn the_token_goes_only_to_where_slack_keeps_files() {
        let (w, of, maker, slack) = may_write().await;
        links_one(&maker, &slack, &["C1"]);
        let port = slack.files.rsplit_once(':').unwrap().1;
        let (host, mut file) = (&slack.files, maker.last_said("files.info"));
        let read = async || {
            let told = w.reads_slack(of, "slack_file", linked(json!({})), &slack);
            told.await
        };
        for address in [
            format!("http://localhost:{port}/files/plan"),
            format!("https://127.0.0.1:{port}/files/plan"),
            format!("http://a:b@127.0.0.1:{port}/files/plan"),
            format!("{host}.b.example/files/plan"),
            "/files/plan".to_owned(),
        ] {
            file["file"]["url_private_download"] = json!(address);
            maker.says("files.info", file.clone());
            assert_eq!(status_of(read().await), 403, "{address}");
        }
        assert_eq!(maker.times("/files/plan"), 0);
        // What is no text, or too long, is only told of.
        for (field, value) in [
            ("mimetype", json!("image/png")),
            ("size", json!(LONGEST_FILE + 1)),
            ("size", Value::Null),
        ] {
            links_one(&maker, &slack, &["C1"]);
            let mut file = maker.last_said("files.info");
            file["file"][field] = value;
            maker.says("files.info", file);
            let told = read().await.unwrap();
            assert_eq!(told["content"], Value::Null, "{field}");
            assert!(told["limitation"].is_string());
        }
        // It says that it is short, and is not.
        links_one(&maker, &slack, &["C1"]);
        maker.says("/files/plan", json!("x".repeat(LONGEST_FILE + 1)));
        assert_eq!(status_of(read().await), 403);
        maker.says("/files/plan", json!("\u{1}".repeat(LONGEST_FILE / 2)));
        assert_eq!(read().await.unwrap()["content"], Value::Null);
    }

    #[tokio::test]
    async fn what_is_in_canvases_and_lists_is_found() {
        let (w, of, maker, slack) = may_write().await;
        links_one(&maker, &slack, &["C1"]);
        maker.says(
            "canvases.sections.lookup",
            json!({ "ok": true, "sections": [{ "id": "temp:C:1" }] }),
        );
        let args = linked(json!({ "contains_text": "News" }));
        let told = w.reads_slack(of, SECTIONS, args, &slack).await.unwrap();
        assert_eq!(told["sections"][0]["id"], "temp:C:1");
        let (_, asked, _) = maker.last("canvases.sections.lookup");
        assert_eq!(asked["canvas_id"], "F1");
        assert_eq!(asked["criteria"], r#"{"contains_text":"News"}"#);
        maker.says(
            "slackLists.items.list",
            json!({
                "ok": true,
                "items": [{ "id": "Rec1" }],
                "response_metadata": { "next_cursor": "more" },
            }),
        );
        let args = linked(json!({ "limit": 5 }));
        let told = w.reads_slack(of, ITEMS, args, &slack).await.unwrap();
        assert_eq!(told["items"][0]["id"], "Rec1");
        assert_eq!(told["nextCursor"], "more");
        assert_eq!(maker.last("slackLists.items.list").1["limit"], "5");
    }

    #[tokio::test]
    async fn documents_are_written_as_slack_wants_it() {
        let (w, of, maker, slack) = may_write().await;
        links_one(&maker, &slack, &["C1"]);
        for (tool, more, method, field, is) in [
            (
                CREATE_CANVAS,
                json!({ "title": "T", "markdown": "# M" }),
                "canvases.create",
                "document_content",
                json!({ "type": "markdown", "markdown": "# M" }),
            ),
            (
                EDIT_CANVAS,
                json!({ "markdown": "M" }),
                "canvases.edit",
                "changes",
                json!([{
                    "operation": "insert_at_end",
                    "document_content": { "type": "markdown", "markdown": "M" },
                }]),
            ),
            (
                REPLACE_SECTION,
                json!({ "markdown": "M", "section_id": "temp:C:1" }),
                "canvases.edit",
                "changes",
                json!([{
                    "operation": "replace",
                    "section_id": "temp:C:1",
                    "document_content": { "type": "markdown", "markdown": "M" },
                }]),
            ),
            (
                ADD_ITEM,
                json!({ "column_id": "Col1", "text": "<!channel>" }),
                "slackLists.items.create",
                "initial_fields",
                json!([{ "column_id": "Col1", "rich_text": plain("<!channel>") }]),
            ),
            (
                CHANGE_ITEM,
                json!({ "row_id": "Rec1", "column_id": "Col1", "text": "x" }),
                "slackLists.items.update",
                "cells",
                json!([{ "row_id": "Rec1", "column_id": "Col1", "rich_text": plain("x") }]),
            ),
        ] {
            let mut args = with_key(more);
            if tool == CREATE_CANVAS {
                let args = args.as_object_mut().unwrap();
                args.remove("file");
                args.remove("ts");
            }
            let told = w.reads_slack(of, tool, args, &slack).await.unwrap();
            assert_eq!(told["state"], "delivered", "{tool}");
            let (_, sent, _) = maker.last(method);
            let sent: Value = serde_json::from_str(&sent[field]).unwrap();
            assert_eq!(sent, is, "{tool}");
        }
        let args = with_key(json!({ "name": "Any name, <i>" }));
        w.reads_slack(of, EDIT_LIST, args, &slack).await.unwrap();
        let (_, sent, _) = maker.last("slackLists.update");
        assert_eq!(
            (sent["id"].as_str(), sent["name"].as_str()),
            ("F1", "Any name, <i>")
        );
    }

    #[tokio::test]
    async fn a_document_is_changed_only_where_all_its_places_are_allowed() {
        let (w, of, maker, slack) = may_write().await;
        let add = async || {
            let args = with_key(json!({ "markdown": "M" }));
            status_of(w.reads_slack(of, EDIT_CANVAS, args, &slack).await)
        };
        links_one(&maker, &slack, &["C1"]);
        assert_eq!(add().await, 200);
        // Slack does not say that it is where the message is, or it is also
        // somewhere else.
        for places in [&[][..], &["C9"], &["C1", "C9"]] {
            links_one(&maker, &slack, places);
            assert_eq!(add().await, 403, "{places:?}");
        }
        // Not once something private was read.
        links_one(&maker, &slack, &["C1"]);
        let rights = w.state.store.slack_rights(of, None).await.unwrap().unwrap();
        let noted = w.state.store.note_slack_source(&rights, of.task, "C1");
        noted.await.unwrap();
        assert_eq!(add().await, 403);
        assert_eq!(maker.times("canvases.edit"), 1);
    }

    #[tokio::test]
    async fn what_was_made_on_a_task_needs_no_message() {
        let (w, of, maker, slack) = may_write().await;
        maker.says(
            "slackLists.create",
            json!({
                "ok": true,
                "list_id": "F7",
                "list_metadata": { "schema": [{ "id": "Col1", "name": "Name" }] },
            }),
        );
        let file = json!({ "id": "F7", "title": "Things" });
        maker.says("files.info", json!({ "ok": true, "file": file }));
        let new = json!({ "channel": "C1", "name": "Things", "idempotencyKey": Uuid::new_v4() });
        let told = w.reads_slack(of, CREATE_LIST, new, &slack).await.unwrap();
        assert_eq!(told["receipt"]["listId"], "F7");
        assert_eq!(told["receipt"]["listSchema"][0]["id"], "Col1");
        let item = |list: &str| {
            json!({
                "channel": "C1", "file": list, "column_id": "Col1", "text": "One",
                "idempotencyKey": Uuid::new_v4(),
            })
        };
        let add = async |of: RunOnTask, list: &str| {
            status_of(w.reads_slack(of, ADD_ITEM, item(list), &slack).await)
        };
        assert_eq!(add(of, "F7").await, 200);
        assert_eq!(add(of, "F8").await, 403);
        // To share it a person has to say yes.
        let share = json!({
            "channel": "C1", "file": "F7", "access_level": "write",
            "idempotencyKey": Uuid::new_v4(),
        });
        let asked = w.reads_slack(of, SHARE_LIST, share, &slack).await;
        assert_eq!(asked.unwrap_err().code(), Some("approval_required"));
        let card: String = sqlx::query_scalar("SELECT payload FROM issue_thread_interactions")
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert!(
            card.contains("Things") && card.contains("read and change it"),
            "{card}"
        );
        assert_eq!(maker.times("slackLists.access.set"), 0);
        // For somebody else it is not theirs.
        w.run("UPDATE chat_slack_writes SET account_id = 'UBEN'", &[])
            .await;
        assert_eq!(add(of, "F7").await, 403);
    }

    #[tokio::test]
    async fn a_file_of_the_task_is_shared_once_it_is_there() {
        let (w, of, maker, slack) = may_write().await;
        let text = ("a.txt", "text/plain", b"part=one".as_slice());
        let file = w.adds(&w.ann, of.task, text, &[]).await.unwrap();
        let way = |address: String| json!({ "ok": true, "file_id": "F5", "upload_url": address });
        let good = format!("{}/upload/1", slack.files);
        maker.says("files.getUploadURLExternal", way(good.clone()));
        maker.says(
            "files.completeUploadExternal",
            json!({ "ok": true, "files": [{ "id": "F5" }] }),
        );
        let wanted = |file: &Value| {
            json!({
                "channel": "C1", "attachmentId": file["id"], "thread_ts": "1.0",
                "idempotencyKey": Uuid::new_v4(),
            })
        };
        let up = async |args: Value| w.reads_slack(of, UPLOAD, args, &slack).await;
        let first = wanted(&file);
        let told = up(first.clone()).await.unwrap();
        assert_eq!(told["receipt"]["fileIds"], json!(["F5"]));
        let (_, asked, _) = maker.last("files.getUploadURLExternal");
        assert_eq!(
            (asked["filename"].as_str(), asked["length"].as_str()),
            ("a.txt", "8")
        );
        // The address is the secret, so the token stays here.
        let (_, sent, token) = maker.last("/upload/1");
        assert_eq!((sent["part"].as_str(), token.as_str()), ("one", ""));
        let (_, shared, _) = maker.last("files.completeUploadExternal");
        assert_eq!(shared["channel_id"], "C1");
        assert_eq!(shared["thread_ts"], "1.0");
        let files: Value = serde_json::from_str(&shared["files"]).unwrap();
        assert_eq!(files, json!([{ "id": "F5", "title": "a.txt" }]));
        assert_eq!(up(first).await.unwrap(), told);
        assert_eq!(maker.times("/upload/1"), 1);

        // What did not get there was never shared, so the same key is still good.
        let second = wanted(&file);
        maker.says(
            "files.getUploadURLExternal",
            way("https://files.b.example/upload/1".to_owned()),
        );
        assert_eq!(status_of(up(second.clone()).await), 422);
        maker.says("files.getUploadURLExternal", way(good));
        assert_eq!(status_of(up(second).await), 200);
        assert_eq!(maker.times("files.completeUploadExternal"), 2);

        // Only files of this task, as they were.
        let other = w.files_task(&w.ann, json!({ "title": "Other" })).await;
        let theirs = w.adds(&w.ann, other, text, &[]).await.unwrap();
        assert_eq!(status_of(up(wanted(&theirs)).await), 403);
        w.run("UPDATE assets SET sha256 = 'x'", &[]).await;
        assert_eq!(status_of(up(wanted(&file)).await), 403);
        assert_eq!(maker.times("/upload/1"), 2);
        w.clean_disk().await;
    }

    #[test]
    fn a_document_is_wherever_slack_says_so() {
        let document = json!({
            "shares": { "public": { "C1": [] }, "private": { "C2": [] } },
            "channels": ["C1", "C3"], "groups": ["C4"], "ims": ["D1"],
        });
        let all: Vec<_> = places_of(&document).into_iter().collect();
        assert_eq!(all, ["C1", "C2", "C3", "C4", "D1"]);
        assert!(places_of(&json!({})).is_empty());
    }
}
