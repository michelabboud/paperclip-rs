# P65 · Programs change tasks

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. Thirteenth part of what programs from outside need. TS: `PATCH /issues/:id` in
`routes/headless-channels-schemas.ts`, which answers programs before the board's own route does.

**Goal.** A program makes a task of what was only said in a channel, and changes a task that it may change: its labels, what its result has to be
like, who does it, its project, and what the board changes too.

**Threat sketch.** Who: a program with a limited key, or an agent. Through: the board's own address, which until now was closed to limited keys. They
must not change what their key does not allow, take a task from who has it, free themselves from the result that is asked for, or bring a task where
others read it.

**How.** `change` in `routes_task_handling.rs` reads what is asked and hands it to the way in which the board changes a task (`change_task`), so that
all its checks hold and all that follows from a change happens. What only programs change goes along as `ProgramChange` and is saved in the same
transaction (`paperclip-db/src/program_changes.rs`). The status is saved after that, as for the board.

**Decisions.**
- **CT-a** A key with `tasks.create` can take up what is in the backlog and set all of this with it, but not change a task that is under way: that
  needs `write`. In TS `tasks.create` is enough for all, also for ending a task.
- **CT-b** An agent does not change the state or the agent of a task that somebody has for now, itself included. It completes it, gives it back or
  hands it off with what shows that it has it. TS takes that here as well.
- **CT-c** A task that asks for a result is not set to done here. In TS that passes. At the board's own answer an agent with a full key still can;
  that is closed with the next part (P66).
- **CT-d** An agent does not change or take away what is asked of the result, as for handing off (SM-e).
- **CT-e** A task moves only between projects that everybody reads, while nobody works on it and it has no workspace. TS makes it private with a
  private project, and changes nothing about a workspace.
- **CT-f** What is not known in the request is refused. TS leaves it aside.
- **CT-h** An agent without trust moves its task to no other project, as with other channels: the project can be what says that it is not trusted.
- **CT-i** What is changed here is saved in two steps, the state last. If somebody changed the task between them, the answer is 409 and the first
  step is kept. The feed tells it.
- **CT-g** This is the answer to a key that may do only some things, to who sends the name of a profile, and to a change with `labels`, `for` or
  `resultSchema`. All others keep the board's answer, also a key with a fixed name.

**Not here.** Labels, data and results at the board's own address, moving a task to a private project, managed pools.

**Checks.** Tests in `routes_task_handling.rs`.
