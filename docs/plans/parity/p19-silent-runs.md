# P19 Runs that say nothing

Status: landed 2026-12-25 (f4317a3), written 2026-12-25. Follows P06. TS: `routes/agents.ts` (`watchdog-decisions`,
`runtime-requests/:requestId/resolve`), `modules/active-run-watchdog`.

A run at work that says nothing for an hour is marked, and after four hours more so. Now a person can put that off until
some time, let the run go on for another half hour, or say that it is fine. That is noted in the activity log.

Threats: only people with more than read access who may read the task of the run can do it. Nothing here stops or
continues the run itself, so the worst is that others hear later that it is silent.

What differs from TS:

- **S-a** This server begins no tasks to look into silent runs, so a decision never belongs to one, and an agent cannot
  decide. The scan that would begin them is in the backlog.
- **S-b** Runs ask on their task and not while they work, as there is no native runner. So
  `POST /heartbeat-runs/:runId/runtime-requests/:requestId/resolve` always answers that the run takes no answers, which is
  what TS answers for such runs.
- **S-c** `snoozedUntil` is a day or a time with its offset. TS takes a time without one as that of the server.
- **S-d** Of several times until which a run was put off the latest is shown; TS shows that of the last decision.

Tests: `routes_live_runs.rs`.
