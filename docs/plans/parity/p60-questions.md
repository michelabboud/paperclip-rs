# P60 · Programs ask on tasks, and answer

Status: landed 2026-12-25 (2d7c828). Written 2026-12-25. Mode: production. Eighth part of what programs from outside need. TS: `askOnIssue`, `confirmOnIssue` and
`resolveInteractionOnIssue` in `services/headless-events-schedules-interactions.ts`, and `requeuePoolTaskOnResolve` in
`services/issue-thread-interactions.ts`.

**Goal.** A program that cannot go on asks in one line, and gives the task back until there is an answer. Another one, or a person on the board,
answers, and the task can be taken again.

**Threat sketch.** Who: a program with a limited key, or an agent. Through: `/ask`, `/confirm`, `/approve` and `/reject` of a task. They must not
answer what only a person or somebody else may, say yes for a tool that waits, stop work of others by asking on their tasks, put words of an agent
without trust into the log for all, or have such an agent set tasks going.

**How.** That a question is asked is one more way to end a claim (`ClaimEnd::Ask`), so it is one transaction with the comment and what is told.
`Store::after_answer_on` tells of an answer and has the task go on; the addresses here, those of the board and answers in a comment all use it.
The addresses are in `routes_task_questions.rs`.

**Decisions.**
- **QU-a** Who asks on a task that they do not have needs the right to change it, as the task is blocked by that. In TS they need only to see it.
- **QU-b** Nothing can be asked or answered on a closed task (409). In TS asking opens it again as blocked.
- **QU-c** A key that was used for another question is refused with 409. In TS the other question is returned.
- **QU-d** An agent without trust can ask on its own task, marked in the log as its comments are, but not answer.
- **QU-e** After a no at `/reject` the task stays blocked, and after a no on the board it goes on, both as in TS.
- **QU-f** What stands for a tool that waits or a secret that is proposed is decided on the board, by people too, as in TS.
- **QU-g** Asking and answering here wakes nobody as a comment does. An answer wakes the agent of the task if the question says so.
- **QU-i** An answer of a program has a blocked task with an agent go on, and so has the board when the question was to requeue it. After another
  answer on the board, the agent is woken and sees for itself, as in TS.
- **QU-j** What a person says with an answer on the board stays in the log, as in TS. What is said here goes with its comment.
- **QU-k** The comment of a question or an answer ends no other question.
- **QU-h** Texts are as long at most as on the board, and a question is refused when it is empty.

**Not here.** Schedules, schemas, making many tasks at once, managed pools.

**Checks.** Tests in `routes_task_questions.rs`.
