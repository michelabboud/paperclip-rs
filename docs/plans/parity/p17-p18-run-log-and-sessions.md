# P17 and P18 The log of a run, and sessions that go on from run to run

Status: landed 2026-12-25 (f4317a3), written 2026-12-25. TS: `routes/agents.ts` (runtime state, task sessions, reset, log of a run),
`services/heartbeat.ts` and `services/heartbeat/run-state.ts`, `services/run-log-store.ts`,
`packages/adapter-utils/src/session-compaction.ts`.

## Goal

The page of a run reads its log, and the page of an agent shows its sessions and has them forgotten. Before this, each run
of an agent began from nothing. Now a run goes on with the session of the last one on the same task.

## Threats

- A session remembers what was read in it. A run goes on with it only when the settings, the folder, the instructions, the
  person it works for, the boundary of an agent without trust and the rule on what it may read are all the same.
- When the content of a run is deleted, its sessions are forgotten too, also by a run that is going on with one just then.
  That goes for all sessions that began with the same one, as some programs give a new id at each run.
- Sessions belong to tasks. Who manages agents sees those of tasks they may read; of a last run on another task only the
  status.
- The log of a run is for who may read its task, and not for agents without standard trust.
- When the program does not know the session any more, the run begins a new one, but only if it failed
  without a trace of work in its output. Work is not done twice.
- As in TS, a person who may no longer read a project may still go on with a session that read it on their task.

## Steps

1. Migration 0150: where the line of each event ends in the log, the sessions, when they were last reset.
2. `GET /heartbeat-runs/:runId/log` from the events of the run; long output is kept in parts, not cut.
3. Choose, resume, keep and drop the session in `services/task_sessions.rs` and `services/heartbeat.rs`.
4. `GET /agents/:id/runtime-state`, `GET /agents/:id/task-sessions`, `POST /agents/:id/runtime-state/reset-session`.

## What differs from TS

- **R-a** The log is made from the events of the run, of which 10,000 are kept. There is no file.
- **R-b** Only runs on a task go on with a session. TS also takes any `taskKey` that a wake names.
- **R-c** Another person to work for begins a new session. TS looks only at the account of the model.
- **R-d** After two failures in a row without any use of a model the session is dropped. TS tries it forever.
- **R-e** A reset also counts for runs that are at work: they do not save their session.
- **R-f** The runtime state is read from the runs, sessions and costs, and not stored. `stateJson` is empty, and the goals of
  Codex are null.
- **R-g** Sessions of `cursor_cloud` and `acpx_local` do not go on. The first is in the backlog.
- **R-i** A run of Hermes never begins anew by itself, as in TS: its plain text does not tell whether it worked.
- **R-h** The prompt is as long for a run that goes on as for a new one.

Tests: `routes_agent_sessions.rs`, `services/task_sessions.rs`, `services/heartbeat.rs`.
