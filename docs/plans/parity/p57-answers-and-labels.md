# P57 · Programs answer on tasks and change their labels

Status: landed 2026-12-25 (3509859). Written 2026-12-25. Mode: production. Fifth part of what programs from outside need. TS: `POST /issues/:id/comments` and
`PATCH /issues/:id/kv-labels` in `routes/headless-channels-schemas.ts`, `mutateIssueKvLabels` in `services/headless-labels-batch.ts`.

**Goal.** A program answers on a task and changes its labels, each time only if it knows what is there, and whoever follows the log is told.

**Threat sketch.** A key that may only say something must not do more by it, such as stop a run. A limited key must not get to tasks outside its
channels. Whoever takes a comment back expects it to be gone from the log as well. Labels can hold keys. Changes of labels by agents must
count as other changes of tasks do.

**How.** An answer is an ordinary comment (`speak`) with more to it (`NewComment.program`), and is saved with its entry in the log
(`board_events::tell_comment_on`). Migration 0167. Labels: `Store::change_labels`. Both find the task by id or name (`program_task`).

**Decisions.**
- **AL-a** All comments of people and agents on tasks in channels are told in the log, whichever way they are made, and elsewhere those of
  programs, but nothing that the server itself says. In TS it depends on the fields that are sent.
- **AL-b** Answers wake agents and put tasks back to work as other comments do. In TS those of programs do not.
- **AL-g** What an agent without trust says is marked in the log, and agents that are not to read it are told only that something was said. In TS
  its words are in the log for all.
- **AL-c** An answer by a key that may not `write` leaves the state of a task that is closed or blocked as it is, though
  the agent of a blocked one still hears of it. Files, `reopen`, `resume` and `interrupt` need a key that may also `write`.
- **AL-d** The log forgets what a comment said when it is deleted, and tells what it says when it is changed. In TS it keeps the first text.
- **AL-e** A change of labels that changes nothing is not told.
- **AL-f** A task can have 64 labels with values, also by several changes.

**Not here.** Labels on `PATCH /issues/:id`, blocks and schemas, reading a task as a program does, passing comments on to other places.

**Checks.** Tests in `routes_program_labels.rs`.
