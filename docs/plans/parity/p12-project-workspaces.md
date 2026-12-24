# P12 Project workspaces

Status: written 2026-12-24, S1 landed, S2 reviewed. Dev mode as the project. A
workspace names folders on the host and commands to run there, so every
slice is on the security floor (deep review per slice).
Owner: the coordinating Claude session, on `lane/p12-project-workspaces`.
TS original: `routes/projects.ts:684-1085`, `services/projects.ts:1188-1530`,
`services/project-workspace-runtime-config.ts`,
`routes/workspace-command-authz.ts`, `services/workspace-runtime.ts`.

## Threat sketch

- Someone points a workspace at a folder of the host that is not the
  company's. In this port that also makes it a folder skills may be
  imported from (`skill_access.rs`, `list_project_workspace_roots`), so
  its files could be read.
- An agent stores a command that the host runs later, outside its own
  sandbox and rights.
- Someone reads the folders, repositories or settings of a private project,
  or finds out that it exists.
- A repository address holds a name and password, which everyone who sees
  the project then sees.
- Settings (`metadata`) hold a secret, or carry a run configuration past
  the check on commands.
- Two callers change workspaces at once and the project ends with no
  primary workspace, or two.

## What is there

`project_workspaces` (0001) without `remote_provider`,
`remote_workspace_ref` and `shared_workspace_key`; rows come only from an
import of a company. `workspace_runtime_services` and
`execution_workspaces` (0015) are only read. Nothing here starts services.

## Slices

1. **S1 Managing them.** `GET` and `POST /projects/:id/workspaces`,
   `PATCH` and `DELETE .../:workspaceId`, one migration for the three
   columns. The first one is primary; there is always exactly one while
   any is left. Each change is one transaction; its feed entry follows it,
   as for other changes of projects.
2. **S2 Jobs.** `POST .../runtime-commands/run` and
   `.../runtime-services/run`: one configured job, run in the workspace's
   folder with a time limit and capped output, recorded as a workspace
   operation.
3. **S3 Services.** `start`, `stop` and `restart`: long-running programs,
   their state after a restart of the server, and stopping only what this
   server started. Shares its parts with W2-40 (execution workspaces),
   which is planned together with it before it starts.

## Order

S1, S2, then the plan for W2-40, then S3 with it. S1 needs nothing else.
S3 is planned in `w2-40-execution-workspaces.md`, as S3a and S3b.

## Decisions

- W1 Changing workspaces needs `tasks:assign`, for people and agents, and
  an agent whose work is not trusted never may. TS lets every member who is
  no viewer do it, and every ordinary agent. Read access to the project
  comes first: a project the caller may not open answers as a missing one.
- W2 Agents may not store commands, as in TS. TS checks `cleanupCommand`
  and the run configuration; here `setupCommand` counts too, and so does
  a run configuration inside `metadata`, which TS lets through.
- W3 Naming a folder of the host is for administrators of the
  installation. TS lets everyone who may assign tasks do it, agents
  included. The administrators of a company may not open all its private
  projects, nor other companies, and a folder could hold those. A folder is
  given as an absolute path without `..`; whether it is there is not told.
- W4 A repository address is `https`, `http`, `ssh` or `git`, without a
  user name, password, query or fragment; `ssh` may name a user. TS takes
  any address. Refs do not start with a dash.
- W5 What can be a secret in commands, metadata and the run configuration
  is shown masked, like the settings of an agent, and restored when it
  comes back as shown. An older address shows without its login, which goes
  when the address is cleared or another one is given. TS shows
  all of it. Metadata and run configuration are limited to 64 KiB each.
- W6 Deleting one leaves its folder on the disk alone, as in TS.
- W7 A repository that is taken off a workspace no longer brings its skills
  up to date, as in TS. One that is added is not looked through for skills
  by itself; people adopt it on the skills page, as until now. TS queues it.
- W8 The run configuration is changed through `runtimeConfig` only. What
  `metadata` says of it is ignored and it is not shown there; TS takes it
  from both.
- W9 A change that leaves no primary workspace, or finds several, makes the
  oldest the primary one. An import does the same.

For S2:

- J1 A job runs with the rights of the server's own user, as in TS, and can
  read what that user can. So naming a command takes `agents:configure`,
  like the command of an agent, and so does changing the repository when a
  command uses `{{workspace.repoUrl}}` or the like; TS asks for no right of
  its own. Whoever
  may assign work can start a job that is there; in TS every member who is
  no viewer. An agent does where it, or one that reports to it, has an open
  task in that workspace, or as the CEO. A task that names no workspace
  counts for the primary one of its project. Neither the run nor that task
  may be one whose work is not trusted; TS refuses when any open task there
  is of that kind.
- J2 A job sees `PATH`, `HOME`, certificates and the like, and the values
  set for it. TS hands on everything the server has but its own settings,
  and so also the keys of AI providers. Settings of a proxy have to be set
  for the job. Values under the name of a secret are taken out of what the
  job says.
- J3 One job at a time per workspace; the database makes sure of it. TS
  only does so for execution workspaces. A job left as running by a server
  that stopped is filed as failed when the next one starts, after a minute.
  Two workspaces with one folder are two. While a job runs its workspace is
  not deleted.
- J4 A job ends after four hours, or when the server stops, and is stopped
  with all it started, but for what left its session. There is no way yet
  to stop one by hand (S3). The last 256 KiB of each output are kept, in
  the database and not in a file.
- J5 A job goes on when the caller goes away. It is filed once, where TS
  files the request and the job, and the feed tells of failed ones too. A
  job with a `disabledReason` is refused.
- J6 `start`, `stop` and `restart` answer that this server cannot do it
  yet, until S3.

## Evidence

Store and route tests for every arm above, each with its refusal, and an
attack test per line of the threat sketch. CI runs them; new test files
get their own line in `ci.yml`.
