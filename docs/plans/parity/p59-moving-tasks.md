# P59 · Programs hand tasks on, assign, cancel and reopen them

Status: landed 2026-12-25 (27012d0). Written 2026-12-25. Mode: production. Seventh part of what programs from outside need. TS:
`services/headless-task-workflows.ts`, `services/headless-task-dependencies.ts` and their addresses in `routes/headless-queues-events.ts`.

**Goal.** A program can do with a task what a person does on the board, by its name: give it to an agent, hand it on to another channel, cancel
or reopen it, and have it wait for others.

**Threat sketch.** Who: a program with a limited key, or an agent. Through: the new addresses. They must not take work from others by accident,
give an agent what it could not give on the board, hide a task from its people or show it to others by moving it, or learn which tasks there are
that they may not read.

**How.** `routes_task_handling.rs`. What changes a task goes through the same function as on the board (`change_task`), with its checks and
wakes, and is told in the log afterwards. Handing off, and releasing into another channel, is one transaction in the store (`Moving` in
`task_claims.rs`), as it ends a claim.

**Decisions.**
- **MT-a** Tasks move only between open channels. Else others would read them, or their people would not any more. In TS they move anywhere.
- **MT-b** `task.dependencies_changed` does not say which tasks they are, as not everyone who reads one reads the others. The address for
  dependencies does, to who may.
- **MT-c** `task.ready` is told only of a task that somebody can take: of nobody, and that waits for nothing. In TS also of others.
- **MT-d** A circle of tasks that wait for each other is refused with 422, as on the board. In TS with 400.
- **MT-e** Who takes a task that is in progress from its agent and gives it to nobody puts it back to `todo`.
- **MT-f** The rules for what agents do to tasks are those of the board. Who has a claim may do all this without them, except for MT-g.
- **MT-g** An agent without trust cannot decide what a task waits for, nor move it to another channel or give it to nobody, also when it has the task: others would do what it wrote there.
- **MT-h** Tasks of others that an agent hands on or completes without a claim count as changes, for which agents have a limit.
- **MT-i** Assigning, cancelling and reopening are refused with 409 if somebody took the task meanwhile, unless with `force`. A run that begins in the same moment is not noticed, as on the board.
- **MT-j** `null` for the assignee or the description of a task on the board means none, as in TS. It was not heard before. As there, a task in progress stays so when the board gives it to nobody.

**Not here.** Questions and approvals on tasks, schedules, schemas, making many tasks at once, managed pools.

**Checks.** Tests in `routes_task_handling.rs` and `routes_task_claims.rs`.
