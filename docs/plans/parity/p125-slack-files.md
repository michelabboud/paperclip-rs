# P125 · Files, canvases and lists in Slack

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p125-slack-files`, from P129 · **Next** Slack's own search with a sign-in of each person

**What it is.** An agent can read a file, canvas or list that somebody linked in a message, upload an attachment of its task, make canvases and lists, and write in them. TS `connectors/slack-document.ts`, `slack-writes.ts` and `slack.ts`. This is the third part of what P122 planned.

**Tools.**
- Reading: `slack_file`, `slack_read_canvas`, `slack_canvas_sections`, `slack_list_items`.
- Writing: `slack_upload_file`, `slack_create_canvas`, `slack_edit_canvas`, `slack_replace_canvas_section`, `slack_create_list`, `slack_create_list_item`, `slack_update_list_item`, `slack_edit_list`.
- After a yes only: `slack_share_list`.

All of it follows the rules of P121 to P124: whose eyes count, where may be written, one key for each write, cards.

**How.**
- `services/slack_documents.rs` has what is special to documents. The tools stand in the lists of `slack_reading.rs` and `slack_writing.rs`.
- A document is known by the message that links it, or by the receipt of a write of the same task, person and channel that made it.
- An upload has three steps: Slack says where to, the bytes go there, and only then the file is shared. Until the last step nobody sees it. So only that step is filed as a write.

**Threats.**
- An agent guesses the id of a document: the id alone gives nothing. The person it works for has to see the message that links it.
- The token of the bot goes to somebody else: files are fetched from, and brought to, `https://files.slack.com` only, without a name or port in the address, and never where that sends on to. An upload carries no token.
- Something private gets into a document that others see: once anything private was read for the task or for other parts of the same work, documents are not written to at all, as Slack does not say who sees them.
- A document is also somewhere else: each channel that Slack names for it has to be one where the agent may write. With more than 20 it is refused.
- A file of another task or company is uploaded: only attachments of this task, unchanged since they were kept, and none that comes from work that is not trusted.
- What is in a document gives orders: it is told as `untrusted`.
- It fills what an agent can keep in mind: only text, up to 256 KB. Of all else only name, kind and size are told.

**Decisions.**
- **QV-a** (differs from TS) An upload that did not get to Slack is no write, and its key is still good. TS files it as failed or not certain.
- **QV-b** (differs from TS) Also the channels under `channels`, `groups` and `ims` of a document count as places where it is, and not only its `shares`.
- **QV-c** (differs from TS) `slackLists.update` gets the list as `id`, as Slack documents it. TS sends `list_id`.
- **QV-d** (differs from TS) What a card says of a document in a private channel leaves out its name and the message. Were they told, they would count as read there, and the document could not be written to after the yes.
- **QV-e** Markdown of canvases goes to Slack as it is. It has no form that calls everybody. Texts in lists are sent as plain text.
- **QV-f** A receipt has the ids of what was made, and the columns of a new list. Without them nothing can be written into it.
- **QV-g** As TS, the bot can write in a document that the person only may read in Slack. What the person sees and where the agent may write is looked at, but Slack does not tell the bot what that person may change. In BACKLOG.

**Checks.** Each threat has a test against the Slack of `slack_app::tests`, which also stands for where Slack keeps files.
