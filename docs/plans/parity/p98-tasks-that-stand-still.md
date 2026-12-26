# P98 · Tasks that nobody works on any more

Status: landed 2026-12-26 (729c5a5). Written 2026-12-26. Mode: production. **Lane** `lane/p98-tasks-that-stand-still`, from P97 · **Next** what people can answer when they are asked about such a task (recovery actions)

**What it is.** A run ends without finishing its task and nothing follows: the task stays open and nobody works on it. TS notices that and has the agent go on (`services/recovery/assigned-work-invariant.ts`, `assigned-work-sweep.ts`). Here nothing did.

**The rule.** An open task (`todo`, `in_progress`, `blocked`) that an agent has and no person, has at any time one of these:
1. a run that works or waits to,
2. something that will start one: a retry, a wake, a check that is due later, a case that is handed over, the routine or watchdog it belongs to,
3. somebody whose move it is: a question, an approval, other tasks, its parts, a budget, a pause, a person who stopped it, a talk, or whoever said that it is blocked.

Else it stands still. 90 seconds after the last thing that happened to it, its agent is woken (`issue_continuation_needed`, or `issue_assigned` when it never had a run). Each time is filed as `issue.assigned_work_continued`.

**Addresses.** `GET /companies/:id/assigned-work-invariant`: how many tasks stand still and what the others wait for. For people only.

**Threats.**
- Runs without end that cost money. After five times without anything a person did, no more; the waits grow (2, 4, 8, 15 minutes). Ten start in a minute at most. Budgets, pauses and the limit of waiting runs hold as for any other wake.
- Work begins that a person stopped, or on a task that others may not read. A run that was cancelled counts as stopped by a person unless the server itself did it. The wake goes the same way as all others, and the run is refused like them if its agent may not read the task.
- Two starts for one standstill. Looking again, filing and waking are one transaction.
- The report tells of private tasks. It counts only those that the reader may read.
- An agent files the entry itself, or a person's, to be asked less or more. Only entries of the server and of people count.

**Decisions.**
- **SW-a** (differs from TS) After five times a person is asked, with a recovery action of the board that shows among what waits for people. It ends by itself when a person does something about the task (reading it is nothing), or when the task is closed, given to somebody else or blocked. TS goes on up to six times an hour without end, and relies on other parts to stop.
- **SW-b** (differs from TS) What nobody touched for seven days is only counted, whatever its status; in TS only blocked tasks. Else an update of an old server would start work on everything that was ever left open.
- **SW-c** (differs from TS) A blocked task is never taken up. TS undoes blocks that its own recovery made; no part of this server makes any, except for a program that failed at a task too often, which a person has to look at.
- **SW-d** Tasks of routines belong to their routine, which takes them up at its next time.
- **SW-e** (differs from TS) When an agent cannot be woken, nothing is filed, and it is tried again a minute later. TS files each refusal.
- **SW-f** `HEARTBEAT_SCHEDULER_ENABLED=false` turns it off, as with timers and monitors.

- **SW-g** What a person did is a list of names of entries that count, not of those that do not: the web app files much for people who only look at something. The same list now holds where agents among themselves are stopped after so many runs.
- **SW-h** Each time starts anew with the retries of a run that fails (the wake is a new one). So a task that fails for a passing reason can have up to five times the usual retries before a person is asked. That is meant: the reasons are over at different times, budgets hold, and the number is bounded.
- **SW-i** An agent that is set up not to go on by itself after it took all its turns (`maxTurnContinuation.enabled: false`) does not here either: a person is asked at once.
- **SW-j** A comment of the agent on what it waits for does not count, as nobody can tell from it. What counts are a question, an approval, a decision that wakes it, tasks that block, the status, and a check that is scheduled. The run is told so when it is woken. Offers that nobody has to answer (a routine, a bar, an automation, a change of a dashboard) do not count.

**Not here.** A run that says it works though its server is gone is ended when a server starts. `agentsWithStalledSlots` is always empty and `automaticWork` always normal, as this server has neither native runs nor the brake for a whole company.

**Also.** When a run asks for so many secrets that one is refused, that is filed like other refusals (from the review of P95).

**Checks.** `services/standing_tasks.rs`, `routes_live_runs.rs`.
