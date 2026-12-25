# W4-21, part 1: agents that wake up by themselves

Status: landed 2026-12-25 (462ea01), written 2026-12-25. TS: `services/heartbeat/scheduling.ts` (`tickAgentTimers`),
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
  and so are the limits for a month of the agent and of the company, when a run is queued and when it starts.

## Decisions

- **T-a** When an agent wakes and when its run is queued are one transaction. In TS a server that stops in between
  loses the wake.
- **T-b** As in TS, the end of any run counts as a heartbeat, so an agent that just worked does not wake right after.
- **T-c** A day that allows no more, or an agent with nothing to do when it wants work only, does not count as a
  heartbeat. The agent wakes as soon as it may.
- **T-d** Such a run is told in a sentence why it began. In TS the adapters have a prompt for that.
- **T-e** `HEARTBEAT_SCHEDULER_ENABLED=false` turns the timers off, `HEARTBEAT_SCHEDULER_INTERVAL_MS` says how often to
  look. In TS the first one stops other work of the scheduler too.
- **T-f** In TS everybody in the company reads the output of a run without a task. Here a run by the timer is for the
  person that it works for, administrators and the agent while it works for the same person, as the agent looks at all
  of its tasks in it.
- **T-g** At most three runs by timers go on at once, so that one place is left for what somebody asks for. Those that
  were asked for come first, also in the queue of one agent, and who waits longest.
- **T-h** The timers do not run in an instance for a worktree, as in TS.
- **T-i** A limit counts however it was set: `month` (the short routes) and `calendar_month_utc` (the policy route, the
  CLI, TS) are both for a month, and the one set last counts. What the
  settings of the company say counts beside that, so the lower of the two stops, as for other runs. `lifetime` counts from the start. The policy route refuses
  other kinds, as in TS.
- **T-j** At the limit of the company one run is still queued. When it starts it is cancelled, its agent is paused and an
  approval is asked for, like for any other run. At the limit of the agent its timer is silent (see the backlog).

An instance whose agents have an interval set begins to wake them with this version.

Left for later, in the backlog: the limits for a day hold for other runs too in TS, and `wakeOnDemand: false` refuses
them.

Tests: `services/agent_timers.rs`, `agent_timers.rs`.
