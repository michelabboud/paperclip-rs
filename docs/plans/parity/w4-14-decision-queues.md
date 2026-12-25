# W4-14, W4-15 Decision queues, urgency and the shelf

Status: landed 2026-12-25 (f2d36cf), reviewed. Twelve operations below `/companies/:companyId`: `GET decision-queue-seed-rules`,
`GET|POST decision-queues`, `PATCH decision-queues/:key`, `GET|POST decision-queues/:key/items`,
`DELETE decision-queues/:key/items/:sourceKind/:sourceId`, `GET|PUT decision-triage/:sourceKind/:sourceId`,
`PATCH decision-retention/:sourceKind/:sourceId`, `POST .../archive`, `POST .../revive`. TS: `routes/decision-queues.ts`,
`services/decision-queues.ts`, `services/decision-retention.ts`. Follows W4-36.

What it is: eleven kinds of things can wait for a person, such as approvals, decisions, questions, reviews and failed
runs. They can be sorted into queues, given a time by which to decide, put off, kept in sight, or laid aside.

## Threat sketch

- Who: a member, a viewer or an agent of the company; somebody from another one.
- What they want: to learn that a private task, an approval or a run exists, or to hide something from its owner.
- Way in: naming a source by its id; the number of things in a queue; taking things out of one.
- Answer: a source one may not read is as absent as one that is not there (404), in lists and counts too. Viewers change
  nothing. Agents with low trust use none of it.

## Slices

1. **D-A, the twelve operations** (migration 0139). Built.
2. **D-B, what happens by itself**: queues that fill themselves, laying aside after 90 days without activity, and telling
   the agent that asked. It needs the rules for what waits for a person now, which are those of the feed, so it is built
   with W4-17 and shares them.

## Decisions

- **Q-1** One SQL condition says who may read a source, for single ones, lists and counts. It uses the read conditions
  of tasks, runs, approvals and decisions that exist, so a source is never easier to read than what it stands for.
- **Q-2** What belongs to no task is for people: join requests, budget alerts, approvals without a task. An agent sees
  its own failed runs without a task and the errors of agents, as in TS.
- **Q-3** Setting something aside is allowed for a source that waits, or that was set aside or kept before. Reviews and
  blocked tasks go by their status here; whether they need a person right now is asked by the feed (D-B).
- **Q-8** The log names what waits as `kind:id`, and shows the entry only to who may read that source. Entries about
  join requests are for administrators there.
- **Q-4** A change and its entry in the activity log are saved together. TS writes the entry afterwards.
- **Q-5** Adding a queue whose key exists returns that queue unchanged with 200, as in TS.
- **Q-6** People can take out an entry whose source is gone. Agents get 404 for it, as they could find out in this way
  what they may not read.
- **Q-7** The agent that asked is remembered on the row of the shelf until it was told, not in a table of its own
  (`decision_archive_notification_outbox` in TS).
