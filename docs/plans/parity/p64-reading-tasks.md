# P64 · Programs list and read tasks

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. Twelfth part of what programs from outside need. TS: `GET /companies/:id/issues` and
`GET /issues/:id` in `routes/headless-channels-schemas.ts`, which answer programs before the board's own routes do.

**Goal.** A program finds the tasks it may read by channel, state, labels, project, who has them and what is new, and reads one with all that was said
and asked on it.

**Threat sketch.** Who: a program with a limited key, or an agent. Through: the two addresses, which until now were only for the board. They must not
read tasks outside the channels of their key, learn where such a task is or that another one waits for it, or read what an agent without trust said
or asked. That a task outside those channels is there they can learn, by naming it: the answer is 403 and says nothing else of it.

**How.** `routes_program_tasks.rs`; `tasks_for_programs` in `paperclip-db/src/channel_posts.rs` puts all conditions into the query, before its limit.
The threads of a channel use the same query. Both addresses are now in the list that a limited key gets to, and answer it only in this way.

**Decisions.**
- **RT-a** A key that may do only some things, or only in some channels, always gets the answer for programs, also for a browser. TS lets some of
  its requests through to the board's own answer. A key that only has a fixed name, or that may do everything, keeps the board's answer.
- **RT-b** Others get it when they ask as programs do: `headless=1`, `ready`, `after`, `assignee`, `project` or a label with a value for the list, and
  `view=thread` for one task. TS also gives it for every task in a channel unless a browser asks; here the board's answer stays what it was.
- **RT-c** A question of an agent without trust is told to agents without its words, as the comment it came with. TS shows it. This goes by that
  comment. If it was deleted, agents get the question without its words. A question that came without a comment is told as it is, and so is what
  such an agent answered to a question of others.
- **RT-d** A list of a key that is limited to channels has only tasks of open channels that it may use. TS also has those of archived channels.
- **RT-e** After a time, what was said since counts too, as for the threads of a channel. TS looks only at the task.
- **RT-f** Labels are told as the event log tells them: the value of one whose name looks like that of a secret (`token`, `session`) is masked. TS
  tells it as it is.

**Not here.** Changing a task (next), managed pools.

**Checks.** Tests in `routes_program_tasks.rs`.
