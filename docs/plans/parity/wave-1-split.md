# Wave 1 split: everyday views and personal settings, 143 routes in 37 plans

Written 2026-12-14 against checkpoint 0.1.52, from section 1 of
[the route gap report](../../reports/2026-12-14-route-gap.md). Every route of that section is in exactly one plan below.
Addresses are the original's, under `/api`.

**Builder.** *Small* means `muse-ember-1.1` builds it from a plan a strong model writes. *Strong* means a strong model
builds it too, because it touches rights, secrets, provider sign-in, outside requests, files on disk, or starting and
stopping agents. Reading rights counts: a plan that decides who may see a record is strong unless it only reuses a
rule that already exists in this port.

**Order.** First what a person meets the moment the app opens (sidebar, inbox, lists, the agents page), then the pages
behind it, then what needs data this port does not record yet. A plan waits only for the plans in its "first" column.

| Plan | Title | Routes | Builder | First |
|---|---|---|---|---|
| [P01](p01-sidebar-and-inbox.md) | Sidebar order, dismissed and snoozed inbox items | 7 | small | wave 0 |
| [P02](p02-recent-tasks.md) | Recent tasks in the sidebar | 4 | small | wave 0 |
| [P03](p03-joined-and-starred.md) | Joined and starred projects, agents and documents | 4 | small | wave 0 |
| [P04](p04-org-chart-data.md) | The org chart as data | 1 | small | none |
| P05 | Sidebar counts | 1 | strong | P01 |
| P06 | Live runs on the dashboard and on a task | 6 | strong | run identity step 1 |
| [P07a](p07a-folders-crud.md) | Folders CRUD and attachment to routines and skills | 5 | small | wave 0 |
| [P07b](p07b-folders-move.md) | Move items and folders | 2 | small | P07a |
| [P08](p08-company-overview.md) | Company overview: stats, all tasks, timeline | 3 | small | P02 |
| [P09](p09-user-profile.md) | A person's profile page | 1 | small | P08 |
| P10 | Routine history and trigger edits | 5 | strong | none |
| [P11](p11-routine-notes.md) | Notes on a routine's description | 7 | small | P10 |
| P12 | Project workspaces and their services | 6 | strong | none |
| P13 | Who may see a private project | 3 | strong | none |
| [P14](p14-project-side-panels.md) | Project environments and outside objects | 2 | small | none |
| P15 | Agent settings history and permissions | 6 | strong | none |
| P16 | Agent instruction files | 12 | strong | P15 |
| P17 | Agent runtime state, sessions and skills | 8 | strong | run identity plan |
| P18 | Run traces, logs and workspace operations | 9 | strong | P06 |
| P19 | Answering a run's requests and the watchdog | 2 | strong | P18 |
| [P20](p20-scheduler-overview.md) | Scheduler overview for administrators | 1 | small | timed wake-ups (below) |
| P21 | Adapter models and environment checks | 4 | strong | none |
| P22 | Adapter sign-in sessions | 7 | strong | P21 |
| P23 | Setup-token sign-in | 7 | strong | P22 |
| P24 | Org chart pictures | 2 | strong | P04 |
| P25 | Company import in parts | 6 | strong | none |
| [P26](p26-company-artifacts-and-feedback.md) | Company artifacts and feedback traces | 2 | small | wave 2 work products |
| P27 | Company branding | 1 | strong | wave 2 assets |
| P28 | Announcements | 4 | strong | none |
| P29 | Audit of agent actions | 2 | strong | none |
| P30 | Link previews | 2 | strong | none |
| P31 | Agent avatars | 2 | strong | wave 2 assets |
| P32 | Documents of many tasks at once | 1 | strong | none |
| [P33](p33-recovery-overview.md) | Recovery overview | 1 | small | wave 2 recovery actions |
| P34 | Chat from an agent and from the board | 2 | strong | wave 5 channels |
| P35 | Restarting the development server | 1 | strong | owner's decision (below) |
| P36 | Project repositories and git sign-in | 4 | strong | GitHub sign-in plan |

Total 143. Small: 13 plans, 40 routes. Strong: 24 plans, 103 routes. P07 is two files, P07a and P07b.

## Data this port does not record yet

These routes can only answer empty or wrong until something records their data. The plan named does the recording
first, inside its own scope.

- **Agent settings history** (P15): no revision is written when an agent's settings change. P15 adds the table and
  writes a revision in the existing agent update path before its routes can list or roll back.
- **Agent runtime state and task sessions** (P17): no tables. The heartbeat service must write them first.
- **Provider traces and workspace operations** (P18): neither is recorded during a run.
- **Run requests and watchdog decisions** (P19): neither exists.
- **Routine revisions** (P10): `routines.latest_revision_number` exists, but no revision rows are kept. P10 records a
  revision on every routine and trigger change; P11 anchors its notes on those revisions.
- **Routine description notes** (P11): the existing note tables belong to task documents (`issue_id` is required), so
  routines need their own.
- **Folders** (P07): no tables, and routines and company skills have no `folder_id`.
- **Company artifacts and feedback traces** (P26): artifacts are wave 2 work products; feedback traces are not kept.
- **Import transfers and jobs** (P25), **announcements and their dismissals** (P28), **link preview cache** (P30):
  none recorded.
- **Recovery overview** (P33): needs wave 2's recovery actions.
- **Scheduler overview** (P20): this port runs queued agent runs, but no timer was found that wakes an agent on its
  `runtimeConfig.heartbeat.intervalSec`. Until one exists, the overview would say an agent is scheduled when nothing
  wakes it. P20 waits for that timer (not yet planned; it belongs with P17's runtime work).
- **Primary agent** (wave 4): P03 must clear it when a person leaves an agent, once it exists.

## The plans

Files: every plan adds `crates/paperclip-server/src/routes_<name>.rs` and registers it in
`crates/paperclip-server/src/lib.rs`; a plan with a table adds one migration, its entry in
`crates/paperclip-db/src/lib.rs` and the line in `crates/paperclip-db/tests/phase13_store.rs`. Only other files are
named below.

**P01–P04** are written; see their files.

**P05 Sidebar counts.** `GET /companies/:companyId/sidebar-badges`. No table. Counts actionable approvals, failed runs,
join requests and unread tasks, less dismissed items. Strong: it decides which approvals, runs and join requests the
caller may see (`joins:approve` through `routes_access.rs`).

**P06 Live runs.** `GET /companies/:companyId/live-runs`, `GET /issues/:issueId/live-runs`,
`GET /issues/:issueId/active-run`, `GET /issues/:issueId/execution`, `GET /companies/:companyId/assigned-work-invariant`,
`GET /agents/me/inbox/mine`. No table; reads `heartbeat_runs`. Strong: run telemetry and private tasks decide what each
caller sees, and the answer shows on whose behalf an agent works. `execution.recoveryAction` is `null` until wave 2.

**P07a Folders CRUD.** Written: [p07a-folders-crud.md](p07a-folders-crud.md). `GET`, `POST /companies/:companyId/folders`,
`POST …/folders/ensure-my`, `PATCH`, `DELETE …/folders/:folderId`. Table `folders`; columns `folder_id` on `routines`
and `company_skills`. Also touches `routes_routines.rs` and `routes_skills.rs` to show `folderId`.

**P07b Move items and folders.** Written: [p07b-folders-move.md](p07b-folders-move.md). `POST …/folders/items/move`,
`POST …/folders/:folderId/move`. No new table. Depends on P07a.

**P08 Company overview.** Written: [p08-company-overview.md](p08-company-overview.md). `GET /companies/stats`, `GET /companies/issues`, `GET /companies/:companyId/timeline`. No
table. Reuses P02's `readable_ids` rule for tasks.

**P09 Profile page.** Written: [p09-user-profile.md](p09-user-profile.md). `GET /companies/:companyId/users/:userSlug/profile`. No table. Same task rule as P08.

**P10 Routine history.** `GET /routines/:id/revisions`, `POST /routines/:id/revisions/:revisionId/restore`,
`PATCH /routine-triggers/:id`, `DELETE /routine-triggers/:id`, `POST /routine-triggers/:id/rotate-secret`. Table
`routine_revisions`. Touches `routes_routines.rs` and the routine store functions. Strong: rotation creates a webhook
secret and restore rewrites triggers.

**P11 Routine notes.** Written: [p11-routine-notes.md](p11-routine-notes.md). `GET`, `POST /routines/:id/description/annotations`, `GET`, `PATCH …/annotations/:threadId`,
`POST …/:threadId/comments`, `PUT`, `DELETE …/comments/:commentId/reactions/:reaction`. Three tables for routine
threads, comments and reactions. Copy from `routes_case_annotations.rs`.

**P12 Project workspaces.** `GET`, `POST /projects/:id/workspaces`, `PATCH`, `DELETE …/workspaces/:workspaceId`,
`POST …/runtime-commands/:action`, `POST …/runtime-services/:action`. Uses `project_workspaces` and
`workspace_runtime_services`. Strong: folders on disk, setup commands, starting and stopping services.

**P13 Private project access.** `GET`, `POST /projects/:id/access-members`, `DELETE …/access-members/:memberId`. Uses
`project_access_members`. Strong: rights.

**P14 Project side panels.** Written: [p14-project-side-panels.md](p14-project-side-panels.md). `GET /companies/:companyId/project-environments`,
`GET /projects/:id/external-object-summary`. No table; the summary is empty until outside objects are tracked (wave 3).

**P15 Agent settings history.** `GET /agents/:id/configuration`, `GET /companies/:companyId/agent-configurations`,
`GET /agents/:id/config-revisions`, `GET …/config-revisions/:revisionId`, `POST …/:revisionId/rollback`,
`PATCH /agents/:id/permissions`. Table `agent_config_revisions`. Touches the agent update path in `routes_core.rs`.
Strong: secrets in adapter settings must be hidden, and permissions are rights.

**P16 Agent instructions.** `GET`, `PATCH /agents/:id/instructions-bundle`, `GET`, `PUT`, `DELETE …/file`,
`GET …/candidates`, `POST …/candidates/:runId/resolve`, `GET …/diff`, `GET …/history`, `GET …/revision/:revisionId`,
`POST …/restore`, `PATCH /agents/:id/instructions-path`. Strong: files on disk.

**P17 Agent runtime.** `GET /agents/:id/runtime-state`, `POST …/runtime-state/reset-session`,
`GET /agents/:id/task-sessions`, `POST /agents/:id/lifecycle/retry`, `POST /agents/:id/qualify-runner`,
`GET /agents/:id/skills`, `POST /agents/:id/skills/sync`, `GET /agents/:id/identity`. Tables for runtime state and task
sessions. Touches `services/heartbeat.rs`. Strong: starts and resets agents; identity follows the approved run identity
plan.

**P18 Run traces and logs.** `GET /companies/:companyId/provider-traces`, `GET`, `DELETE
/heartbeat-runs/:runId/provider-trace`, `GET …/provider-trace/download`, `POST …/frames/:frameId/reveal`,
`POST …/reproject-workspace-diffs`, `GET /heartbeat-runs/:runId/log`, `GET /heartbeat-runs/:runId/workspace-operations`,
`GET /workspace-operations/:operationId/log`. Tables for traces and operations. Strong: run logs are files on disk and
may carry secrets.

**P19 Run interventions.** `POST /heartbeat-runs/:runId/runtime-requests/:requestId/resolve`,
`POST /heartbeat-runs/:runId/watchdog-decisions`. Strong: both stop or continue a running agent.

**P20 Scheduler overview.** Written: [p20-scheduler-overview.md](p20-scheduler-overview.md). `GET /instance/scheduler-heartbeats`. No table. Administrators only, through the existing
`require_instance_admin`.

**P21 Adapter checks.** `GET /companies/:companyId/adapters/:type/models`, `GET …/detect-model`,
`GET …/auth-signal`, `POST …/test-environment`. Strong: runs adapter programs and calls providers.

**P22 Adapter sign-in.** `POST /companies/:companyId/adapters/:type/login-sessions`, `GET …/login-sessions/active`,
`GET …/login-sessions/:sessionId`, `POST …/:sessionId/cancel`, `POST /agents/:id/claude-login`,
`GET /companies/:companyId/claude-oauth-token-status`, `POST /agents/:id/connection-intents/:interactionId/adopt`.
Strong: provider sign-in and tokens.

**P23 Setup-token sign-in.** `POST /companies/:companyId/setup-token-login-sessions`, `GET …/active`,
`GET …/:sessionId`, `GET …/:sessionId/prompt`, `POST …/:sessionId/code`, `POST …/:sessionId/completion`,
`POST …/:sessionId/cancel`. Strong: provider sign-in.

**P24 Org chart pictures.** `GET /companies/:companyId/org.svg`, `GET …/org.png`. No table. Strong: the original's
drawing code is 700 lines in five styles, and PNG needs a new dependency that must be vetted.

**P25 Company import.** `POST /companies/import/preview`, `GET /companies/import/jobs/:jobId`, and under the import
transfers address `PUT …/:transferId/parts/:partIndex`, `GET …/:transferId`, `POST …/:transferId/preview`,
`POST …/:transferId/apply`. Tables for transfers and jobs. Touches `routes_portability.rs`. Strong: large uploads
written to disk.

**P26 Company artifacts and feedback.** Written: [p26-company-artifacts-and-feedback.md](p26-company-artifacts-and-feedback.md). `GET /companies/:companyId/artifacts`, `GET …/feedback-traces`.

**P27 Company branding.** `PATCH /companies/:companyId/branding`. Strong: the board or the company's CEO agent only, and
the logo is an uploaded asset.

**P28 Announcements.** `GET /announcements/current`, `GET /announcements/:id/image`, `GET …/animation`,
`POST …/dismiss`. Table for dismissals. Strong: the feed is fetched from outside and served as HTML in a sandbox.

**P29 Agent action audit.** `GET /companies/:companyId/audit/agent-actions`, `GET …/agent-actions.csv`. Strong: the
`audit:view_agent_actions` permission decides what is shown, and the export is data leaving the system.

**P30 Link previews.** `GET /companies/:companyId/link-preview`, `GET …/link-previews/cached`. Table for the cache.
Strong: requests to outside addresses chosen by users.

**P31 Agent avatars.** `GET /agent-avatars/:version/:palette/:file`,
`PUT /companies/:companyId/agents/:agentId/avatar`. Strong: rendered images stored on disk, and agent setting rights.

**P32 Documents of many tasks.** `GET /companies/:companyId/issue-documents`. Strong: each task's reader trust decides
whether a body is hidden (the rule in `routes_mcp4.rs`), and the answer has a size limit.

**P33 Recovery overview.** Written: [p33-recovery-overview.md](p33-recovery-overview.md). `GET /companies/:companyId/recovery-observability`.

**P34 Chat.** `POST /agents/me/chat/messages`, `POST /board/chat/stream`. Strong: the board chat calls a model provider.

**P35 Development server restart.** `POST /health/dev-server/restart`. Strong: it restarts the server process. The
original serves it only in development; the owner may prefer to leave it out with the hosted-cloud routes.

**P36 Project repositories.** `GET /companies/:companyId/project-repositories`, `GET`, `PUT
/projects/:id/git-authorization`, `PUT /projects/:id/repositories`. Strong: GitHub grants, after the approved GitHub
sign-in plan.
