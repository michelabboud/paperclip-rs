# P43 · Tasks that are worked on

Status: running. Written 2026-12-25. Mode: production. TS: `checkout` and `release` in `services/issues.ts`, and the checkout before a run in
`services/heartbeat.ts`.

**Goal.** A task said "to do" while an agent worked on it, unless the agent said otherwise. Now it is in progress as soon as a run has it.

**Threat sketch.** Nothing new can be called. A run could undo what a person decided about a task: it does not begin one that waits for others,
and an answer does not take up what was blocked or set aside since.

**When a run checks a task out**, `todo`, `backlog` and `blocked` become `in_progress`, unless the task waits for others. An answer to a
question takes a task out of review; a comment leaves it there. Chats keep their status. **When a run releases it**, `in_progress` becomes
`todo`.

**Decisions.**
- **TP-a** A released task stays with its agent. TS takes it away, and there any agent can check it out. Here only the assignee can, so it
  would lie there.
- **TP-b** A task whose run ends without a word stays in progress, as in TS.

**Checks.** `a_task_shows_that_somebody_works_on_it` in `routes_issues.rs`.
