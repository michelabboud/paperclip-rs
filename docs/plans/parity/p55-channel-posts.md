# P55 · Posts and tasks in channels, and the log of events

Status: landed 2026-12-25 (3509859). Written 2026-12-25. Mode: production. Third part of what programs from outside need. TS: `services/headless-post-group-commit.ts`,
`createChannelPost` and `listChannelThreads` in `services/headless-channels.ts`, `services/headless-board-events-write.ts`.

**Goal.** A program files something in a channel with one call: a mere post, or a task that somebody takes up. It lists what is in a channel.
What is filed is told in a numbered log, which programs will follow (next slice).

**Threat sketch.** A post must not get past what holds for every new task: who may give work to whom, trust of a run, the limits on it. What is in
a private channel must be private from the first moment, and an answer to "file this once" must not show somebody else's hidden task. Texts in
the log must not outlive their task, nor hold keys. A name of a label ends in a JSON path, so it may hold only plain characters.

**How.** A post is an ordinary new task (`ready_issue`, `save_new_issue`) with `IssueCreator.post`. The store files it in the same transaction
(`channel_posts::file_on`): it makes the channel if it is not there, closes the task if that is private, puts labels on, and adds to
`board_events` (`board_events::append_on`). Migration 0166. Addresses: `POST /companies/:id/channels/posts`, `GET /companies/:id/channels/threads`.

**Decisions.**
- **CP-a** The rules for giving work to an agent hold for posts too, and it is woken. In TS neither is so for posts.
- **CP-b** A hidden channel is as empty as one that is not there. In TS the one is "not found" and the other empty, which tells them apart.
- **CP-c** With a key that was used for something that one may not read, the answer is a conflict.
- **CP-d** Entries of the log go away with their task. In TS they stay with their texts.
- **CP-e** An agent that is not in a private channel gets no task there.
- **CP-f** Tasks that are only in channels are not in the list of all tasks, unless one asks for those of one agent. In TS they are missing there
  too.
- **CP-g** Posts are saved one by one. TS gathers many of the same moment into one transaction, which SQLite does not need.
- **CP-i** A post counts in all limits on how much agents make and hand on, as it can become a task later.
- **CP-h** Blocks and schemas are refused until they are here.

**Not here.** Following the log, answers by programs, changing labels, schemas, claims.

**Checks.** Tests in `routes_program_posts.rs`, `program_labels.rs` and `board_events.rs`.
