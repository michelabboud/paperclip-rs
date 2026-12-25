# P61 · Posting later

Status: landed 2026-12-25 (2d7c828). Written 2026-12-25. Mode: production. Ninth part of what programs from outside need. TS: `createSchedule`, `listSchedules`,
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
  What a run on a private task files is private because of that task, so such a run can schedule only on tasks, not in channels.
  A task that is made private later does not make private what was scheduled while it was open.
- **SC-b** Who schedules needs the right to post there as well as `schedules.create`. In TS the second is enough.
- **SC-c** A channel is made when something is first posted there, not when that is scheduled.
- **SC-d** Agents without trust cannot schedule. Agents cancel only their own; people cancel all that they can see, as in TS.
- **SC-e** Everybody sees their own schedules, also when they cannot read the task any more, so that they can end them.
- **SC-f** `every` is one minute at least, and an author can have 100 that wait. `in` and `at` together are refused. In TS `in` wins.
- **SC-g** What can pass is tried again after 1, 4, 16 and 64 minutes, but not after `until`, and ends then. The key by which something is posted once cannot be named in a
  request.
- **SC-h** The feed does not say where something is scheduled, as it is read by people who may not know that place.
- **SC-i** After the server was off, what was due is posted once, not once for each time that was missed, as in TS.
- **SC-j** What is said on a closed task does not open it again. Runs that look after a watched task cannot schedule.
- **SC-k** What is said later wakes the agent of the task also if that agent scheduled it, as in TS, so that it can remind itself. It ends no
  question that is open.
- **SC-l** Stricter than TS: times are RFC 3339 and at most ten years ahead, `until` is not before the first time, a message has at most 20,000
  characters, and what has ended cannot be cancelled (409). What is posted at the moment of cancelling still appears.
- **SC-m** Events do not name the schedule (`scheduleId` in TS). A channel whose default project the author cannot read ends the schedule.

**Not here.** Data with schemas (P62), making many tasks at once, managed pools.

**Checks.** Tests in `routes_schedules.rs`.
