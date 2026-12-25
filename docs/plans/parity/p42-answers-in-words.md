# P42 · Answers in words

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. TS: `services/confirmation-comment-resolution.ts`.

**Goal.** An agent asks whether it may go on, and the person writes "yes, do it" below instead of pressing the button. The agent records that
as the answer, so the question does not stay open.

**Threat sketch.**
- An agent makes up a yes. It has to name a comment, which a person wrote after the question, and which is the last a person wrote. The feed
  and the answer name it. What the words mean the server cannot check; so what needs an approval of its own is never answered this way.
- Somebody else says yes. The comment must be of the person whose talk it is and whom the run works for, or whom the question was asked.
- An agent answers what only people may answer. Only what this agent itself asked for people to answer, and not when the company wants them
  to answer it themselves.
- "No, wait" arrives at the same time. What the answer was judged by is read again in the transaction that saves it.

**`POST /issues/:id/interactions/:interactionId/resolve-from-comment`** takes `commentId`, `decision` (`accept`, `reject`),
`selectedOptionIds` and `reason`; for confirmations with and without options. Only the run that works on the task now can call it. It gives
`{ interaction, deduplicated }`; the same again changes nothing. No agent is woken, as the one that asked is at work.

**`supersedeOnUserComment`** of a question was saved and did nothing. Now a comment of a person ends such a question that was asked before
(`superseded_by_comment`), before the agent is woken. The questions of an agent in a talk stay, and what waits for a tool.

**Decisions.**
- **AW-a** The number of a conversation's session is not known of a run here. The run, the question and the answer have to be from after
  the conversation began anew.
- **AW-b** No review of quality is bound to a question here yet (`qualityReview`). One that has it and that only people may answer is
  refused. Any other the agent may answer itself, so it may as well pass on what a person said.

**Checks.** Tests in `routes_mcp4.rs`: a yes, whose words count, what stays on the card, options, a newer comment while it is saved. In
`routes_issues.rs`: which questions a comment ends.
