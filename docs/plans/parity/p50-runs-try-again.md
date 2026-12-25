# P50 · Runs that are tried again by themselves

Status: running. Written 2026-12-25. Mode: production. TS: `services/heartbeat/retries.ts`, `execution-recovery-attempt.ts`, the error patterns
in `parse.ts` of the Claude and Codex adapters, `POST /issues/:id/scheduled-retry/retry-now`.

**Goal.** Work does not stop because a model was busy for a minute, an account is used up until three o'clock, a run had no turns left or the
server was restarted. The server tries again by itself, a few times and later each time.

**Threat sketch.** A run that fails for ever would cost money for ever: each reason has its own small number of times, which the runs that
follow each other share. The next run is for the same person as the last. What it was told is taken from the server's own note, not from the
agent. Before it begins it is looked at whether the agent still has the task and may run.

**How.** What ends a run also saves the next one (`run_retries.rs`), so that none is lost when the server stops in between. It waits as
`scheduled_retry`. Every five seconds those whose time has come are queued, or given up with the reason. A word in the log of the run says when
it is tried again.

| Ended because | Times | Wait |
|---|---|---|
| the model was busy | 2 | 30 s, 60 s |
| the account is used up | the same 2 | until it is free again, if that is said and within 8 days |
| no turns were left | 2, or by the settings of the agent | 1 s, or by its settings |
| the server ended | 6 within an hour | none, 30 s, then 60 s |

**Decisions.**
- **TA-a** Only what Claude and Codex say in their error and beside their answer counts, not all that they wrote. TS also looks at the whole
  output, in which an agent can write about a "rate limit" itself.
- **TA-b** An account that does not say when it is free again is not tried: somebody has to look at it (as in TS).
- **TA-c** A run by the timer of an agent is not tried again, as the next one comes by itself.
- **TA-d** Without a time zone, a time is read by the clock of this machine, on which the program ran.

**Not here.** TS also holds back new runs while the account of an agent is used up, and tries a crash of Codex again (BACKLOG).

**Checks.** Tests in `run_retries.rs` (both) and `routes_task_moves.rs`.
