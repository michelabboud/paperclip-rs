# P05 and P06: counts in the sidebar, and the runs that work now

Status: landed 2026-12-25 (5034e0c). Mode: production.

## What it does

- `GET /api/companies/{id}/sidebar-badges`: approvals that wait, runs for the reader that failed and are the last of
  their agent, people who ask to join, and tasks with something unread; less what the reader put away.
- `GET /api/companies/{id}/live-runs` (`minCount`, `limit`, `distinctTasks`), `GET /api/issues/{ref}/live-runs`,
  `…/active-run`, `…/execution`; the chat of a task shows the same.
- `GET /api/agents/me/inbox/mine`: what an agent may read of the inbox of a person.

No table. TS: `routes/sidebar-badges.ts`, `services/sidebar-badges.ts`, `company-live-runs.ts`,
`issue-run-presence.ts`, `execution-projection.ts`, `modules/active-run-watchdog`, `routes/agents.ts`.

## Threat sketch

- Data: titles of private tasks, on whose behalf an agent works, what a run cost.
- A member who may not read a task sees of its run only who ran, when, how it ended and the cost.
- A task that the caller may not read answers as a missing one, on all three pages.
- An agent without standard trust gets no runs of the company (403).
- Counts and unread ids are made from what the caller may read only; `joins:approve` decides on requests to join.
- In the counts an agent gets neither the unread tasks of its person nor what they put away. The inbox tells it which of
  the tasks that it may read are unread there, for any person of the company, as in the original.

## Deviations

- **P-a** `execution` tells what this port knows: working (a server holds the lease of the run), waiting for the run
  before it or for its workspace, retry, recovery that is open for this run, an open question, the end. There is no
  limit of runs at once per agent, no maintenance mode, no setup of an agent to wait for and no native runner here, so
  their states do not occur. A run that waits for another task of its routine, one that a person stopped, and a recovery
  that is over are not told apart from others yet. `attempt` counts all planned retries.
- **P-b** A run that waits for its workspace is `queued` with the cause `workspace_busy`; the original has a planned
  retry for it.
- **P-c** The last output is the last `log` event. Of a run with more than 10,000 events the last touch of the run
  counts, as later events are not kept.
- **P-d** Silence is measured, but nobody can put it off yet (`snoozedUntil` and the evaluation task are null).
- **P-e** What woke a run (`triggerDetail`, `wakeupRequestId`) is on the page of a task for people only, as in the chat.
- **P-g** The inbox for an agent has at most 100 tasks, as that of a person has here; the original gives 500.
- **P-h** Tokens and costs in the list of a company are numbers; the original has them as texts.
- **P-f** `GET /api/companies/{id}/assigned-work-invariant` comes with the sweep that it reports on; see `BACKLOG.md`.

Tests: `services/live_runs.rs`, `routes_live_runs.rs`, `routes_sidebar_counts.rs`, `routes_inbox_mine.rs`,
`routes_chat_bootstrap.rs`.
