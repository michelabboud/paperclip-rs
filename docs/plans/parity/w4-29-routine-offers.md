# W4-29 Making a routine of a finished task

Status: landed 2026-12-25 (462ea01), written 2026-12-25. Follows W4-22 and W4-26. TS: `routes/routine-suggestions.ts`,
`services/routine-suggestions.ts`, and `routine-suggestions.ts` and
`responsibility-automation.ts` of the shared package.

`POST /issues/:id/routine-suggestions`, `.../:interactionId/accept`, `.../:interactionId/decline`, and
`POST /issues/:id/repeat-as-routine`. All of them need the experimental responsibilities.

What it is: an agent that finishes work which will come back offers, once, to repeat it. The person who reads the
finished task accepts, which makes a routine with a schedule, or says no. A person may also make a routine of a task
unasked.

## Threat sketch

- Who: an agent that wants to run more often than it should, a member who may not give work to agents, somebody who
  cannot read the task.
- What they want: a routine that nobody agreed to, or the words of a private task in a routine that everybody reads.
- Way in: the four routes and the body of an offer.
- Answer: only the agent of the task offers, and only a person who may assign tasks accepts. The schedule and the words
  for it are made by the server from the same cadence. Private tasks, tasks of one person and tasks in a private
  project are refused when it is offered and again when it is accepted. Text with places to fill in is refused.

## Decisions

- **O-a** Unlike TS, the routine, its schedule, its place under responsibilities and the answer on the card are one
  transaction. TS claims the card, makes the routine and repairs what a stopped server left half done. Here there is no
  half, so there is nothing to repair, and two people who accept at once get one routine.
- **O-b** The offer is kept from the reader until the task is done, and waits on after that, as in TS.
- **O-c** One offer in the life of a task, whatever came of it. A person may still make a routine of it by hand.
- **O-d** A task has one routine at a time. An archived one does not count.
- **O-e** Making a routine by hand accepts an offer that waits on the finished task, and uses its instructions, as they
  were written for each run.
- **O-f** The new routine goes under those responsibilities of the person that the task or its project is under.
- **O-g** Tasks of routines, onboarding, and of the conversations about a dashboard, a bar, an automation or a status are
  refused, also when a task above is one.
- **O-h** A task counts as private when not everybody in the company can read it, for whatever reason. TS looks at the task
  and its project only.
- **O-i** The codes of refusals are those of TS, some words and the order of the checks are not. Entries of the activity
  log say what happened to a card, not by which rules it could be answered.

Tests: `routes_routine_offers.rs`.
