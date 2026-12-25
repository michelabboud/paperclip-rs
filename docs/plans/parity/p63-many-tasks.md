# P63 · Many tasks at once

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. Eleventh part of what programs from outside need. TS: `createBatchIssuesPlan` in
`services/headless-labels-batch.ts` and `packages/shared/src/headless/plans.ts`.

**Goal.** A program lays out a piece of work as tasks that wait for each other, and makes all of them in one go or none.

**Threat sketch.** Who: a program with a limited key, or an agent. Through: `POST /api/companies/{id}/issues/batch`. They must not make more tasks
than an agent may make one by one, learn of tasks they may not read by waiting for them, have tasks wait when they are not trusted to say so, or
read what somebody else made by guessing their key.

**How.** `routes_task_batches.rs` reads the plan, puts it in order and makes each task ready as `POST /channels/posts` does. `create_batch` saves all
in one transaction, each after those it waits for. What tells of a new task (`tell_of_new`) is the same as for one, after all are saved. Migration
0171 keeps which tasks were made with a key.

**Decisions.**
- **MT-a** A key belongs to the agent or person who uses it. In TS it belongs to the company, so that one could read the answer to another.
- **MT-b** Who asks again gets the tasks as they are now, without those that are gone or that they may not read any more. TS keeps the first answer.
- **MT-c** The limits of an agent count all tasks of a plan before any is made: 100 in a run, or in an hour without one, and 200 for others.
- **MT-d** Tasks are made in the order in which they were said, except that each comes after those it waits for.
- **MT-e** A task is told as ready only when nothing it waits for is open. In a plan without a channel, the tasks are on the board, and the log
  tells of them without a channel.
- **MT-f** An error says which task it is about. The code is in `code`, as everywhere here (TS also has it in `error`).
- **MT-g** A need that is neither a key of the plan nor looks like a task is an unknown key. One that looks like a task and cannot be read is not
  found.

- **MT-h** An agent makes one plan at a time, and gets 429 for another meanwhile. Else each would be counted as if the others were not there.
- **MT-i** Whatever is wrong with a plan itself is told with 422, also where the address for one post says 400.
- **MT-j** The log does not tell what a new task waits for, as not everybody who reads the log may know of these tasks. TS tells it.

**Not here.** Changing tasks and listing them for programs, and managed pools.

**Checks.** Tests in `routes_task_batches.rs`.
