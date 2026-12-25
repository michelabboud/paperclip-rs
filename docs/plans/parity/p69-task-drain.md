# P69 · Hold back new work before an update

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. W2-51 of wave 2. TS: `services/task-admission.ts`, `routes/instance-settings.ts`
(`/instance/task-drain`), `services/scheduled-work.ts`, `services/execution-projection.ts`.

**Goal.** Who runs the server can have it finish what agents are at and begin nothing new, see when nothing is under way any more, and update it then.

**Threat sketch.** Who: a member of a company, an agent, and somebody whose request is sent twice or at the same time as another. Through: the addresses, and
the moment between the look and the change. They must not stop the work of all companies, learn of the work of others more than a number, or have the server
told to be at rest while a run starts.

**How.** `services/task_drain.rs` holds in one lock whether work is held back and how much is under way. Who starts a run or looks whom to wake asks it first
and is counted in the same step. What people ask for is saved as always, and starts afterwards.

**Decisions.**
- **TD-a** Only the process knows of it, as in TS. A restart ends it, so that no server stays held back after an update. The plan of wave 2 thought of a table.
- **TD-b** Held back are runs, timers, monitors, watchdogs, retries and pools. Routines, scheduled posts, status cards, the reminders of what waits for a
  decision and jobs of plugins go on, as in TS: what is due then is not missed, and agents do it afterwards. With `purpose: "idle"` those rest, too. In TS
  nearly all of the server rests then; here claims still end, copies are made, and what was deleted is cleared away.
- **TD-c** `pendingWakes` counts what the server is looking through at the moment. A wake of a person is saved with their request and is not counted.
  What goes on by TD-b is only counted with `idle`, as `quiescent` would come and go otherwise.
- **TD-d** `quiescent` says that no run of an agent and no such look is under way. The answers that the server writes itself with a model, the setup test of an
  agent, jobs of workspaces and a job of a plugin that has begun are not counted; those end with the server as they always do.
- **TD-e** The reports `upgradeReadiness` and `idleSleepSafety` are for a cloud with runners that outlive the server. They are answered with 501.
- **TD-f** `POST /instance/task-drain/status` needs a signature of the cloud, which this server does not know: always 403, as in TS for others.
- **TD-g** Bad requests are 422 here (TS: 400), as everywhere in this server.

**Checks.** Tests in `services/task_drain.rs`, `routes_task_drain.rs`, `routes_live_runs.rs`, `services/live_runs.rs` and
`services/agent_timers.rs`.
