# W4-28 Summaries of projects and workspaces

Status: next, written 2026-12-25. Four operations below `/companies/:companyId/summary-slots/:scopeKind/:slotKey`:
`GET`, `GET revisions` (both W4-10, whose brief stays the contract for what they answer), `POST generate`, `PUT`. TS:
`routes/summary-slots.ts`, `services/summary-slots.ts`. Follows W4-19.

What it is: the header of a project, a workspace or the overview of all workspaces shows a short text on how things
stand and what to do next. A person asks for it. The Summarizer, a built-in agent, gets a hidden task with the open
tasks of that place in it, writes the text, and saves it as a new version. All of it is off until an administrator turns
on `enableSummaries`.

## Threat sketch

- A summary tells people of tasks they may not read. It is shown only to those who may read every private task that its
  writer could read when it was written. The task for the Summarizer itself lists only what everybody who can read that
  task may read.
- Another agent, or an earlier run, writes the text that everybody sees. Only the Summarizer may, for the task that the
  place waits for, from the run that works on it.
- What to write to is read from the text of the task, which people can edit. The server keeps it itself instead.
- Asking many times costs money. While one is being written, the same answer comes back.

## Steps

1. **Read.** Table `summary_slots`, the place and who may see it, `GET` and `GET revisions`.
2. **Write.** `generate` with the task and its wake-up, `PUT` with the checks above. Deep review.

## Decisions

- **S-1. A version keeps which private tasks its writer could read.** Whoever may not read all of them sees no text.
  TS shows every summary to the whole company.
- **S-2. A place and its task are tied in the database.** TS reads the tie from a JSON block in the description of the
  task. The block stays, as the skill of the agent uses it, but nothing is decided by it.
- **S-3. A summary whose task ended without one is shown as failed.** In TS it stays "generating" until somebody asks
  again.
