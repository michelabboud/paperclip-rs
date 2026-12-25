# P41 · Agents that look again later

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. Follows P37 to P40. TS: `services/issue-monitors.ts`, the monitors in
`services/heartbeat/scheduling.ts` and `services/issue-execution-policy.ts`.

**Goal.** A task waits for something outside, such as a build. Its agent says when to look again, ends its run, and is woken then. The skills of
Paperclip tell agents to do so.

**Threat sketch.**
- The field that has the monitor also has how far a task is trusted, which only people set. An agent can send only the monitor; anything else
  that differs from what is saved is refused, and nothing else of what it sends is saved.
- An agent has others work, or itself for somebody else. Only the agent of the task sets its monitor, and the run speaks for the person whose
  task it is. A run without trust can only have itself look.
- An address with a secret in it is saved. Of `externalRef` only that there is one is saved.
- A monitor that makes a task at its limit gives work. Who may not give a new task may not set that, and the task counts as made by the run
  that did. The open one is used again, and it makes no more of them itself.
- Checks without end cost money. `maxAttempts` and `timeoutAt` end them, and budgets hold.

**`PATCH /issues/:id`** takes `executionPolicy.monitor`: `nextCheckAt`, `notes`, `kind`, `serviceName`, `externalRef`, `timeoutAt`,
`maxAttempts`, `recoveryPolicy`; `null` ends it. For tasks of an agent that are `in_progress` or `in_review`. One task shows it as in TS
(`monitorNextCheckAt` and others, `executionPolicy.monitor`, `executionState.monitor`).

**`POST /issues/:id/monitor/check-now`** for people and the agent of the task.

**The server** looks as often as for the timers of agents, and not in a copy for a worktree. It wakes the agent (`issue_monitor_due`), after
which the monitor is done. At a limit it wakes the agent a last time, says so on the task (`escalate_to_board`) or makes a task
(`create_recovery_issue`). What cannot be woken, as when the work or the agent
is paused or its budget is reached, is tried again after 30 seconds, then twice as long each time up
to an hour. A task that is closed, stopped or given to a person has no monitor any more.

**Decisions.**
- **TM-a** A table of its own (migration 0160) instead of columns, `execution_policy` and `execution_state` of a task, for the first reason
  above.
- **TM-b** `nextCheckAt` has to be in the future, as TS wants it of its own tool. Its `PATCH` takes any time.
- **TM-c** Who sends `executionPolicy` with nothing but the monitor changes only that, also a person.

**Not yet.** A monitor for a new task; `check-now` for a run that waits to be tried again; the quota of a provider as a monitor of the server;
agents woken by an event of a service.

**Checks.** Tests in `routes_issues.rs`: looking again, closing, what an agent cannot set, limits with each way to go on, looking now.
