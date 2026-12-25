# W4-26 Agreeing with an agent how a responsibility is measured

Status: landed 2026-12-25 (b137055), written 2026-12-25. Follows W4-22, W4-27 and W4-35. TS: `routes/responsibility-bars.ts`,
`services/responsibility-bars.ts`, `services/responsibility-bar-guidance.ts`, and `createBarProposal` and
`resolveBarProposal` of `services/issue-thread-interactions.ts`.

`GET` and `POST /responsibilities/:id/bar-conversation`, `POST /issues/:id/bar-proposals`,
`POST /issues/:id/bar-proposals/:interactionId/accept` and `/decline`.

What it is: the bar of a responsibility is a sentence that says what is good, and what is measured. A person opens a
conversation about it. The agent asks a little, then proposes a bar on a card, with up to two metrics beside it. The
person accepts it, without the metrics they do not want, or says it is not right.

## Threat sketch

- Who: another member, an administrator, another agent, the agent of the conversation itself.
- What they want: to read how somebody measures their work, to change it, or to have a bar accepted that says something
  else than the card.
- Way in: the five routes, the task, the prompt of a run, the body of a proposal.
- Answer: the task is only for its person and its agent (`personal_to`). Only the owner begins, accepts and declines.
  Only the agent of the conversation proposes, and not without standard trust. The words on the card are made by the
  server from the same values that are applied, never sent by the agent. The card is settled in the transaction that
  changes the responsibility.

The deep review of 98775c0 accepted it. Its two findings to fix, the missing entries in the API catalog and a usual agent
that could not hold the conversation, are fixed.

## Decisions

- **B-a** The parts of a card that the conversation about a dashboard has too (put it there in place of the one that
  waits, find it, settle it) are shared with it.
- **B-b** The bar is changed by the same code as an edit by hand, so the history of its readings is kept in one way.
- **B-c** A reading stays only when the kind, the name but for its case, and the unit are the same, as in TS.
- **B-d** As in TS, a proposal is applied as the card shows it, also when somebody changed the bar since. A
  responsibility that was let go or dismissed takes none.
- **B-e** Unlike TS, an agent without standard trust cannot hold the conversation, as it may not see responsibilities.
  Nor is it the usual agent; the next one with standard trust is.
- **B-f** Unlike TS, how the reading was counted is kept with it as its note.
- **B-h** As in TS, an accepted reading has the time of the acceptance, also when a newer one was recorded since.
- **B-g** What a person answered on question cards is added to what the agent is told, as for a dashboard.

Tests: `routes_bar_talks.rs`, `responsibility_bars.rs`.
