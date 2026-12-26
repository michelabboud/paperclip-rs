# P93 · Budgets stop what works, and a raise lets it go on

Status: landed 2026-12-26 (729c5a5). Written 2026-12-25. Mode: production. **Lane** `lane/p93-budgets-stop-work`, from P92 · **Next** the open lines of costs and AI accounts in the backlog

**What it is.** With P92 nothing begins past a budget, but what already worked went on to its end, however much that cost, and what was called off for it was forgotten. TS: `budget-live-usage.ts`, `budget-resume-continuation.ts`,
`cancelBudgetScopeWork` in `heartbeat/run-control.ts`.

**How.**
1. *Stopping.* When a budget is judged and is used up, all runs that it is for are ended in the same step that pauses its agent: those that work, wait in the queue or were to be tried again. Programs that a server started hear
   it within a second. Work of programs outside, which took their task themselves, is ended too: they learn it when they next ask for something. The log of each run says why.
2. *Counting while it works.* What a program says it cost so far (agents over ACP do) counts for the budgets until the run is booked. It is kept also when the run is stopped, as its program needs a moment to end. If the server
   breaks off before it could be booked, it is booked with that amount after 15 minutes.
3. *Going on.* When somebody raises a budget that is used up, each task whose run was stopped for it gets one run, with the rules of the runs that follow others: only when the task is still open, still the agent's, and no other
   run took care of it since. One that never began does what it was woken for. That is so also for one that somebody woke while the agent was paused for the budget: it is ended for that budget, too, and the newest run of a task
   goes on for all. Not those of programs outside, which take their tasks themselves, of agents that others may not start, and those whose program was done in the moment when they were stopped.

**Threats.**
- Work is repeated, or begun for somebody it is not for any more. The rules for runs that follow others hold, and one run is followed only once.
- A raise of one budget begins work that another one still stops. Those are looked at first, and go on when that one is raised.
- A stopped run looks as if it had cost nothing, so that its agent goes on. See 2.
- Somebody has an agent say that it cost much, to stop others. It records costs only for its own task and the project of that, so that it stops only budgets that its
  real cost would.

**Decisions.**
- **BS-a** (differs from TS) Work also goes on when the budget itself is set higher, not only when the question about it is answered.
- **BS-b** As in TS, nothing goes on by itself when a new month begins, only new work does.
- **BS-c** (differs from TS) An agent that is paused by hand when its budget is raised is not given its stopped tasks later. TS waits for it.

**Known limits.** Only a raise lets work go on: not a correction of costs that frees a budget, and of two budgets that stopped work at different times the first one raised can leave its tasks behind (both in the backlog). What a run
cost that is not booked yet counts in the present month, also when the run was of the last one, for at most 15 minutes. A raise in the moment between the end of a program and that of its run can have the task go on once more. Programs that say only at their end what they cost, as Claude and Codex without ACP, are not stopped by what they cost themselves, but by what others did. At most 200 runs go on after one raise. Runs without a
task, as those by a timer, do not go on; the timer comes again.

**Checks.** `routes_budgets.rs`, `services/agent_timers.rs`.
