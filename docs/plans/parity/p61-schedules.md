# P61 · Posting later

Status: running. Written 2026-12-25. Mode: production. Ninth part of what programs from outside need. TS: `createSchedule`, `listSchedules`,
`cancelSchedule` and `createScheduledBoardPostsWorker` in `services/headless-events-schedules-interactions.ts`.

**Goal.** A program or a person has something posted in a channel or on a task later, once or again and again, sees what is to come and cancels it.

**Threat sketch.** Who: a program with a limited key, or an agent. Through: `/schedules` of a company. They must not have something posted that they
could not post now or then, go on posting after their key was taken back or they left, learn of private channels and tasks by what is scheduled
there, or fill the board and have agents work without end.

**How.** Migration 0169 keeps what is to be posted and with what its author came (`CameWith` in `auth.rs`; of a key only the hash). When it is due,
`routes_schedules::watch` signs in with that again and goes through the same functions as somebody who posts now. The key of each time
(`schedule:<id>:<count>`) keeps it from being posted twice when the server stops in between.

**Decisions.**
- **SC-a** Each time the author signs in again. A key that was taken back, a member who left or an agent that is paused or let go ends the schedule
  as `failed`, with the reason. In TS it goes on. What an agent schedules in a run is done with the rights that the run had, without the run.
- **SC-b** Who schedules needs the right to post there as well as `schedules.create`. In TS the second is enough.
- **SC-c** A channel is made when something is first posted there, not when that is scheduled.
- **SC-d** Agents without trust cannot schedule. Agents cancel only their own; people cancel all that they can see, as in TS.
- **SC-e** Everybody sees their own schedules, also when they cannot read the task any more, so that they can end them.
- **SC-f** `every` is one minute at least, and an author can have 100 that wait. `in` and `at` together are refused. In TS `in` wins.
- **SC-g** What can pass is tried again: once a minute, or at the next time if it is repeated, five times in a row at most.
- **SC-h** The feed does not say where something is scheduled, as it is read by people who may not know that place.
- **SC-i** After the server was off, what was due is posted once, not once for each time that was missed, as in TS.
- **SC-j** What is said on a closed task does not open it again. Runs that look after a watched task cannot schedule.

**Not here.** Schemas (`blocks` is refused), making many tasks at once, managed pools.

**Checks.** Tests in `routes_schedules.rs`.
