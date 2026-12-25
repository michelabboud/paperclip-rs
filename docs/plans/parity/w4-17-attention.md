# W4-17, W4-13, W4-18 What waits for a person

Status: the feed, its summary and its tasks landed 2026-12-25 (f2d36cf), reviewed; the rest is in test. Seven operations below `/companies/:companyId/attention`: `GET` the feed, `GET summary`,
`GET tasks`, `GET history`, `POST :sourceKind/:sourceId/{claim,close,transfer}`. TS: `routes/attention.ts`,
`services/attention*.ts`, `services/decision-history.ts`. Follows W4-14, and contains its slice D-B.

What it is: one list of all that waits for a person: approvals, questions, decisions, reviews, blocked work, failed
runs, budgets, agents in error, people who want to join. Each card says for whom it is and why, whether it is old, and
what can be done.

## Threat sketch

- Who: a member or viewer of the company; an agent; somebody from another company.
- What they want: to read titles and texts of private tasks, what somebody else was asked by name, who wants to join.
- Way in: the feed, its numbers, its tasks, the texts beside a card, the number of tasks that a blocked one holds up.
- Second way in: take, close or give away a card one may not see, or give it to somebody who may not read the task,
  so that they learn of it. Answer: the task or the source is read as the person first (404), and again for who gets
  the card; the change itself holds only if the card is still for whom it was.
- Answer to the first: every source is read with the read condition of its task, run, approval or decision. What one person was
  asked by name is shown to nobody else. Those who want to join are shown to who may admit them. The feed is for
  people, not for agents.

## Slices

1. **A-1, the feed, its numbers and tasks** (`services/attention*.rs`, `routes_attention.rs`), queues that fill
   themselves, and laying aside after 90 days. Built.
2. **A-2, claim, close and transfer** (`routes_attention_actions.rs`), and what others did with a card that was for me
   (`services/attention_receipts.rs`). Built.
3. **A-3, what was decided before** (`history`; `services/decision_history.rs`, `paperclip-db/src/decision_history.rs`).
   Built.

## Decisions

- **A-a** Reading the feed saves no row for each card. A card has version 0 until somebody keeps it or lays it aside.
  TS writes a row for all of them on every reading.
- **A-b** What is laid aside by itself is what the feed shows, read by the server itself. TS keeps the same rules a
  second time, in SQL.
- **A-c** Something that was taken back stays for another 90 days. In TS the next pass lays it aside again.
- **A-d** Those who want to join are shown only to who may admit them. TS shows them, with their addresses, to all.
- **A-e** The number of tasks that a blocked one holds up counts those that the viewer may read. TS counts all.
- **A-o** The card of a task does not name a project that its reader may not read, and an alert about the budget of
  such a project is not shown. TS shows both.
- **A-p** What was asked of somebody by name is not laid aside by itself.
- **A-f** This port does not start failed runs again by itself, so the last run of an agent on a task is shown when it
  failed. TS waits until its attempts are used up.
- **A-g** Not there yet, as what they read is not ported: decision owners of companies and projects and the owner of
  the budget (steps 5 of TS), named owners of a blocked task (`unblockDescriptor`), stages of a review
  (`executionState`), and waits for the limits of a provider as cards.
- **A-h** The agent that asked is remembered on the row of the shelf until it was woken. TS has a table for that.
- **A-i** Titles are not written into the activity log with what others did. They are read again from the source, for
  who may read it then. TS keeps them in the log.
- **A-j** Who the card was for is told, also when it had waited so long that it was shown to the company. What the
  request itself says about being taken back is the only entry with that word; TS writes it a second time.
- **A-k** Closing the card of an approval or a decision is logged with it and not with its first task, so that the
  reason is seen only by who may read all of its tasks. TS logs it with the task.
- **A-l** Giving a card to somebody asks for membership and a role that may work, as well as for access to the task.
  "Whoever sent it for review may not decide" is not asked here, as answering does not ask it either yet. As in TS,
  whoever works on a task may give a question without a name to somebody, also to themselves; the person of the task
  hears of it.
- **A-m** No word yet about budget cards (they have no owner yet) and about tools that were allowed.
- **A-n** Who a settled card was for is looked up under the source, where the entry about the answer is filed, and not
  over the whole log. Budget approvals are no part of anybody's own history yet unless they decided on them.
