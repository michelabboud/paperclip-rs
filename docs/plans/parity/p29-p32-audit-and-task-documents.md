# P29 and P32: the audit of actions, and the documents of many tasks

Status: landed 2026-12-25 (1c906ab), written 2026-12-25. Mode: production.

## What it does

- `GET /api/companies/{id}/audit/agent-actions`: what agents did, for who has the right `audit:view_agent_actions`. With
  `actorScope=all` everybody sees what happened, but without that right not who did it for whom, and without filters.
- `GET /api/companies/{id}/audit/agent-actions.csv`: the same as a file of at most 10,000 rows. The export is logged.
- `GET /api/companies/{id}/issue-documents`: the document of one key on up to 200 tasks.

No table. TS: `routes/activity.ts`, `services/agent-action-audit.ts`, `services/case-activity-source.ts`,
`routes/issue-document-batch.ts`.

## Threat sketch

- Data: titles of private tasks, what was written on them, on whose behalf an agent works; an export leaves the system.
- Entries, runs and persons that the reader may not see are left out before filters and pages, so that nobody finds
  them by asking.
- Text of a user in a file never begins as a formula.
- A task that cannot be read is missing from the answer without a word.
- Texts of authors without trust are withheld from agents, as on the page of a task.
- 8 MiB, 200 tasks, 2 reads at once for one caller and 8 for all.

## Deviations

- **Q-a** The original shows entries on private tasks, with title, excerpt and details, to everybody with the right,
  which each operator has. Here the audit follows the rule of the activity feed.
- **Q-b** The details of an entry are left out when they name, under whatever key, a task, case, project, run,
  approval or stop of a tree that the reader may not see.
- **Q-c** An agent gets no excerpts of comments.
- **Q-d** The feed and the audit now also judge entries about comments, documents of tasks, routines and their runs.
  An entry about a routine that is gone is not shown.
- **Q-e** An empty filter is an error (the original takes some as none).
- **Q-g** Members with read-only access see neither the audit nor the feed.
- **Q-f** That a run read the documents of its child tasks is not recorded, as nothing here uses it.

Tests: `routes_action_audit.rs`, `routes_task_documents.rs`.
