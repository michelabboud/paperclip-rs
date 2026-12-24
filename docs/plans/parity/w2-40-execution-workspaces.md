# W2-40 Execution workspaces, with P12 S3 (services)

Status: written 2026-12-24, running. Dev mode as the project. Everything
here names folders of the host, runs programs or deletes files, so every
slice is on the security floor (deep review per slice, before it lands).
Owner: the coordinating Claude session. Tasks run back to back.
TS original (d3d362864e): `routes/execution-workspaces.ts`,
`services/execution-workspaces.ts`, `services/execution-workspace-policy.ts`,
`services/workspace-runtime.ts`, `services/local-service-supervisor.ts`,
`services/heartbeat/workspace-preparation.ts`,
`routes/workspace-runtime-service-authz.ts`.

An execution workspace is the working copy the runs of one task use: the
shared folder of the project, or a git worktree of its own. A service is a
program that keeps running in a workspace, such as a development server.

## Threat sketch

- A caller has the server delete or run something in a folder of their
  choice.
- A process id was given to another program by the time the server stops
  "its" service, and a stranger is killed.
- A branch, ref or folder name is read by git as an option, or a hook in
  the repository runs with the server's rights and keys.
- A link inside a worktree leads a deletion out of it.
- Closing a workspace loses work that was never committed.
- A service sees the server's keys, or its log shows them.
- Somebody learns of a private project through its workspaces.
- Two callers start, stop, close or reopen the same one at once.

## Slices

| # | Slice | Needs |
|---|---|---|
| S3a | Services of a project workspace: start, stop, restart, their logs and state, and finding them again after the server restarted | P12 S2 |
| S3b | Services that should run are started with the server; health is looked at while they run | S3a |
| E1 | Reading: list, short rows, pages, overview, privacy | - |
| E2a | Where a run works: the folder of its project as in TS, where until now only the folder set for the agent counts | E1 |
| E2b | The policy of a project and the choice of a task: saved, checked, shown, taken over by tasks below it | E2a |
| E2c | Git worktrees: a runner without hooks or keys, making one, finding it again | - |
| E2d | A run gets its worktree: made or used again, saved, bound to the task; the run fails when that fails | E2b, E2c |
| E3 | Changing and closing: what stands in the way, the lock, removing the worktree | E2d |
| E4a | Commands that prepare and tear down a workspace, and reading what they did | E3 |
| E4b | Services in a workspace, with the control lease of agents, and `runtimeProvisionCommand` | S3b, E4a |
| E5 | Missing worktrees restored, reopening, branches put right | E3 |
| E6 | Closing by itself after the work is done; services of a run and stopping idle ones | E4, E5 |
| W2-41 | Choosing the workspace of a task, further repositories | E5 |

S3a and E1 share no files but the migration list. Remote and plugin storage,
HTTPS exposure, `repair` and the login handoff are not in this plan; they
belong to the remote workspaces of wave 4 and 5 and stay in the backlog.

## Decisions for services

- V1 A service lives on when the server stops, as in TS. It has a session
  of its own, runs as when somebody logs in, and writes to a file.
- V2 A random mark in its environment is saved before a service starts. All
  that carries it is the service's, wherever it went, and so is the group of
  the first process while one of its members is proven: by the mark, or by
  the id, start time and boot of the first one. This is compared before
  every signal and when a service is found again. TS compares its command
  line, once. Where it cannot be read (not Linux) services cannot be
  started, and that is said.
- V3 Stopping sends TERM to each process of the service, KILL after a while,
  and is done when all are gone. Until then the service is not shown as
  stopped. One whose first process fails is ended whole and shown as failed.
- V4 The rights, the environment and the folder checks are those of a job
  (J1, J2, W3). An agent does not stop or restart what a whole project
  shares, as in TS, nor replace it by a start or change what it is shared
  under.
- V5 One start, stop or restart at a time per workspace, and none during a
  job, by the same claim (J3).
- V6 The log is one file per service, readable by the server's user alone,
  begun anew at each start past 10 MiB, with the one before kept. TS lets it
  grow without end. Secrets set for the service are taken out of what is
  shown of it.
- V7 A port is a number, or `auto`. One in use refuses the start with what
  to do; TS takes another one at times. An address is `http` or `https` and
  names no user. Whoever sets it may set the command as well, so asking it
  for readiness gives them nothing new.
- V8 A setting that is not known here (`expose` by HTTPS, `ephemeral`)
  refuses the start and is named. It is not left out in silence. An idle
  stop is saved and does nothing, as in TS for what no run uses; until E6.
- V10 One row and one process for each service that is set up. Starting one
  whose settings changed, or that does not answer, replaces it. In TS the
  one before may go on beside it. What can be known to fail is
  looked at before the one that runs is ended.
- V11 A workspace with a running service is not deleted. TS lets the
  service run on without it.
- V12 What should run is started with the server, one workspace after the
  other, and never in place of one that runs. That is what somebody here left
  running: a package that is imported does not say it, and a service that is
  set up anew waits for its first start. Not for a deleted project; a paused
  company keeps its services, as in TS. A failure is filed as an operation of
  the workspace. While it runs, a service that says when it is
  ready is asked every 30 seconds whether it still answers.
- V9 A failed start says so with the end of its log (422). TS answers 500.

## Decisions for execution workspaces

- X1 The server alone says where a workspace is, who made it and which
  branch it owns. No caller changes these.
- X2 Git runs without hooks, without the server's keys and with `--` or
  full refs. A name that starts with a dash is refused.
- X3 A worktree is made below the project folder as in TS, or in a parent
  folder that an administrator of the installation named. Paths are
  resolved through links before anything is made or removed.
- X4 Closing never loses work. What is not committed, new files included,
  is first saved as a commit on `paperclip/rescue/<task>/<time>`, and the
  close stops when that fails. TS removes it after a warning. Files git
  ignores go with the folder; the check before closing says so.
- X5 A branch is deleted only when the server made it and git calls it
  merged. A shared folder is never removed.
- X6 A run that cannot get its workspace fails and says why. It never falls
  back to the shared folder, as in TS.
- X10 Fetching the base uses the access the host has to the repository. A
  fetch that fails is a warning while the ref is known, as in TS. Access
  through a connected account comes later, and is in the backlog.
- X7 Off by default, by the same instance setting as in TS.
- X8 Not known in the settings of a project (a strategy, a parent folder, a
  command before E4) is refused at the run, not ignored.
- X9 The lock per workspace is a row claimed in one transaction plus a
  generation that each close and reopening raises.

## Decisions for where a run works (E2a)

- R1 A task of a project runs in the folder of that project, before the
  folder set for the agent, as in TS: the workspace the task names, then the
  primary one, then the oldest whose folder is there.
- R2 When a project has folders set and none is there, the run fails and
  names no path to people who may not see it. It does not work elsewhere.
- R3 Without a folder of a project the one set for the agent counts; without
  that, one of its own for the task, or for the agent, below the home of the
  server, readable by the server's user alone. Until now it was the folder
  the server was started in.
- R4 A session of an agent goes on only in the folder it began in. One named
  in its settings belongs to the folder named there, and is left out of a run
  that works elsewhere.
- R5 A workspace that has only a repository is not checked out by the server
  yet, so it counts as having no folder. TS clones it; in the backlog. When
  the task names that one, the run fails and says so.

## Decisions for worktrees (E2c)

- G1 Git runs without hooks, without the watcher and most other programs a
  repository can name, and with the user's own access only. Filters, such as
  the one for large files, and helpers for logins do run, as in TS: a checkout
  or a fetch is wrong without. So who can write the `.git` of a repository can
  have the server run a program as its user, and can have it fetch from any
  address that user reaches. Agents run as that user as well. Hooks that newer
  versions of git (2.54) read from the settings count among these programs.
- G2 One folder per branch, `.paperclip/worktrees/<branch>` with `+` for `/`.
  A link on the way to it is refused. TS nests folders.
- G3 A branch that is checked out elsewhere, or a folder that is no worktree
  of it, is refused. TS uses any worktree of that branch.
- G4 The base is fetched before each use. A new branch starts from its hash
  and follows no remote branch, so a push names where it goes.
- G5 Without a base the branch the remote calls its usual one counts, then
  `master` and `main`. TS tries `master` before asking the remote.
- G7 A folder whose `.git` or settings lead to another repository is refused,
  and so is one git keeps apart from its files, as for a submodule.
- G8 A worktree git was stopped in the middle of is made again. One a task
  works in is used again also when the agent went to another branch in it.
- G6 An old worktree is not moved to a newer base by itself (TS does while
  nothing was done in it).

## Decisions for changing and closing (E3)

- C1 People change the name of a workspace and its state, and close it. All
  else is the server's (X1). TS lets them change its folder and branch.
- C2 It takes the right to assign tasks. Of agents only the CEO may, while
  its work is trusted. In TS it goes by the rules for running services.
- C3 It is not closed while a task tied to it, or the one it was made for, is
  open or a run works in it. TS looks at the tied ones and their state only.
- C4 What is not committed is saved first, on
  `paperclip/rescue/<task>/<time>`, and so are commits on no branch. A
  repository inside of it cannot be saved that way, so it stops the closing.
  What was staged, and what a rebase put aside, are further parents of that
  commit. Files that git ignores are named, before and after.
- C5 While it is closed it is saved as `cleanup_failed`, with the reason. A
  server that stops in the middle leaves that, and it can be closed again:
  what is left is then removed. One that fails before anything was removed is
  in use again. Nobody gets a worktree in that folder before that.
- C8 Only the one worktree is taken from git, never all whose folder is
  missing (`git worktree prune`). One that somebody locked stays.
- C6 Its branch is deleted when the server made it, the base has all of it,
  and another branch or tag holds its commits.
- C7 Cleaning up by itself (`cleanupEligibleAt`), commands and settings of a
  workspace are refused here until E4 and E6.

## Decisions for commands (E4a)

- K1 `provisionCommand` runs in the worktree before each run, as in TS, with
  `PAPERCLIP_WORKSPACE_CREATED=true` until it went well once. In TS that is
  so for the first time only, also when it failed.
- K2 Where it fails, the run fails and says so. What it wrote is with the
  operations of the workspace, not in the run. The worktree and its command
  together take at most 50 minutes, waiting included, as a run that has not
  begun after an hour is taken for lost. It ends with the run.
- K3 `./script`, alone or after a shell, is taken from the folder of the
  project when it is there, not from the worktree, as in TS. Otherwise, and
  for all else a command starts (`npm ci`), what the task's branch has runs. A `scripts/provision-worktree.sh` that nobody set up
  does not run; TS runs it.
- K4 A command gets the variables of TS and none of the server's own
  environment but what a program needs. `PAPERCLIP_ISSUE_WORK_MODE` is not
  among them yet.
- K5 Closing saves the work first, then runs the cleanup command of the
  project's workspace and the `teardownCommand`, then saves again what they
  left. One that fails is told and does not keep it open, as in TS. In TS the
  work is not saved before. They do not run where the folder is gone, nor for
  a shared one.
- K6 The `teardownCommand` a run last got counts, then that of the project.
- K7 A cleanup command runs once somebody here with the right to name
  commands has said it, not when a package brought it along or it was there
  before.
- K8 A task whose branch was named by somebody without that right gets no
  worktree with commands until somebody with it saves the settings of the
  task. Taking the name back does not change that, as work began there.
- K10 The same goes for the ref of the project's workspace, and for the base
  and the names of branches in the project's settings. One that is there
  already counts as not agreed to until it is saved once more. In a project
  with commands, changing a workspace's folder, address, refs or whether it is
  the primary one, adding or deleting one, and choosing the usual one take the
  right to name commands, and agents may not.
- K11 A worktree, and its branch after it was closed, remembers that it was made from what nobody agreed to. It
  gets commands once the same is agreed to, and otherwise is closed without
  any. Closing runs none either when its task is gone.
- K12 The work is saved again after the commands of a closing. What was saved
  before and no branch has any more goes on `<rescue branch>-before`;
  meanwhile `refs/paperclip/closing/<workspace>` holds it. They run
  again when the server stopped in between.
- K9 Commands in the settings of an agent are refused at the run.
- K13 A branch that is there and that no workspace here was on is used as it
  is, also with commands. Who can make branches in the repository of the
  project, as each agent that works in it, can also change what is on others.
  So can who pushes there, when the project's folder is what they push to.

## Decisions for services in a worktree (E4b)

- S1 The services and jobs of the project's workspace can be started in the
  worktree of a task as well, each time in its own folder. Its own settings
  (`config.workspaceRuntime`) win; people set them with E5.
- S2 Only in worktrees. Another kind of workspace has no folder of its own
  here. `repair`, HTTPS addresses and workspaces elsewhere are not here. A
  fixed port serves one worktree at a time; TS takes another one. Use "auto".
- S3 `runtimeProvisionCommand` runs first when one of the services does not
  run yet, in the same operation, for at most 20 minutes. Nothing starts when
  it fails. What the last run was given counts, else what the project says now.
- S4 Nothing starts or runs on a branch that nobody agreed to (K8, K10, K11).
  What runs can be stopped, also in one that is not whole; after a closing
  that broke off, by closing it again.
- S5 An agent that starts or stops them holds the control for its task until
  that is over, or for 30 minutes after its last action. The work on another
  task is refused meanwhile, that of its manager too. People are not bound by
  it.
- S6 Closing stops them first, and fails when one cannot be stopped. A
  closing that fails later leaves them stopped, and still wanted.
- S7 Those that should run start again with the server, as for a project.
  Those of worktrees come after all projects, one worktree after the other.
- S8 A task is not deleted while services or a command run in its workspace:
  nobody could reach them any more. Nothing starts where the task is gone.
- S9 Nothing starts in a worktree that git is making, or that is gone; TS
  makes it again then, here the next run does. It ends services first that
  still run in the lost folder.
- Open: `paperclipControlIssueWorkspaceServices`, the tool for agents, still
  refuses. It needs a client that waits longer than 30 seconds (E6).

## Decisions for opening again and putting right (E5)

- O1 A closed workspace opens again with the next run of its task, as the
  same one: its history, links and settings stay. In TS it is opened by the
  comment or change that resumes the task. Nobody opens one by hand, as
  nothing would be in it.
- O2 It is made from its branch, or from the base when that is gone. The run
  is told so, and on which branches closing it saved what was not committed.
  That is not put back by itself.
- O3 One that cannot be made again is closed as before. When its branch is
  somebody else's by now and the settings name another one, the task gets a
  new workspace on that.
- O4 A worktree that is in use can have commands and services of its own.
  They take the right to name commands, and agents may not. They win over
  what the project and the task say, also in later runs; in TS the next run
  may write over them. Its own cleanup command runs before that of the
  project's workspace. `null` takes one back.
- O5 `environmentId`, `metadata`, the folder, address, base and branch of a
  workspace are not changed by a caller (X1). Which services should run is
  said by starting and stopping them.

- O6 `reconcile-branch` records the branch that is checked out (`forward`,
  `override`), or saves what is not committed on a rescue branch and checks
  out the recorded one (`quarantine_restore`). For people who may assign work.
  Not while a run, a service or a command is there (409); a run that begins
  meanwhile waits. A reason has at most 2000 characters. TS wants the workspace to
  be `idle`; here it is `active` for as long as it is in use.
- O7 A run goes on on the branch it finds, so a wrong one stops no task here.
  The status of the task stays, and there is no recovery action to resolve:
  `recoveryAction` is null and `sourceIssueStatusChanged` false.
- O8 A branch that was recorded in this way is not deleted when the workspace
  is closed: it was not made with it. Files git ignores stay where they are;
  when one is in the way of the recorded branch, that is refused.

## Decisions for closing by itself (E6a)

- A1 A worktree closes by itself a day after its task and all tasks below it
  are over and the last run began there
  (`PAPERCLIP_WORKSPACE_REAPER_COOLDOWN_DAYS`), when nobody works there, it is
  on its own branch, nothing is uncommitted, and its base has all of its
  commits. That is asked again when it begins, and what changed since keeps
  it. The commands that tear it down do not run then, as in TS. Its services
  stop. The feed says so, under the names of TS.
- A2 Files git ignores go with it, as in TS: with them most folders of
  packages and builds would keep a worktree for ever.
- A3 What the host knows of the base counts; nothing is fetched. A pull
  request that was squashed does not count as merged yet: that needs the
  connected GitHub account. TS asks GitHub.
- A4 One that stays is looked at again after an hour, one that fails after
  five minutes, then after twice as long each time, up to a day; after a
  restart of the server at once. A run of its task opens a closed one again
  (O1). One whose folder somebody deleted stays for people to close.
- A5 A closing nobody asked for and that did not get to its end is seen to by
  the same sweep: back into use when none of its files went, else to the end,
  also when its task went on, as its next run waits for that.
- A6 Files in the place of a submodule that was never filled keep a worktree
  from being closed or put right, as a repository in it does: git does not
  name them.

## Decisions for the services of a run (E6b)

- B1 The services in the policy of a project start before a run begins in the
  worktree of its task, all that nobody stopped there. A run does not begin
  without them, nor while one that is not set up any more cannot be stopped.
  Those of the project's own folder are started by people.
- B2 They are saved with the worktree. Settings somebody gave it alone (O4)
  stay until they are taken back. A service that is set up anew takes along
  whether it should run.
- B3 One that runs with the same settings is kept. One with the lifecycle
  `ephemeral` is for one run alone, and begins anew for the next.
- B4 When no run works there any more, the stop policy counts:
  `on_run_finish` ends it at once, `idle_timeout` after `idleSeconds` (1800),
  up to half a minute later. Without one it stays, as in TS. The database
  knows which run used it, so this also holds after a restart of the server;
  in TS it does not. One that people start themselves is theirs, also while
  a run works with it; in TS it ends with the run. One an agent starts in a
  run counts as that run's, and is not started again with the server. One an
  agent stops is stopped for its own run only, and the next run gets it. Who
  started it last counts: when a crash ended it, the next run or agent.
- B5 The run is told of them in `PAPERCLIP_RUNTIME_SERVICES_JSON` and
  `PAPERCLIP_RUNTIME_PRIMARY_URL`, the task in a comment when one is new, as
  in TS, but without folders of the host. TS also comments on a new worktree
  without services, and marks the comment as a notice; here it counts as an
  unread message. The address is told to the run as it is set up, so no
  secret belongs in it.
- B6 An agent whose work is not trusted does not get any, so its run is
  refused, as in TS. Nor does one start on a branch nobody agreed to (P7).
- Open: services in a shared folder, and services a task names itself (P2),
  still refuse the run or the change.

## Decisions for the worktree of a run (E2d)

- W1 A worktree is saved, and tied to its task, before it is made. So one a
  crash left is known again, and one that is there and not known is refused.
- W2 It belongs to one task. Another task that comes to the same branch is
  refused, also of another company. TS lets both work in it.
- W3 A task keeps its worktree when its title or the settings change, and
  when it works in the shared folder for a while. One that moves to another
  project gets a new one there, unless it is the same repository.
- W4 A task that works in the shared folder has no workspace of its own
  saved, as there is nothing to close. TS saves one each time.
- W8 Getting the worktree ready ends after 20 minutes, waiting for others
  included, and when the run is cancelled. What is half made is made again.
- W9 `environmentId`, `cleanupPolicy`, `branchPolicy`, `pullRequestPolicy`
  and `runtimePolicy` of a project have no effect on a run yet. With the
  installation setting off, neither has the rest; runs share the folder.
- W5 A setting the server does not know yet refuses the run and is named:
  storage by a plugin, another strategy, services in a shared folder, and
  running one after the other there.
- W6 In `operator_branch` a task works in the folder of the project, on the
  branch that is on, as in TS. `allowIssueOverride` has no effect, as in TS.
- W7 A mode a task names only as its preference counts. In TS it does not.

## Decisions for the policy and the choice (E2b)

- P1 Who names or changes a command needs the right to configure agents, and
  no agent does. The same goes for the base, the branch or the repository a
  command that is there would run on. Another parent folder for worktrees
  takes an administrator of the installation. What is sent back unchanged
  needs neither.
- P2 A choice of a task that has no effect yet (`reuse_existing`, network
  limits, an environment, services of its own) is refused, not saved and left
  out. The policy of a project is saved whole, as imports bring it; the run
  refuses what it does not know (X8).
- P3 A task does not copy the mode of its project when it is made, as it does
  in TS. A changed policy counts for all tasks that say nothing themselves.
- P5 A package that is imported brings no command and no folder of the host
  into the policy of a project. TS keeps them.
- P6 An agent whose work is not trusted does not choose where a task is
  worked on. Who sees a task and not its project is not told of it and does
  not choose either.
- P7 For E4: a command is not run on a branch somebody without that right
  named before the command was there, and one of an imported package (also of
  its workspaces) not before somebody here confirmed it.
- P4 A task below another one in the same project, however it is made, takes
  over the workspace of the project and how work is set up, not a branch
  somebody named, nor the working copy.

## Decision for reading (E1)

- L1 A workspace keeps the ids of the tasks it held in its metadata, under
  the key of TS. A task that is gone goes on hiding it, from everyone, as the
  name and branch may tell of the task. Whatever ties a task to a workspace
  (E2d on) writes that key in the same transaction.

## Evidence

Tests for every route with each refusal, and an attack test per line of the
threat sketch. Tests of services and git use real processes and real
repositories in temporary folders. CI runs them; new test files get their
own line in `ci.yml`.
