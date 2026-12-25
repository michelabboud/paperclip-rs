# P51 · An agent that watches a task

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. Slice W2-20. TS: `services/task-watchdogs.ts`, `services/task-watchdog-scope.ts`,
`/issues/:id/watchdog` in `routes/issues.ts`, the mandate in `adapter-utils/server-utils.ts`.

**Goal.** Work does not end unseen. An agent can be set to watch a task: once nothing goes on with it and the tasks below it any more, the agent
looks why, and either says that it is right so or gets the work going again.

**Threat sketch.** A watchdog starts by itself, costs money and may change what others work on. So it looks once at the same standstill and at
most 24 times a day. It works for whoever set it and may do only what an agent may do for them. While it looks it is held to the task it watches
and those below it, and may change something only while that is as it was when it was woken. It cannot decide who watches, and nobody watches
a watchdog. Titles and names of private tasks are not written where others could read them.

**How.** `issue_watchdogs` (migration 0163) has one per task. Every half minute (as for scheduled checks) the server looks at each tree
(`task_watchdogs.rs`). Nothing is done while a run, a wake-up or a scheduled check is there, while the tree is paused, or in the 15 seconds in
which the first run of a new task may still come. Else a fingerprint is made of the open tasks at the ends of the tree: status, who has them and what
they wait for. If that, or more than that, was looked at already, it is quiet. Else the agent gets a task "Watchdog review for …" below the
watched one, or its last one again, and is woken with the mandate. It has looked once that task is done, blocked or waits for somebody.

**Decisions.**
- **WD-a** A watchdog has the rights of the person who set it. In TS it can change all that it watches, also what belongs to others.
- **WD-b** What holds a run to its tree is the task it works on, not a note in its wake-up as in TS. So a run that a comment or a retry started
  is held as well.
- **WD-c** At most 24 times in a day for one task. TS has no limit, and two standstills that follow each other would go on for ever.
- **WD-d** A scheduled check counts as something that goes on, as for reviews (P49).
- **WD-e** A cancelled review counts as looked at. In TS it is opened again half a minute later.
- **WD-f** What it says on a watched task is not held back once work goes on there. Only changes are.
- **WD-g** An open task whose parts are all closed is an end of the tree. In TS it is none, so that its standstill is looked at only once.
- **WD-h** Another agent or person gets a new review task, as the last one can say what only the others may read.
- **WD-j** Every request of its run that changes a task is looked at where the run is recognised, so that no address is left out. Outside the
  tree all of them are refused, also those for documents and files, and so is starting or changing agents and routines. What it says or leaves there may come later (WD-f); a comment that puts a
  task back to work is a change.
- **WD-k** A review that is only "in review" once its run has ended counts as looked at. In TS it is opened again.
- **WD-l** An agent that could not look at a private task cannot be set, instead of being silent.
- **WD-m** For nobody in particular (the local operator), the task it looks in belongs to whom the watched one does, as for any new task.
- **WD-i** The task of a watchdog is no part of the watched one: its agent is not woken because that one was closed.

**Not here (BACKLOG).** The follow-up for a bug of Paperclip outside the tree (`watchdogDiscovery`), and that the tasks a watchdog makes wait for
each other. The mandate says to describe such a bug on the review task instead. After the first of several repairs something goes on in the tree,
so that the others wait until it stands still again (as in TS).

**Checks.** Tests in `task_watchdogs.rs` (store) and `routes_task_watchdogs.rs`.
