# P94 · Handing cases over

Status: landed 2026-12-26 (729c5a5). Written 2026-12-26. Mode: production. **Lane** `lane/p94-handing-cases-over`, from P93 · **Next** the addresses that are still missing (recovery actions, queued comments)

**What it is.** The skill that comes with Paperclip tells agents to begin a case with a task, to give it to the next agent with instructions, and to close it. Those addresses answer 404 here. TS: `routes/case-handoffs.ts`, `services/case-handoffs.ts`,
`case-handoff-delivery.ts`, `case-handoff-authority.ts`, `case-workflows.ts`, `heartbeat/case-handoff-lifecycle.ts`. Only with `enableCases`, as all of cases.

**Addresses.** `POST /companies/:id/case-handoffs` (202, or 200 for the same request again), `GET /cases/:id/handoffs`, `POST /cases/:id/handoffs/:id/retry` and `/cancel`. A case also shows its main task, workflow, phase and open handoff, a task its `statusVersion`.

**How.**
1. *Schema (0181).* `cases` gets `work_issue_id`, `phase`, `workflow_id`, `handoff_version`. `issues.status_version` counts each change of status or assignee, by a trigger as in TS, so that no writer can forget it. `case_handoffs` is the record and the outbox.
   More than one case without a key can have the same type, as in TS.
2. *To an agent.* In one step: make the case and its main task where they are missing (with the workflow and first documents), or take the one that is named; write the instructions as a comment; save the handoff. When no run works on the task it is given over at once,
   else it waits (`awaiting_release`) until that run is over and its folder is free.
3. *Delivering.* Every few seconds, and at once after a request, open handoffs are looked at: given over when their run is over (all is checked anew then), then the new agent is woken. A lease keeps two servers apart; after failures it waits 5 to 60 seconds. What was overtaken by a newer decision is cancelled.
4. *The run that handed over* must end its turn. No request of it that changes something is answered any more (409), but for its costs and what it says about its work. If it does not end by itself it is stopped after a while.
5. *Done.* A handoff to `done` waits (`awaiting_completion`) until the main task is done in the usual way, then the case is done with it.
6. *Newer decisions.* Whoever changes the assignee, cancels or blocks the task meanwhile cancels the open handoff. Agents close or reopen a case with a main task only through these.

**Threats.**
- Somebody gives a task to an agent, or reads a case, without the right to. The same rules as for giving tasks, reading cases and projects, checked when asked and again when it is given over.
- Private content gets into a task that more people read. The main task has to be at least as private as all that the case came from.
- A run writes on after it handed over, or two agents work at once. See 2 and 4.
- Text of an agent without trust becomes work of others. Refused, as in TS.
- The same request twice makes two tasks. One key per actor; the same key with other content is refused.

**Decisions.**
- **CH-a** What they came with (key, sign-in, run) is kept with the handoff, as for scheduled posts, and has to be good still when the task is given over later. If not, the handoff waits and says why, until it is or somebody calls it off.
- **CH-c** (as TS) `POST /companies/:id/cases` without a key goes on updating the oldest case of that type without a key, also when more are there now.
- **CH-b** (as TS) The main task of a case cannot be deleted. Who may read the case is asked of that task too, so that nobody could any more. It can be cancelled.
- **CH-d** While a task is on its way to another agent no run begins on it, whoever asks for that, also while cases are off. Calling the handoff off ends that, and so does a newer decision on the task.
- **CH-e** Agents can hand a task on until it had 30 runs without a person, as for other ways to wake each other. TS has no such limit.

**Checks.** `routes_case_handoffs.rs`, `paperclip-db/src/case_handoffs.rs`.
