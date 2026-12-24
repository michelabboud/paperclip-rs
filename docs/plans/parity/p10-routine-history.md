# P10 Routine history and trigger edits

Status: S1 to S4 landed 2026-12-24 after an accepted deep review; S5a in review.
Written 2026-12-24. Dev mode as the project; webhook
secrets put S2 and S3 on the security floor (deep review per slice).
Owner: the coordinating Claude session, on `lane/p10-routine-history`.
TS original: `services/routines.ts`, `services/routine-revision-writes.ts`
and `routes/routines.ts:268`, `:564`, `:653-783`.

## Threat sketch

- A webhook secret reaches someone who may not manage the routine, or the
  feed or a log. It is shown once, in the answer to whoever made it.
- Rotating or deleting a trigger breaks or removes a company secret that
  other things use (this port lets a trigger name an existing secret).
- A restore puts a routine back into a project or under a task its caller
  may not open, or hands it to an agent the caller may not assign.
- A restore brings a webhook back with weaker signing than it has now.
- History tells about private projects and tasks.

## What is there

Table `routine_revisions` (0064) and its readers: notes, and the person a
run works for. Nothing in the product writes it. `PATCH /routines/:id`
changes only status and folder.

## Slices

1. **S1 Recording.** One store function writes a revision (snapshot
   version 1, as in TS) in the transaction of the change: creating a
   routine, changing its status, adding a trigger, turning one off.
   Nothing is written when the snapshot did not change; a folder is not
   part of it. `latest_revision_id` and `created_by_run_id` columns (one
   migration). `GET /routines/:id/revisions`, newest first, with TS's
   limit. Existing routines get their first revision at their next change.
2. **S2 Trigger edits.** `PATCH` and `DELETE /routine-triggers/:id`,
   `POST .../rotate-secret`, each in one transaction with its revision.
3. **S3 Restore.** `POST /routines/:id/revisions/:revisionId/restore`,
   with triggers rebuilt and new secrets for webhooks that were deleted.
4. **S4 Routine fields.** The other fields of `PATCH /routines/:id`
   (title, description, assignee, project, goal, parent, priority,
   schedule, responsible person, `baseRevisionId`), since a history of
   status changes alone is of little use. Creating one takes them too,
   and a run's task gets the description and the parent. An agent may act
   for the person a routine is for. Not in the wave split; noted here as
   found while planning. Security floor: deep review.
5. **S5 Firing rules.** What a routine is set to do when it fires; until
   each part is there, a setting other than the one in force is refused.
   - **S5a Dispatch.** The run, its task and its wake-up in one
     transaction, which checks again that the trigger and routine are on.
     Variables: kept in step with the title and description, asked for,
     filled in. Concurrency: join, skip or enqueue while the last task is
     open. Security floor (outside text reaches the agent): deep review.
   - **S5b Time.** Schedules in their own time zone, also across a clock
     change; runs missed while down, up to 25; none while the company is
     paused. Time zone data comes from `jiff`
     (`docs/reports/2026-12-24-dependency-vetting-jiff.md`). Waiting for a
     paused project comes with budget enforcement, which is what pauses one
     (see `BACKLOG.md`).
   - **S5c Gates and testing.** Only when something happened outside the
     routine; a webhook's test mode. Security floor: deep review.
   - **S5d Environment.** Environment variables of a routine with their
     secret bindings (E8), used by its runs. Security floor: deep review.

## Decisions

- E1 A secret made for a trigger is kept, encrypted, on the trigger
  itself. TS files it with the company's secrets; here those can be named
  by other things and read back. A trigger that names a company secret
  uses that one, and rotating gives it one of its own.
- E2 Restoring needs read access to the project and parent task in the
  revision (404 as if missing). History names either only to its readers,
  like every other routine answer.
- E3 Permissions as in TS: managing needs the board or the routine's own
  agent; changing who runs it, when, or whether it runs needs
  `tasks:assign` for people. TS also lets an agent act for the person
  responsible for a routine; that comes with S4.
- E4 Signing mode `none` stays refused here, also in a restore.
- E5 A webhook being tested (`setupPending: true`) answers
  `test_received` and starts nothing, as in TS, also when the same delivery
  comes again later. Asking to test a schedule is refused also when it is
  made; TS ignores it there.
- E6 Deleting a trigger and rotating its secret need `tasks:assign` for
  people, as changing it does. TS asks for less there.
- E7 A webhook made without naming a secret gets its own, as in TS; the
  answer shows it once.
- E8 A restore brings a routine's environment variables back, with their
  secret bindings, as in TS. It counts as changing them (E36).
- E9 A project or parent task that is hidden from the caller is shown to
  them as empty. Sending the empty value back does not take the routine
  out of it, and a restore leaves it there too. Naming another place the
  caller can open does move it, as in TS.
- E11 A trigger's change refuses fields of another kind of trigger; null
  for `enabled`, `signingMode` or `replayWindowSec` leaves them. TS
  ignores the first and clears the last two.
- E12 A webhook of a paused or archived routine answers 409, as in TS.
- E13 A run started by hand works for whoever starts it, and its task is
  theirs, as in TS; for the routine's person when the starter cannot open
  the project or parent task. TS does not look at that.
- E14 Whoever may assign tasks may name any member as the person a routine
  is for, as in TS, and its scheduled runs then work for that member.
- E15 An agent acts for a person only in a run that person directed: on a
  task they made, or woken by their message. As in TS, except that these
  do not count: a task only named in the run's context, a run an agent
  asked for, and a mention or a comment that reopens a task.
- E16 Smaller differences: a routine in a company without owners has no
  responsible person; without a public address `webhookUrl` is only the
  path; a trigger answer does not name its secret or its editors.
- E10 A routine made without an agent starts paused, as in TS.
- E17 A firing is one transaction. When it fails, nothing of it stays but a
  failed run that says why; one that is refused (turned off, a missing
  variable, a replay) saves no run.
- E18 What an agent starts from a private task stays under that task; where
  the routine works in another place, or in a private project the task is
  not in, it is refused. TS looks at the project
  and parent only.
- E19 Giving one run to another agent needs what changing the routine's
  agent does, also for the routine's own agent. TS does not ask.
- E20 What was sent with a run, how its task goes, and which task a trigger
  made are shown only to readers of that task. A payload over 64 KiB is
  only said to be there (`triggerPayloadOmitted`).
- E21 Each task of a routine has a mark of its own, so that an older one
  somebody answers can be worked on beside the new one. In TS it waits. The
  tree lock already keeps two firings from making the same task twice.
- E22 A run for one execution workspace is refused, as nothing here would
  follow it. Tasks an agent's routine makes keep their depth under the
  parent; TS flattens them. Both wait for execution workspaces.
- E23 A run is brought in line with its task on the next scheduler tick,
  not at once.
- E24 A routine has at most 100 variables, and a title or description at
  most 1 MiB once they are filled in. TS has no limits.
- E25 Under a parent task, scheduled work belongs to the parent's person
  first, as other tasks here do; in TS to the routine's. What an agent
  starts in the open belongs to the routine's person.
- E26 Work under a paused task is made, counts as open, and starts when the
  pause is lifted, as in TS. Nothing is made for an agent that has gone.
- E27 A schedule is read on the clock of its zone, as in TS: a time that a
  clock change skips does not fire that day, one that it repeats fires
  twice. An unknown zone is refused; a trigger saved with one earlier is
  turned off when it comes due, with a revision that says so. The first
  firing of a trigger saved before this step still comes at the time in
  UTC.
- E28 A revision whose schedule cannot fire, such as one in an unknown zone,
  is restored with that schedule off.
- E29 A delivery that fails its check is noted on the trigger only. TS also
  files each in the activity feed, which lets anyone who knows the address
  fill it.
- E30 Making, changing and deleting tasks, comments, goals, projects and
  agents, taking and giving back a task, and approvals and what becomes of
  them is filed in the activity feed, as in TS; until now this port filed none of
  it, and a routine that waits for activity saw nothing. Different from TS,
  titles and texts are only said to have changed. An entry that cannot be
  written is logged, and the change stands. Whatever shows entries asks
  first who may read them, also a person's page and the timeline.
- E31 What an agent files from a run carries that run, so that a routine is
  not woken by its own work. An agent that calls with a plain key names no
  run, and counts as news.
- E32 That another routine found nothing to do is not news. In TS it is, and
  two routines that wait can keep each other going.
- E33 A schedule without a next time is turned off also while its routine is
  paused, and one of more than 200 characters is refused. One saved before
  that is turned off when it comes due.
- E34 Older zone names that the system leaves out are read from the copy
  built in. `Etc/Unknown` and `Factory` are no places, and refused.
- E35 Notes of test deliveries are kept as long as their trigger, as in TS.
- E36 Only people change a routine's environment, with `tasks:assign`, and
  whoever adds a company secret must be allowed to read its value. TS lets
  agents change it too. It goes over what the agent has, as in TS.
- E37 A plain value that looks like a secret is refused, as everyone who
  sees the routine sees it; TS does that in strict mode only. Names that
  only the server sets, and those that change how a shell starts, are
  refused, and left out of a run. Numbers up to nine digits, `true` and
  `false` are never taken for secrets. At most 100 names, 32 KiB each.
- E38 A person's own secrets are used only in runs that work for the
  person the routine works for, and that a schedule or that person started;
  never for a webhook, a start by someone else or by an agent, nor by the
  nameless operator of a local installation. Later runs on the task get them
  too, until its words or agent change, or anybody but that person and the
  task's agent working for them has commented, asked, answered or decided
  something on it: from then on, runs fail. What that agent
  wrote with a plain key, outside a run, counts as somebody else's. Whom it
  worked for is not recorded for approvals, and there it counts as theirs.
  While a routine names any, only that person changes its
  words, variables, agent, place or environment; others may take the
  secrets out, or make the routine work for themselves, and it then uses
  theirs. What else an agent reads, such as documents,
  and what is said while it already runs, is not looked at.
  Only the latest version can be named, and one that its owner turned off
  is not used. TS has only this last rule.
- E39 A run has the environment of the revision that fired it. A company
  secret has to be bound to the routine still, and be there; otherwise the
  run fails and says which name is the trouble. For one that is deleted
  since, it has what the routine has under that name now, or nothing, as in
  TS. Each use, and each refusal, is noted with the secret.
- E40 Static leases (`class_3_static_lease`) are refused here; no list of
  approved ones exists in this port.

## Evidence

Store and route tests for every arm above, each with its refusal, and an
attack test per line of the threat sketch. CI runs them; new test files
get their own line in `ci.yml`.
