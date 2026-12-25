# P49 · Trying a task again, and deciding on a review nobody looks at

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. TS: `POST /issues/:id/stalled-review-decision` and `POST /issues/:id/retry` in
`routes/issues.ts`, `services/stalled-review-decisions.ts`, `services/task-retry.ts`, `services/issue-review-attention.ts`.

**Goal.** People can move on a task that stands still. When its last run failed they have the agent go on with one press. When it is in review
and nobody will look at it, they approve it, ask for changes or send it back.

**Threat sketch.** Both start an agent, which costs money and speaks for whoever pressed. Only people may, not those who only look, and on a
private task only who takes part in it (as for a comment). Only its owner has a chat tried again. A press that is sent twice gives one run. A
run that waits or works already is joined.

**How.** A review is stalled when no person has it and there is no run, question, approval, recovery or scheduled check for it, and no chat
outside. The inbox did not look at scheduled checks before and now does. The review ends only if it is still one when that is saved. The note
is saved with it. A retry looks at the last run and makes the next under one lock. The next names the one it follows and is for
the person who pressed. If something else happened since they looked, they are told so and nothing begins.

**Decisions.**
- **RT-a** A task that waits for others gets a 409 on retry: its run would find nothing to do. It is woken once they are done.
- **RT-b** `move_forward` never begins a run here, as nothing keeps what is left of an ended run. It says that the task moved on.
- **RT-c** An agent with the right `tasks:retry` cannot press it yet (BACKLOG).
- **RT-d** Whoever presses without being a member of the company does not have the run speak for the person of the one before. It is decided
  as for any other run.

**Checks.** Tests in `routes_task_moves.rs`.
