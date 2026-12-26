# P123 · Pauses after runs that change nothing

Status: landed 2026-12-26 (85082b3). Written 2026-12-26. Mode: production. **Lane** `lane/p123-idle-runs`, from the main lane, independent of P119 to P122 · **Next** what is left of the task core

**What it is.** When the last two runs of an agent on a task ended well but changed nothing there, the next one has to wait: 2 minutes after the last one, then 4, 8, 16, and 30 at most. It costs money each time an agent starts and finds nothing new. This is TS `issue-rewake-throttle.ts`.

**How.** `paperclip-db/src/idle_runs.rs`, asked by `Store::enqueue_wakeup` in its transaction. A wake that is held back is filed as skipped (`issue_rewake_throttled`) and starts nothing. `POST /agents/:id/wakeup` answers 202 with `status: skipped`, why, and `nextAllowedAt`. No migration.

- Held back: whoever just wants a run on a task, a task that is given again, and what another agent writes.
- Never held back: what a person writes, answers, decisions, blockers that are gone, a run after one that failed, anything after something new was filed on the task, what an agent had itself told later, and what another agent writes while a run is at work on the task.
- Who just wants a run gets one at a time: while one waits that was asked for like that, or one works and nothing new came since it began, the answer is `skipped` (`issue_execution_deferred`). Else a program that asks every few seconds would fill the queue, and the pause would never begin. It is the same run whoever of them asks, and it works for who asked first: the others brought nothing new. A run that gave the task back does not count.
- A run changed something when it filed something on the task: a comment, a status, a document, a question, or a new part of it. Work in files alone does not count, as in TS.

**Threats.** Somebody keeps an agent from a task by asking for runs: a held one does not make the pause longer. Runs that are asked for each time it ends keep it at 30 minutes, which delays other agents only: people who write are heard at once. An agent gets round it with a comment: those of agents wait as well.

**Decisions.**
- **QM-a** (differs from TS) What the server starts by itself for a task that stands still is not held back here. It has its own pauses and asks a person after five times (P98).
- **QM-b** (differs from TS) The answer says until when. TS only says that it was skipped.
- **QM-c** (as TS) What was held back is not made up for later. A task that is to do or in progress is taken up again by P98. One that is in review or that its agent called blocked waits for a person, or for the next word after the pause.
- **QM-d** (as TS) It holds for people who ask for a run without writing anything too, since programs do so with their keys.

- **QM-e** (differs from TS) Reminders of an agent to itself are never held back, as it chose the time. At most 30 runs in a row come from agents without a person (P37).

**Checks.** `idle_runs::tests`, `services::task_wakes::tests`.
