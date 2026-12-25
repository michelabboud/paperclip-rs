# W2-07 Files of tasks

Status: running, written 2026-12-25. Follows W2-06. TS: `routes/issues.ts` and `services/issues.ts` (attachments).

## Goal

People and agents attach files to tasks and comments. What a run attaches is a result of its work, and a Markdown file of
a run becomes a document to review (the second half of W2-05).

## Threats

- A file is as private as its task: every request by the id of a file asks first whether the task may be read, and answers
  404 if not.
- An uploaded page runs a script. As in W2-06 it is only downloaded, with a sandbox policy.
- An agent adds files to what others said, or takes files of another run for its own comment. Both are refused.
- Somebody makes a draft of another person public by pasting its address into a task. Only the author's own drafts become
  files of the task.
- Who may change the task may attach and delete; recovery runs that may only set a status may not.

## Steps

1. `attachments.rs` in the database crate: attach, list, delete, give to a comment, take drafts from a description.
2. `GET /issues/:id/attachments`, `POST /companies/:id/issues/:id/attachments`, `GET /attachments/:id/content`,
   `DELETE /attachments/:id`; `attachmentIds` of a new comment.
3. The files of a task in the start of its chat, and for its work products.

## What differs from TS

- **T-a** With a task its files leave the disk too, and with the row of a file. TS deletes the file first, so a failure
  there leaves a row without a file.
- **T-b** What an agent without trust attaches carries that mark on its work product.
- **T-c** A comment that comes with a change of the task (`PATCH /issues/:id`) takes no files yet; see `BACKLOG.md`.
- **T-d** Pages are downloaded with a sandbox policy, not only SVGs.

Tests: `routes_attachments.rs`, `attachments.rs` in the database crate, `services/file_types.rs`.
