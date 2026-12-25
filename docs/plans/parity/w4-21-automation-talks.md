# W4-21, part 3: talking about automating a task

Status: landed 2026-12-25 (462ea01), written 2026-12-25. Follows [part 2](w4-21-automation.md), W4-26 and W4-29. TS:
`services/responsibility-automation-conversations.ts`, `services/automation-conversation-guidance.ts`,
`routes/responsibility-automation.ts`.

`GET` and `POST /issues/:id/automation-conversation`, `POST /issues/:id/automation-proposals`, and
`POST /issues/:id/automation-proposals/:interactionId/accept` and `/decline`.

What it is: a person does a task by hand and talks with an agent about it. The agent proposes one routine on a card: on a
schedule, when another system calls, or as a check at each of its wake-ups. The person accepts with one tap, and the
routine is there, under the responsibilities that the task is under.

## Threat sketch

- Who: another member, an agent of the company, an agent that was told what to do by a task that it read.
- What they want: what somebody says in their conversation, a routine that nobody agreed to, the secret of a webhook, or
  the words of a private task shown to the whole company.
- Way in: the ids of the conversation and the card, the proposal, a task that is made private after the conversation began.
- Answer: only its person and its agent read the conversation. Only the agent proposes, with standard trust, and nothing is
  made by it. Only the person accepts, with the right to assign tasks. A private task is refused at each step and the
  agent is not told of it again. Its title stays in the conversation, which only the two read. The secret is in one answer, which may not be cached; only its encrypted form is kept.

## Decisions

- **C-a** The routine, what starts it, its place and the answer on the card are written in one transaction. TS writes them
  one after the other, and can take over an answer that was interrupted. That is not needed here.
- **C-b** The agent that is proposed for a conversation has standard trust, as for bars (B-e of W4-26). The overview of
  part 2 names the same one.
- **C-c** Unlike TS, `{{placeholders}}` are refused in the words for the caller and the check too, as these become part of
  the instructions.
- **C-d** Unlike TS, the agent is told only of the responsibilities of the person that it talks with, not of those of
  others that the task is under.
- **C-e** What fails after the routine is made is logged, and the answer goes out, as a secret is shown only there.
- **C-f** An offer to repeat the task (W4-29) that waits stays as it is, as in TS. It cannot be accepted any more.
- **C-h** Unlike TS, that a conversation began is in the activity of the conversation, not of the task, where everybody
  who reads the task would see who talks with which agent.
- **C-g** Telemetry is not sent, as elsewhere in the port.

Tests: `routes_automation_talks.rs`, `automation_guidance.rs`.
