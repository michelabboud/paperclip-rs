# W4-21, part 2: what runs by itself, and standing checks

Status: landed 2026-12-25 (462ea01), written 2026-12-25. Follows [part 1](w4-21-agent-timers.md), W4-29 and W4-30. Part 3 is the
conversation about automating a task. TS: `routes/responsibility-automation.ts`, `services/responsibility-automation.ts`,
`services/routine-standing-checks.ts`, and `responsibility-automation.ts` of the shared package.

`GET /companies/:companyId/responsibilities/automation`, `POST /routines/:id/standing-check-results`, and triggers of
the kind `heartbeat` for routines.

What it is: for each responsibility of a person, how much of its work runs without them, and which of the tasks they do
by hand could, with a guess at how from the title. A standing check is a routine that its agent does each time it wakes
up by itself; it says what it found.

## Threat sketch

- Who: another member, an agent of the company.
- What they want: the work of somebody else, the title of a private task, or a false report in the history of a routine.
- Way in: `ownerUserId`, the title of a task named in a report, the id of a routine.
- Answer: the same rule for whose dashboard it is as for the others. Tasks and projects are read with the rules of the
  reader. Only the agent of a routine reports on it, and it names only a task that it can read, which is shown only to
  those who can too.

## Decisions

- **A-a** Whether an agent wakes up by itself is answered by the timers themselves, so the view and what happens agree.
- **A-b** Unlike TS, routines in a project that the reader cannot see are left out.
- **A-c** Unlike TS, an agent cannot name a task that it cannot read. It is told the same as for one that is not there.
- **A-d** A routine with several such triggers, some turned off, is active while one is on. TS looks at the oldest.
- **A-e** Which run of the agent reported is in the activity log, not at the run of the routine.
- **A-g** Unlike TS, the note of a check is shown only to who may read the task that it names. Others see that the agent
  acted, also when the task is deleted or becomes private later.
- **A-h** Unlike TS, a check that found nothing does not start routines that wait for something to happen, nor does any
  report of the same routine.
- **A-f** Telemetry is not sent, as elsewhere in the port.

Tests: `routes_automation.rs`, `automation_rules.rs`.
