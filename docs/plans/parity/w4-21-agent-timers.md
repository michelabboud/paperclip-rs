# W4-21, part 1: agents that wake up by themselves

Status: running, written 2026-12-25. TS: `services/heartbeat/scheduling.ts` (`tickAgentTimers`),
`services/heartbeat/timer-policy.ts`, `services/scheduled-work.ts`.

Why now: W4-21 brings standing checks, which an agent does each time it wakes up by itself. The port had no timer for
that, so no agent ever did (noted in the split of wave 1 under P20).

What it is: an agent with `heartbeat: { enabled: true, intervalSec }` in its settings gets a run without a task when
that much time went by since its last heartbeat.

## Threat sketch

- Who: a member who may change the settings of an agent; an agent that works on itself.
- What they want: to spend the money of the company, or to keep the server busy.
- Way in: `intervalSec`, and many agents.
- Answer: nothing wakes unless `enabled` is `true`. It is looked at every 30 seconds, never more often than every 10.
  One run by the timer at a time for each agent. The limits for a day (`maxDailyRuns`, `maxDailyCostCents`) are kept,
  and the budgets of the company stop a run when it starts, as for any run.

## Decisions

- **T-a** When an agent wakes and when its run is queued are one transaction. In TS a server that stops in between
  loses the wake.
- **T-b** As in TS, the end of any run counts as a heartbeat, so an agent that just worked does not wake right after.
- **T-c** A day that allows no more, or an agent with nothing to do when it wants work only, does not count as a
  heartbeat. The agent wakes as soon as it may.
- **T-d** Such a run is told in a sentence why it began. In TS the adapters have a prompt for that.
- **T-e** `HEARTBEAT_SCHEDULER_ENABLED=false` turns the timers off, `HEARTBEAT_SCHEDULER_INTERVAL_MS` says how often to
  look. In TS the first one stops other work of the scheduler too.

An instance whose agents have an interval set begins to wake them with this version.

Left for later, in the backlog: the limits for a day hold for other runs too in TS, and `wakeOnDemand: false` refuses
them.

Tests: `services/agent_timers.rs`, `agent_timers.rs`.
