# P58 · Programs take tasks for a while

Status: landed 2026-12-25 (27012d0). Written 2026-12-25. Mode: production. Sixth part of what programs from outside need. TS: `services/headless-task-queue.ts`,
`packages/shared/src/headless/leases.ts` and the claim addresses in `routes/headless-queues-events.ts`.

**Goal.** Several programs can work through the tasks of a channel: each takes one that is free, has it for a while, and completes it, says why
it failed, or gives it back. A task of a program that is not heard of any more is free again.

**Threat sketch.** Who: a program with a key of its own or a limited one, or an agent without trust. Through: the claim addresses. They must not
get tasks that they may not read, that a channel gives to others, or that belong to somebody else; not end the claim of another; not get around
the limits on what agents do to the tasks of others; and not learn from the log what they may not read.

**How.** `task_claims.rs` in the store says in one expression why a task is not free (`why_not`), for the search as well as when it is taken.
Whether somebody may is asked between the two, outside the transaction. The secret (`clm_…`) is told once, and only a digest is saved.
Migration 0168: two triggers, of which one ends a claim when somebody else moves the task on or gives it to another, wherever that is done.
`routes_task_claims.rs` has the addresses, and `watch` there takes tasks back every two seconds. Who waits shares `Standing` and `Rings` with
who follows the log.

**Decisions.**
- **CL-a** Agents get tasks of nobody only from channels, which share them. Elsewhere they get their own, and take by name what they may change. In TS they get all
  that they can read.
- **CL-b** An agent without trust takes nothing that is not its own.
- **CL-c** Who changes the state of a task or gives it to somebody else ends the claim. In TS the holder can still complete it.
- **CL-d** After somebody took up a blocked or closed task again, attempts are counted from the start. In TS it is blocked again at the next
  failure.
- **CL-e** `task.unblocked` does not say which task was done, as not everyone who reads one reads the other.
- **CL-f** What the holder of a claim says and which labels they change does not count as talk on tasks of others, for which agents have a limit.
- **CL-g** A run cannot check out a task that somebody has, and other agents cannot change it. Its holder can also change its labels.
- **CL-h** Tasks in channels that were put away are only taken by name.
- **CL-j** What an agent without trust says when it ends a claim is marked in the log as its comments are, and is not in the feed.
- **CL-k** Whoever waits is told only at the end that they may not take what is there, as something else can come.
- **CL-l** Deleting the comment with which a claim ended also takes its words out of the log. The feed names only the comment. The address of a pull request stays with the task as a work product.
- **CL-i** That claims run out is in the feed too. One waits at most two minutes for a task, and the key is checked again at each look.

**Not here.** Results with schemas, and reviews that have to be there before a task is done: these
are refused or not in this server yet. Moving a task on release, assigning, handing off, cancelling, reopening and dependencies are in P59.

**Checks.** Tests in `routes_task_claims.rs`.
