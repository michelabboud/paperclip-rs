# W4-28 Summaries of projects and workspaces

Status: built on `lane/w4-28-summaries`, waiting for tests and review, written 2026-12-25. Four operations below `/companies/:companyId/summary-slots/:scopeKind/:slotKey`:
`GET`, `GET revisions` (both W4-10, whose brief stays the contract for what they answer), `POST generate`, `PUT`. TS:
`routes/summary-slots.ts`, `services/summary-slots.ts`. Follows W4-19.

What it is: the header of a project, a workspace or the overview of all workspaces shows a short text on how things
stand and what to do next. A person asks for it. The Summarizer, a built-in agent, gets a hidden task with the open
tasks of that place in it, writes the text, and saves it as a new version. All of it is off until an administrator turns
on `enableSummaries`.

## Threat sketch

- A summary tells people of tasks they may not read. It is shown only to those who may read every private task of that
  place that its writer could read when it was written, and every task that its writer was told about. The task for the Summarizer itself lists only what everybody who can read that
  task may read.
- Another agent, or an earlier run, writes the text that everybody sees. Only the Summarizer may, for the task that the
  place waits for, from the run that works on it.
- What to write to is read from the text of the task, which people can edit. The server keeps it itself instead.
- Asking many times costs money. While one is being written, the same answer comes back.

## Steps

1. **Read.** Table `summary_slots`, the place and who may see it, `GET` and `GET revisions`.
2. **Write.** `generate` with the task and its wake-up, `PUT` with the checks above. Deep review.

## Decisions

- **S-1. A version keeps which private tasks of its place its writer could read, and which it was told about.** Whoever
  may not read all of them sees no text. TS shows every summary to the whole company. Tasks elsewhere do not count: the
  Summarizer has to be a member of a private project to sum it up, and would then hide every other summary from all who
  are not. What an agent may put into an ordinary comment is judged the same way, by the task that it works on.
- **S-2. A place and its task are tied in the database.** TS reads the tie from a JSON block in the description of the
  task. The block stays, as the skill of the agent uses it, but nothing is decided by it.
- **S-3. A summary whose task ended without one is shown as failed.** In TS it stays "generating" until somebody asks
  again.
- **S-4. The Summarizer needs access itself, together with whoever asks.** Else the answer is 422, before anything costs
  money. TS has no private projects here.
- **S-5. The task is not tied to the workspace that it is about.** The Summarizer only reads, and a tie would count as
  work in that workspace, which keeps it from being closed. TS ties it.
- **S-6. The kind and the slot may be in the body of `PUT` too**, when they say the same as the address. The task tells
  the Summarizer to send them, and TS would then refuse it.
