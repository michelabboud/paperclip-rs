# Changelog

## Unreleased

- Agents can write in Slack. The rules for tools of the company hold there: what needs an
  approval waits for a person. Once somebody approves it, it is done, once, and the agent
  hears what came of it.
- An agent whose last two runs on a task changed nothing there waits before the next one:
  2 minutes, then longer, 30 at most. What people write, answers and decisions are heard
  at once. `POST /agents/{id}/wakeup` answers `skipped` with `nextAllowedAt` meanwhile.
- Paperclip can make the Slack app of an agent, and its setup is finished by a message
  that somebody writes to themself there. Agents can read Slack: only channels that their
  bot is in and that the person may see whom the run works for.
- Agents work from Slack. Messages written for Slack go out once its bot token is set, each
  once, and older ones that waited are marked as failed so that they can be sent again.
  People whose account is linked have the agent of a connection work by writing to it; in
  a channel they name it first. Others are left out unless a connection lets them in. This
  starts runs, which cost money. `GET /chat-endpoints/{id}/activity` shows what came in and
  went out, and `POST /chat-endpoints/{id}/test` finishes the setup of a connection once
  somebody got an answer.
- Agents have tools for projects and new tasks (`/api/mcp/project-tools`). Runs of Claude
  use only the tool servers that Paperclip gives them or that their settings name.
- Asking for a task with the title of an open one gives that one back, unless
  `allowDuplicate` is set. A new task can bring its plan, and gets its title later.
- A task can only be set to blocked with a reason that people see.
- Adapters can be switched off for new agents.
- An agent can ask a person whether decisions that waited for long can be laid aside
  (`POST /companies/{id}/decision-archive-proposals`). They stay when something happened
  to one of them meanwhile, or when the question is dismissed.
- What connections and shared AI accounts sign in with can be read, replaced or given to
  something else only by people who manage connections. Others get 403
  (`secret_used_by_connection`). Only they choose saved secrets for connections and chat
  channels, and connections are changed by whoever made them or by them. The right can be
  taken away from a member now.
- Where nobody has to sign in (`local_trusted`), programs of agents that send no token are
  not taken for the person at the computer any more. They get 401. Agents get a token
  there now also when `PAPERCLIP_SIGNING_SECRET` is not set: the server makes a secret and
  keeps it. Only the person at the computer can make accounts there.
- Secrets are hidden in the output of runs also where that is cut into pieces while it is
  written; before, one could show in two halves.
- Each agent has a key pair of its own (Ed25519) and its program can sign with it
  (`PAPERCLIP_AGENT_PRIVATE_KEY`). `GET /agents/{id}/identity` shows the public half.
- A company can have the programs of its agents tell a service what they do: Claude Code
  and Codex send prompts, answers and tools as OpenTelemetry to Braintrust or to any OTLP
  receiver (`/companies/{id}/observability`, with `/status` and `/test`). It says what of
  that is told. Off until somebody sets it up.
- People answer what becomes of a task that stands still: `POST
  /issues/{id}/recovery-actions/resolve` has its agent go on, or says that it is done, in
  review or blocked. A task shows what is asked about it as `activeRecoveryAction`.
- What an agent without trust wrote is kept from other agents. A person who checked it can
  now let them read it (`POST /issues/{id}/low-trust/promotions`); what they found stays on
  the task as a work product. Only people can do that.
- An open task that nobody works on any more goes on: when nothing runs, is planned or
  waits for somebody, its agent is woken again, up to five times with longer and longer
  waits. After that a person is asked, among what waits for people. Tasks that nobody
  touched for a week are left alone. This starts runs, which cost money, by itself;
  `HEARTBEAT_SCHEDULER_ENABLED=false` turns it off.
  `GET /companies/{id}/assigned-work-invariant` says how many tasks stand still and what
  the others wait for. The recovery figures of a company now count such questions too.
- Agents among themselves are stopped after 30 runs of a task without a person, also when
  a person only looked at it meanwhile.
- An invited agent gets the skill that its instructions send it to
  (`GET /invites/{token}/skills/…`), and can have the server test whether it reaches an
  address on the internet (`…/test-resolution`); all answered 404. `GET /skills/available`,
  `/skills/index` and `/skills/{name}` show the skills that come with Paperclip.
- Messages that wait for a run to end can be heard at once: `POST
  /issues/{id}/queued-comments/interrupt` stops that run, if the messages and the run
  are still as they were seen. `…/{commentId}/steer` and `/issues/{id}/context/compact`
  are answered too, and say that no agent that works here can do that.
- Agents can say what hinders them and what could be better: the skills `complain` and
  `suggestion-box` reach `POST /companies/{id}/agent-commentary`, which answered 404.
  People with `commentary:view` read it at `GET …/agent-commentary`, of tasks that they
  may read. Secrets that the run was given are taken out before it is kept.
- Cases are worked on in a task and handed from agent to agent (`enableCases`):
  `POST /companies/{id}/case-handoffs` begins a case with its task, workflow and first
  documents, gives both to the next agent with instructions, or closes them
  (`to: "done"`). `GET /cases/{id}/handoffs` says to whom it went, and an open handoff
  can be tried again or called off. A run that hands its task over can change it no more
  and has to end. Agents close a case with a main task only that way, and that task cannot be
  deleted.
- A task shows `statusVersion`, how often its status or assignee changed.
- Budgets hold: that of the company, of an agent and of a project each count for all
  runs, for a month or for all time. `reservationCents` holds money for a run while it
  works, so that several at once do not pass a limit together. There is a warning
  before the end, then a stop with a question to the board, and after a raise or in the
  next month work goes on. An answer to a used-up budget says `raise_budget_and_resume`
  with an amount, or `keep_paused`.
- A budget that is used up also stops the runs that already work for it. What an agent
  over ACP says it cost so far counts within a minute. When the budget is raised, each
  open task whose run was stopped gets one more, unless a program outside works on it
  or others may not start its agent.
- An agent that records costs itself (`POST …/cost-events`) names its own task, or the
  project of that, or none.
- Until now the limit of an agent, and one of the company set with
  `budget policy-upsert`, counted only for the runs of a timer. They count for all runs
  after this update, so look at them first.
- Agents that work over ACP (`engine: "acp"`) use the model and effort of their
  settings, which were passed over before. What they cost is booked, also when they
  are stopped. A Codex session that is named in the settings can go on.
- The pages of costs show all they are made for: money, budget and tokens of each
  agent, model and provider, for a period. Without one, a report is of this month.
  `GET …/costs/by-agent` answers a list.
- Runs of Codex that are paid by use, and those of Claude that were stopped, are
  booked with an estimate from the list prices, so that budgets count them. A run
  of Codex that goes on with a session counts only what it used itself.
- A date as the end of a period of a cost report covers that day in all reports, and
  a wrong period is answered with 400.
- A key of a person that is only for some things tests no agent with an AI account.
- A new agent can be tested with an AI account of the company before it is made, by
  whoever may give it that account.
- The limits of a ChatGPT plan are shown also when no agent used it for days: the
  server renews its sign-in then.
- A company can be brought in from a public repository on GitHub, by its address, a
  folder in it, or a branch, tag or commit.
- An export of a company is a package now, with its agents, their instructions, its
  skills, logo and pictures, and can be brought in again here or in the original.
  Projects, tasks with all they have, and routines come along when they are
  asked for, as far as whoever exports may open them.
- Skills of a package come along when it is brought in, and its agents have those
  that the package gives them. The rules of the company for skills count here too.
- Attachments, pictures in texts and the logo of a package come along when it is
  brought in. A package whose files are not what their names say is refused.
- Tasks that are brought in from a package keep their labels, documents and
  results, and those that repeat become routines. They do not fill the inbox of
  whoever brings them in.
- Schedules of routines keep to steps of days (`*/2`), which were passed over
  before, and when a day of the month and one of the week are named, both have to
  match. A routine that has such a schedule may be due once more as before.
- Large packages are uploaded in parts. After a broken connection the upload goes
  on where it stopped, and nothing comes in twice.
- An administrator can make a new company from a package, and members can bring
  one into theirs. It may be a zip file (`PAPERCLIP_IMPORT_ZIP_MAX_BYTES`, 256 MB
  by default), and the work can go on after the request was answered. Only some
  files of it can be chosen, and its agents can be left paused.
- Agents, projects and tasks can be brought in from a package of files as the
  original writes it (`COMPANY.md` and what belongs to it). Agents that are
  brought in begin with their instructions, and with their heartbeat off.
- An agent that is made with an AI account may use it from the start. A sign-in
  that a program renewed is no longer lost when the server is killed meanwhile.
- While the AI account of an agent is used up, its other work is not started but
  waits until the account is free, or until the agent gets another one. Runs
  that somebody starts by hand and conversations are not held back.
- When the provider does not take the sign-in of an AI account any more, the
  account is marked and nothing works with it until somebody signs in again.
  Whoever the failed run worked for is asked for it in the task, and the agent
  goes on once that is done. An agent that worked with the sign-in of the host
  can take an account over in the same way.
- People can sign in to a plan of Claude, ChatGPT or Grok in the browser and have
  agents work with it, without a key. The program of the provider has to be
  installed on the server. Servers that are open to the internet do not offer it.
- Agents can work with an AI connection of the company: the one that whoever
  they work for chose, a shared one, or one of a person
  (`runtimeConfig.aiConnection`). The key is only there during the run, and the
  costs say which account it was. `runtimeConfig` also counts when an agent is
  made.
- Costs tell what is paid by use from what a plan covers, what plans cost by the
  month and whose they are, and how much of each is used up. Owners can set the
  price of a plan and say that two are one.
- Admins can have the server read from OpenAI or Anthropic what the projects of
  a company cost each day. The secret with the key has to say that it is for
  that (`providerMetadata.providerBilling`).
- A cost can be corrected with a reason, also with a line of an invoice as its
  proof. What it was before stays there.
- What a run cost is booked with its tokens, its models and who is billed, and
  again later when that failed. A run that a plan pays for (Claude, ChatGPT and
  others without a key) costs nothing more, and no longer uses up a budget.
- Before an update, who runs the server can have agents finish what they are at
  and begin nothing new, and see when nothing is under way any more
  (`docs/guides/updating-the-server.md`).
- The server copies its database by itself, once an hour by default, and keeps
  copies as the settings say. Turn it off with
  `PAPERCLIP_DB_BACKUP_ENABLED=false`.
- A channel can hand its ready tasks to an agent, so many at a time. The agent
  works for the person whose task it is.
- On the board, too, tasks have labels with values, data, a channel and what
  their result has to be like. Data can be written into a description or a
  comment. An agent ends a task that asks for a result only with one.
- Programs make a task of what was said in a channel, and change labels, agent,
  project and what the result of a task has to be like.
- Programs list the tasks they may read by channel, state, labels, project and
  who has them, and read one with all that was said and asked on it.
- Programs make many tasks at once that wait for each other, all or none.
- Programs send data along with posts, answers and results, which has to be as a
  schema says. A company adds schemas of its own, and a task can ask for a
  result like one of them.
- Programs and people have something posted later, once or again and again, in a
  channel or on a task. It ends when who asked for it could not do it any more.
- Programs ask something on a task, which waits until a person or an agent has
  answered, and then goes on.
- Programs hand tasks on, give them to agents, cancel and reopen them, and have
  them wait for others. On the board, a task can be given to nobody again.
- Programs take tasks for a while, and complete them, give them back or say why
  they could not be done. Who is not heard of loses them.
- Programs answer on tasks, also only if nothing was said since, and change
  labels of tasks, also only from what they expect.
- Programs can wait for what happens in channels, or follow it as a stream, and
  go on where they were.
- Programs and people file posts and tasks in channels, which can be closed to
  all but their members.
- A program that nobody here starts can become an agent with a key of its own,
  and keys can be limited to some actions and channels.
- You can vote on what agents write, and say why.
- An agent can watch a task and what is below it, and looks once nothing goes on
  there.
- A run that ended because the model was busy, the account was used up for a
  while, no turns were left or the server stopped is tried again by itself, a few
  times. You can have it begin at once.
- You can have the agent of a task go on from its last run with one press, and
  approve, send back or ask for changes on a review that nobody looks at. A
  review with a scheduled check is not shown as stalled any more.
- An agent makes the tasks of an accepted plan in one call, and none of them
  twice. A task below another takes over its project and goal, and can have
  acceptance criteria and hold up the one above.
- Where an agent is set up it is told whether Codex is signed in on the server's
  machine, and whether you saved a sign-in to Claude. An administrator can start
  the sign-in of Claude Code on that machine.
- Claude Code and Codex get the home of the server's user, as in TS. So their
  `git` and `gh` use the settings and sign-ins of that user.
- A company secret among the variables of an agent reaches its runs. Before, it
  was saved and nothing else. An agent that got its settings otherwise than by
  saving them, such as one that joined by an invitation, fails until they are
  saved again.
- The settings of an agent can be tested before it is saved: its program is asked
  to say hello, and what is wrong is told.
- The models that an agent can be set to are listed for each kind of agent:
  the known ones, what Anthropic or OpenRouter offers, and what Cursor, OpenCode
  or Pi on the machine of the server can use.
- A task is in progress as soon as an agent works on it, and to do again when
  the agent releases it.
- A person can answer a confirmation in a comment, and the agent at work on the
  task records it (`resolve-from-comment`).
- A question with `supersedeOnUserComment` ends once a person comments. Before,
  the field did nothing.
- A skill that was forked can still be used by agents. Before, forking it took
  its version away; those are given back.
- Each company has the skills that come with Paperclip, read-only and always
  those of the server it runs on. A new CEO and the first agent of a company
  begin with the ones their instructions speak of. The description of a skill
  can go over several lines.
- An agent can have itself woken later to look at something outside that its
  task waits for (`executionPolicy.monitor`), and people can have it look now.
- Agents can make tasks for other agents, and give away and change the tasks of
  the person they work for. A run does so only so many times, and after 30 runs
  without a person agents no longer start each other on a task.
- A task can be changed and commented on in one call, and a comment of a person
  can stop what the agent does so that it hears it at once. A task that is taken
  from an agent stops its run.
- One can say which other tasks a task waits for. Its agent begins once they are
  done.
- A run is told in words why it runs, with the new comments, their files, the
  answer it waited for and the state of related tasks. Before, it got ids.
  Agents of the types `process` and `http` get the same text and no longer the
  JSON of the wake-up.
- What happens to a task starts its agent: being given the task, a comment, its
  leaving the backlog or being reopened, the last task it waited for being done
  and the last of its parts being closed. Before, somebody had to wake it.
- A comment of a person takes up a closed or blocked task of an agent again, and
  a task can be created with a `status`.
- One can choose which skills of the library an agent has, and its runs have them.
  Before, the choice was kept but no run got a skill.
- The board shows a card with news of the maker of Paperclip, read from
  `pages.paperclip.ing`. `PAPERCLIP_ANNOUNCEMENTS_ENABLED=false` turns it off.
- A link to a pull request at GitHub can be shown with its title and state,
  as far as the reader may see it there.
- The org chart of a company can be had as a picture, in five styles.
- Each agent has a drawn character in colors of its own, and a picture can be
  uploaded instead.
- Files can be added to tasks, comments and cases, and a company has a logo.
  Pictures, texts and PDFs are shown in place; what a browser could run is only
  offered to be saved.
- The files of a workspace can be looked through and read.
- The whole log of a run can be read while it works. An agent goes on with its
  session from run to run on the same task, and one can have it begin anew.
- A run that has gone silent can be put off, let go on or dismissed.
- One page shows what agents, people and the server did, with filters, and can
  be exported. Who did it for whom is only for those with the right to see it.
- The documents of many tasks can be read at once.
- The sidebar counts what waits for a person, and the dashboard and the page of
  a task show the runs that work now, what they said last and whether they are
  silent.
- A responsibility shows how it stands with the work under it, and on request
  a model writes a short text about it. Each such text costs money.
- A company can choose a shared connection whose quick model writes a short
  acknowledgement when a person asks an agent for something, until the agent
  answers. It is off until somebody chooses one, and each call costs money.
- A company can choose a shared connection whose model answers small questions
  of the server, and see what was asked and what it cost.
- Agents wake up at the interval in their settings, which was stored but had no
  effect. **This spends tokens** for every agent that has one turned on.
- The dashboard says how much of the work runs by itself, and one can talk with
  an agent about automating a task. When a task is done, an agent can offer to
  repeat it as a routine.
- A person can agree with an agent, by talking to it, on how a responsibility
  is measured and what counts as good.
- An agent or a person can say in words how a responsibility stands, and one
  can ask for a new report.
- A person can make or change their dashboard by talking to an agent. It asks
  what it needs, then proposes changes. The person accepts all or some of them
  at once, and can go back.
- An agent goes on with a task when a person answers its questions there.
- An agent changes the dashboard of the person who asked it to. Each such
  change is saved, and the person can go back to any of the last 30 versions.
  It deletes something for good only when the person has confirmed that.
- Projects, tasks, routines and skills can be filed under a responsibility,
  and taken out again. An agent can be given a task there, or the whole
  responsibility, and one can see what ran for it.
- A responsibility has a history of its readings, and up to two more metrics
  beside its own. An agent that works under it can record a reading.
- The activity feed failed for agents that work for a named person. It works
  again.
- One list shows all that waits for a person: approvals, questions, decisions,
  reviews, blocked work, failed runs, budgets and more. Each entry says why it
  is there and what can be done.
- A decision can be kept as an example to learn from, with what was known
  when it was made and why it was good. All examples can be exported.
- What waits can be taken on, closed or given to somebody else, and what was
  decided before can be looked up.
- What waits can be sorted into queues, given a time by which to decide, put
  off, kept in sight or laid aside.
- Templates for work on cases, each with a name and a text.
- A person says which agents may tidy their inbox.
- A company can keep profiles of the Claude agents that it set up at
  Anthropic, each with the secret that has its API key.
- A project, a workspace and the overview of all workspaces can show a short
  text on how things stand and what to do next. The Summarizer writes it when
  a person asks, and earlier texts are kept. An administrator turns this on
  (`enableSummaries`).
- Status cards: somebody describes what they want to follow, and an agent
  turns that into saved searches and keeps a short text up to date. An
  administrator turns this on (`enableStatusCards`).
- Paperclip brings four agents along: Briefs, Learning, Reflection Coach and
  Summarizer. A company can set them up, see whether they are still as
  delivered, take a newer delivery or go back to it. An administrator turns
  this on (`enableBuiltInAgents`).
- Each agent has a folder of files with its instructions. They can be read,
  saved, renamed, removed, compared and gone back to, and nobody overwrites
  what they have not seen. Administrators can use a folder of the host.
- Runs are told the instructions of their agent, and new agents begin with a
  first `AGENTS.md`. New agents take their instructions as files
  (`instructionsBundle`), no longer as `promptTemplate`.
- An agent keeps files of its own between tasks: each run works in a copy of
  them (`AGENT_HOME`), and what it changed there is saved when it ends.
  Instructions that somebody else changed meanwhile are not overwritten; the
  run's text waits for a person to settle it.
- A change to `adapterConfig` keeps what it does not name, unless it says
  `replaceAdapterConfig`.
- Changes to an agent's settings are kept, without secrets, and an agent can
  go back to earlier ones. A form opened on older settings does not undo
  newer ones when it says which version it had.
- What an agent is allowed can be changed, with its right to assign tasks.
- The settings of an agent that waits for its approval stay as they are, and
  agents cannot report to each other in a circle.
- Making an agent, importing one, installing a team, and pausing, resuming,
  approving, ending or handing out keys for one need the right to make
  agents; changing its settings needs the right to configure them.
- People who were given a company by an administrator were saved without a
  role. They become ordinary members, who may invite people, assign tasks
  and manage tools.
- An agent's settings are shown with their secrets masked.
- Secrets and provider vaults are also served under the addresses of the
  original, which name no company.
- The services set up for a workspace of a project can be started, stopped
  and started again. They run on when the server restarts, which then finds
  them, and starts those again that should run and do not.
- A project can say how its tasks are worked on, and a task can choose a
  workspace of its project and a mode for itself.
- A task can be worked on in a git worktree of its own, on a branch of its
  own, when its project or the task says so. An administrator of the
  installation turns this on (`enableIsolatedWorkspaces`, and
  `enableIsolatedWorkspacesByDefault` for projects that say nothing).
- A project can name a command that prepares the worktree of a task for each
  run, and one that tears it down when it is closed. What they did and wrote
  can be read.
- The services and jobs set up for a project can also be started in the
  worktree of a task. They run in its folder, and end when it is closed.
- The worktree of a finished task can be closed. What was not committed in
  it is first saved on a branch of its own. A day after the task is over it
  closes by itself, when all of its work is in the base. The next run of the
  task opens it again.
- One worktree can have commands and services of its own, and its branch can
  be put right when somebody checked out another one.
- The services in the policy of a project start for the runs of its tasks,
  which are told of them, and stop by their stop policy.
- Somebody can choose where a task is worked on: in a folder of its own, or
  in a workspace of any project they may read, in its folder or in a working
  copy for the task, or in the working copy of another task. The next run
  takes the choice over. Where several tasks share a working copy, one run
  works in it at a time.
- A run works in the folder of its task's project, and fails when that is
  missing. Without one it works in the folder set for the agent, or in one
  of its own below the server's home, no longer where the server started.
- Deleting a secret takes the right to change the settings that use it. It
  is taken out of them, and one that signs a connection in is kept.
- Routines: history and restoring, editing triggers and all fields, firing
  rules with time zones and activity checks, and environment variables.
- A task can ask for further public repositories of GitHub. They are fetched
  into its worktree, or the folder it has for itself, before its next run
  begins. A request that could not be met can be put right or taken back.
- Connecting a GitHub account and reading skills from GitHub were refused by
  GitHub, as the server did not name itself. Disconnecting an account, or
  removing its connection or the member it belongs to, now also ends its
  token at GitHub.
- A connected GitHub account stays connected: its sign-in is renewed before
  it ends, or when GitHub refuses it. When GitHub does not renew it, the
  connection says that somebody has to sign in again.
- Somebody can add a private repository to a single task, chosen from the
  list of those they reach at GitHub. It is fetched with their sign-in.
- A project can be given repositories of GitHub from a list of those that
  somebody's own sign-ins reach, also when it is created, and then by their
  addresses too. The same list is there for skills, where it
  never worked, and neither did the list of branches.
- Somebody can let a project use their own GitHub sign-in, and take it back.
  A workspace that names a repository of GitHub and no folder is fetched by
  the server for the first run that needs it, a private one with that
  sign-in when it was chosen from the list.
- To know before upgrading: such workspaces were passed over until now. Their
  runs worked in the folder of another workspace of the project, or in the
  one set for the agent. Now they work in the new checkout, and begin a new
  session there; a private repository nobody lets the project use ends the
  run with the reason. To keep a folder, set it for the workspace.

## 0.1.54 — 2026-12-17

- Cleared the clippy warnings that came in with the parity
  batch: twenty in the database library and five in the server
  tests. Three test helpers that pass one argument per inserted
  column keep an explicit allow.

## 0.1.53 — 2026-12-17

- Parity lanes through migration 0074: personal views, recent
  tasks, memberships, folders, routine notes, company artifacts
  and feedback, work products, external objects, queued comments,
  billing invoices, accounting health, environment leases,
  instance lifecycle, server metrics, the models document,
  a person's primary agent, and remote agent profile metadata.
- The seven database tests that still expected 59 migrations now
  expect 74, ending at remote agent profiles.
- Sixteen small plans stay blocked. Each one needs a table or a
  helper that has no plan file yet. Rust scenarios 10/10. The
  TypeScript comparison is 8/10: the two failures are the original
  refusing local execution once isolated workspaces are required.

## 0.1.52 — 2026-12-14

- Docs: program for the 828 routes of the original that this
  port does not serve yet, the full list, a guide for building
  from a plan with a small model, and the first such plan.
- Added `scripts/route_gap.py`, which measures that list.
  No behavior change.

## 0.1.51 — 2026-12-14

- Docs: the owner approved GitHub sign-in with the operator's
  own GitHub App, and recording who each run works for. Added
  the contract for GitHub sign-in. No code changes.

## 0.1.50 — 2026-12-13

- Tests: a refused request never reaches a running instance
  plugin.
- Docs: draft plan for recording which person each agent run
  works for. No behavior change in this version.
- 1891 workspace tests.

## 0.1.49 — 2026-12-13

- Fixed: cancelling a task tree through a signed decision now
  stops the work in it. Running jobs are stopped, queued jobs
  and pending wakes are cancelled. Before, only the statuses
  changed and agents kept working and spending.
- Fixed: setting an issue to cancelled stops its running job.
- In both cases this includes the job of the agent that asked
  for the cancellation, if it works on a cancelled issue.
- 1890 workspace tests; scenarios 10/10.

## 0.1.48 — 2026-12-13

Documentation only.

- Corrected the 0.1.45 notes: connection grants can be stored
  and used, but no route creates one yet.
- Draft plan for connecting a GitHub account:
  docs/plans/2026-12-13-github-sign-in-plan.md.

## 0.1.47 — 2026-12-13

Pause, resume, cancel or restore an issue together with
everything below it (migration 0059).

- Six board-only routes under `/api/issues/{id}`:
  `POST tree-control/preview`, `GET tree-control/state`,
  `GET` and `POST tree-holds`, `GET tree-holds/{holdId}` and
  `POST tree-holds/{holdId}/release`. Preview shows what a
  change would touch before you make it.
- A pause stops running work and keeps issue statuses. Work
  interrupted by a pause is started again once, when the last
  pause that covers it is released. Issues created or moved
  under a paused issue are paused too.
- Waking or checking out a paused issue answers 409
  `issue_paused`. An agent can still answer a verified human
  comment during a pause.
- Cancel keeps a record of the earlier statuses, and restore
  brings them back.
- Runs may last longer than an hour. Before, they were marked
  failed after 3,660 seconds while still working.
- After a server crash, its issues are free again in about a
  minute instead of an hour.
- A run whose start fails frees its issue at once.
- The cost of a run is recorded even when its result arrives
  too late to be accepted.
- Stopping or timing out a command stops everything it
  started. Background processes of a command that ended
  normally are left alone.
- Server shutdown records "interrupted by server shutdown" on
  running work and waits at most 135 seconds. A second signal,
  sent more than two seconds after the first, kills running
  agents and exits at once. Allow 150 seconds in service
  managers (see RUNBOOK.md).
- Fixed, also present in 0.1.46 and earlier: overlapping
  writes to SQLite could fail at once with "database is
  locked" and a server error. They now wait their turn. If
  this hit a run that was being prepared, the run stayed
  "running" and blocked its agent for up to an hour; such a
  run now fails at once and the next one can start.
- Fixed: two people editing different fields of the same
  agent at the same moment could lose one of the edits.
- 1884 workspace tests; scenarios 10/10.
  Record: docs/reviews/2026-12-13-phase44-review.md.
  Decision: docs/adr/0002-execution-lease.md.

Good to know:

- Issue force-release does not stop the running command, so a
  new run can overlap it. Cancel the run first.
- A server suspended for more than a minute, such as a
  sleeping laptop, loses its running work.
- The release policy "after active runs finish" can be
  previewed, but using it answers 422.

## 0.1.46 — 2026-12-13

Access rights. Read "Before you upgrade" first: some keys
change behaviour.

- Security: an agent key now belongs to the person who made
  it. It stops when that person leaves the company and is
  read-only while they are a viewer. `responsibleUserId` in
  the request body is ignored.
- Security: board keys follow their owner's current
  memberships. Keys with limited scopes or a locked profile
  cannot manage agent keys or approve agent joins.
- Security: instance plugin management needs an instance
  administrator; plugin screens and discovery need company
  membership. The plugin proxy accepts `companyId`.
- Security: creating a company needs an instance
  administrator, who becomes its owner.
- Security: identity links, human invites and the
  first-administrator claim need a browser session; the
  trusted local board can still invite and claim.
- Security: approving a budget request resumes only an agent
  of the same company that was paused for budget.
- Security: queued project adoption is rechecked against the
  requester's current access when it runs.
- Security: a record of another company and a missing record
  now give the same answer, and a secret can no longer name
  another company's provider vault.
- Command-line login stores the requested company unverified
  until approval (migration 0058). An administrator login
  issues a key that is not tied to a company.
- A join approval issues a key only for a person who can act
  in the company. A refused claim keeps its secret usable.
- `GET /api/companies?scope=accessible` lists the companies
  you are a member of.
- Issue references are found in linear time and after any
  Unicode text.
- 1782 workspace tests; scenarios 10/10.
  Record: docs/reviews/2026-12-13-access-release-review.md.

Before you upgrade:

- Migration 0058 gives an instance administrator an owner
  membership in companies where one of their live keys
  depends on it. It never changes an existing membership.
- Agent keys whose responsible user is not a member of the
  company stop working. Add the person, or issue a new key.
- Agent keys from a join that an agent approved stop working.
  Issue new ones. An agent can approve a join only when it or
  the request names a responsible person.
- Agents paused for budget resume on approval if that request
  is still pending. Resume others by hand.
- Clients that matched "does not belong to this company" or
  similar texts now see the missing-record answer.

## 0.1.45 — 2026-12-13

- Connection grants (migration 0057): storage and use only. No
  route can create a grant yet (corrected in 0.1.48). A
  source pinned to a grant uses exactly that credential, or
  none. Background sync now refreshes grant-pinned sources.
- Security: saved credentials need an active, non-viewer
  company membership, instance administrators included.
  0.1.44 refused only viewers.
- Security: a personal credential works only while its
  definition is active and declared for that connection and
  path.
- Security: re-importing a repository needs edit and update
  permission on what it changes, and a repository whose
  identity changed is refused.
- A project import that lost its claim publishes nothing;
  publishing and linking are one transaction.
- Sources set up by someone who left the company, or by a
  terminated agent, stop refreshing.
- A credential pinned to a numbered secret version is refused
  instead of silently using the latest one.
- Security: importing a repository into one project no longer
  relabels skills other projects installed from the same
  repository, which could show them to the wrong members.
- A project import slower than its ten-minute claim now
  finishes instead of being dropped and charged again.
- 1725 workspace tests; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase43-review.md.

## 0.1.44 — 2026-12-12

- Source-sync worker publish swap-in: the 5s ticker now
  claims leases, authorizes the stored setup, reserves
  import budget (new `company_import_budgets` table,
  migration 0056, plus per-source automatic buckets),
  scans via the Phase 41 fallback path, publishes through
  the DL-B transaction, and links or stamps failures with
  upstream retry backoff. Due sources refresh through the
  checkCommit fast path with an oversized-degrade guard
  and per-skill authorization. Grant-pinned rows fail
  closed until the Phase 43 grants substrate.
- Subscription hexe auth-audit fixes: limiter permits are
  acquired before decrypt per candidate attempt, permits
  match on limiter+company+caller, managed-import stamps
  carry only the chosen credentials, and secret rows are
  redacted in Debug output.
- 1671 tests enumerated, full suite 1670 passed (+1
  runner_spike flake isolated-green); scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase42-review.md.

## 0.1.43 — 2026-12-11

- Per-connection grant resolution: company/caller are
  bound into per-operation GitHub readers over shared
  client+limiter deps (sentinel limiter keys removed),
  credentials resolve lazily per candidate with company
  fences and one audit row per attempt, probes try every
  candidate, and a wire `connectionId` is company-fenced
  before any scan. Grants substrate, per-user/agent
  policies, agent run credentials, and faithful
  status-keyed fallthrough stay blocked fail-closed.
- Parallel subscription hexe DL-D audit fixes: validated
  API base URL, task-local permit scoping, git runner
  pipe ownership, one-pass audit scanners.
- 1616 tests enumerated, full suite 1616 passed;
  scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase41-review.md.

## 0.1.42 — 2026-12-11

- DL-D real adapters: production GitHub HTTP reader
  (percent-encoded segments, upstream status and
  rate-limit mapping, operator token from config),
  hardened bare-fetch git snapshot over a subprocess
  (RAII temp tree, caps and kill discipline, uncached),
  limiter wired with sentinel keys (per-company keys
  blocked on a trait channel), and a real in-memory
  skill audit. `AppState` now installs these readers;
  the loud deferred bundle remains for tests.
- Parallel subscription hexe (`gpt-6.2-sol`) lanes added
  probe validation, commit-integrity, diagnostic-leak,
  and probe-bound fixes, plus entrypoint re-inspection
  correctness fixes with route coverage.
- 1578 tests enumerated (1564 passed + 1 load flake
  isolated-green); scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase40-review.md.

## 0.1.41 — 2026-12-11

- DL-C wiring: manual skill-source create (201; strict
  body allowlist with wire-hash ban, publish caps map
  to 422, publish actor derived from auth) and the
  importFromUrl managed GitHub arm (longest-ref probe,
  visible dedup with HEAD-match, union-prev publish;
  legacy remote forms stay loud-deferred). The detail
  projection now carries scan entries at every caller,
  and GET detail answers the pinned 404 pair.
- Production scan routes still answer the loud deferred
  reader until DL-D wires the real adapters.
- 1527 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase39-review.md.

## 0.1.40 — 2026-12-11

- DL-B publish transaction: one database operation owns
  the full publish (guard, mint/skip by hash, entries
  overwrite, removed reconcile, source stamp, activity)
  with pre-write size caps and zero-partial-write
  rollback. The server service derives selection,
  keys, hashes, and warnings.
- snapshotHash pinned: byte-order SHA-256 with golden
  vectors V0–V11 (ICU replication rejected; divergence
  recorded — never share this hash with a TS database).
- 1502 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase38-review.md.

## 0.1.39 — 2026-12-11

- DL-A scan core: GitHubRead and snapshot traits plus
  the pure scan port (ref pinning, package roots,
  ownership, limits, repository fallback), package
  inspection, file classification, and the rate-limiter
  pure port — all fake-tested with zero network use.
- Entries schema (migration 0055): skill-source entries
  table, five version snapshot columns (plain TEXT, no
  FK until the snapshots table lands), and source
  partial uniques; entries store ops and a case-preserved
  repository full-name parser field.
- 1476 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase37-review.md.

## 0.1.38 — 2026-12-11

- Connection writes (migration 0054, +3 ops, catalog
  285/373): minimal `tool_applications` parent plus
  widened `tool_connections`; create (one transaction,
  duplicate-name conflict), update (tri-state merge),
  and soft-archive delete behind board-only gates with
  the upstream 400/422/409/404 validation split. Grant,
  binding, and runtime side-effects deferred loud.
- Scan/publish substrate discovery: sized and chunked
  (DL-A trait seam + fake snapshot → publish → wiring →
  real adapters). No code landed for discovery.
- 1431 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase36-review.md.

## 0.1.37 — 2026-12-11

- decideReads visibility consumers: batch authorization
  loader + `decide_reads` + skill-access service wired
  into skill list/detail/categories, resolve choke point,
  provenance gate, source list/settings, project
  repositories, and activity arms. Projects-scope
  sources are now visible exactly when a bound project
  passes `project:read`.
- Fork retain producer: forking a projects-scope skill
  mints a removed, disabled provenance clone with
  snapshot bindings. Manual create and remote import
  stay blocked on the scan/publish substrate (loud).
- Loader user-existence gates (principal + responsible),
  fail-closed. Absent-vs-invisible UUID mask unified.
- 1418 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase35-review.md.

## 0.1.36 — 2026-12-11

- Authorization substrate tranche (migration 0053):
  pure `decide()` for `project:read` and
  `skill_config:update` over preloaded membership, grant,
  and project-visibility inputs, with the upstream
  protected-grant tri-state and privacy overlay.
- Worker platform re-decide arm: stored setup actors are
  re-authorized per binding with verbatim upstream denial
  semantics (instance-admin residual accepted loud).
- Adopt route `project:read` gate: pre-tx decide with
  masked 404 plus an in-transaction callback arm.
- 1395 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase34-review.md.

## 0.1.35 — 2026-12-11

- Skill-source worker trigger: 5s ticker with global
  10-per-sweep budget and per-binding authorization
  callback (skills.import policy over stored setup);
  stamp guard projects-only, per-binding transaction
  isolation, admit GitHub filter. Platform re-decide
  arm blocked on the authorization substrate (loud).
- Tool-connection reads (+2 routes, catalog 285/370):
  board-only list/get over 0052 with a bounded 6-key
  projection and computed hiddenCount.
- 1363 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase33-review.md.

## 0.1.34 — 2026-12-11

- Connections substrate, store-only (migration 0052):
  exact minimal `tool_connections` DDL (no
  `application_id`) + credential-bindings apply op
  (in-tx row read, normalization/dedup, manual company
  arm, both Postgres sync keys). Zero routes.
- Skill-sources sync-worker op, store-only: pending
  GitHub bindings processed in one transaction (admit
  caps, reuse-or-create, guarded link, exact-match
  access-source stamp as recorded divergence). Zero routes.
- 1344 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase32-review.md.

## 0.1.33 — 2026-12-11

- Skill-sources DB subset (migration 0051, +4 routes,
  catalog 283/368): list, project-repositories, adopt
  (binding-only), settings with CAS; network arms deferred.
- Portability approval-in-batch: hire approvals join the
  import batch transaction; compensation deleted.
- 1329 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase31-review.md.

## 0.1.32 — 2026-12-11

- Patch shared-tx: agent update + both binding syncs in
  one transaction (rollback replaces snapshot/restore).
- Approval-in-tx on create: hire approval + org fields
  commit atomically with the agent and its bindings.
- 1315 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase30-review.md.

## 0.1.31 — 2026-12-11

- Hire-path compensation parity: create-pending approval
  and portability import/teams sites run the counted
  terminate+purge chain (loud 500 on chain failure).
- Create shared-tx: agent row + both binding syncs in one
  transaction (`create_agent_with_bindings`); failure rolls
  back everything. Patch path stays compensated.
- 1311 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase29-review.md.

## 0.1.30 — 2026-12-09

- Provenance consumers (0 new routes): fork inherits
  access_source_id; public_link guards on PATCH/fork;
  import metadata.accessSourceId carry.
- Sync-failure compensation (0 new routes): create purges
  both binding sets after terminate; patch restores prior
  snapshots on second-sync failure (E28-8; shared-tx stays
  deferred loud).
- 1305 tests enumerated (1304 passed + 1 isolated-green
  timing flake); scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase28-review.md.

## 0.1.29 — 2026-12-09

- Path-segment log redaction: secret segments dropped on
  the six pinned board-claim/invite templates.
- Skills provenance substrate (migration 0050, 0 new
  routes): access_source_id + skill-source tables, gate
  provenance scan with upstream 404/422 surfaces; producers
  deferred loud.
- 1298 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase27-review.md.

## 0.1.28 — 2026-12-09

- Log-redaction sweep: request logs drop `token`/`code`
  query pairs on all paths (decoded-key match); preview +
  live-events keep path-only form.
- Chat endpoint lifecycle (migration 0049, +2 routes,
  catalog 279/364): finish + test-status on existing
  substrate; test/activity deferred loud.
- 1287 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase26-review.md.

## 0.1.27 — 2026-12-09

- Skills-import boundary gate (0 new routes): realpath +
  package-cache exclusion + approved workspace roots with
  upstream 422/403 surfaces verbatim; provenance half
  deferred loud (no access_source_id substrate).
- Plain secret_ref twin sync (0 new routes): agent
  create/update sync company bindings on 0026 beside user
  declarations, with collector + validation parity; S7
  GUID-gated (E25-10).
- 1262 tests enumerated (1261 passed + 1 isolated-green
  gemini flake); scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase25-review.md.

## 0.1.26 — 2026-12-09

- Declaration sync writers (0 new routes): agent create/
  update collect user_secret_refs from adapterConfig, resolve
  company-scoped pre-commit (unknown key 404 verbatim), sync
  replace-all; B21-7 discharged for the agent arm.
- Skills legacy substrate (migration 0048, +1 route, catalog
  277/362): source columns + upsert op + POST import local
  arm; remote arms loud 422 pending owner SSRF decision;
  boundary gate omitted loud as named hardening (E24-9).
- 1236 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase24-review.md.

## 0.1.25 — 2026-12-09

- Chat foundation (migration 0047, +8 routes on 7 paths,
  catalog 276/361): endpoint resources, external principals
  (upserted at ingress, delivery stamped), identity-link
  intent/confirm/unlink/preview with upstream error strings;
  links-not-consulted-at-ingress deferred loud. Gap-fix:
  preview token dropped from request logs; confirm
  different-user conflict enforced at route + CAS layers.
- Heartbeat runtime guard on 0045 declarations: user_secret_ref
  env resolution verbatim (optional omits, required fails run);
  route sync writers deferred Phase 24.
- 1213 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase23-review.md.

## 0.1.24 — 2026-12-09

- Chat publications staging ledger (migration 0046, +3
  routes, catalog 269/353): create widened (comment + board
  arms, upstream idempotency keys, atomic staging,
  projected payloads), status/replay/resolve with upstream
  guards verbatim; live dispatch deferred loud (rows stay
  pending, deferred string in `redacted_error`).
- Heartbeat runtime guard deferred by sequencing (V2
  pinned feasible bounded; pairs with sync writers).
- 1183 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase22-review.md.

## 0.1.23 — 2026-12-09

- Secrets declarations mediation (migration 0045):
  `user_secret_declarations` table + sync/get/find store
  ops + widened binding-approval apply (definition-active
  409 verbatim, `user_secret_ref` write, in-tx declaration
  upsert, no binding row); proposer-keyed create fallback
  with uniform 404 surface; declaration DEFER retired.
- Chat publications + skills import-install remain
  deferred loud (C2=NONE; queued Phase 22+).
- 1158 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase21-review.md.

## 0.1.22 — 2026-12-09

- SELECT* closure: `routes_cases.rs:350` explicit 8-col list
  (discharges A19-2) + 8 dotted-star `SELECT x.*` sites in
  paperclip-db expanded to qualified explicit lists —
  workspace star grep zero in all forms.
- Skills rename (+1 route, catalog 266/350): board-only
  `POST .../skills/{skillId}/rename`, single-tx store op
  with upstream append-version semantics, byte-exact
  collision/OCC 409s, agent reassignment sweep +
  `company.skill_renamed` activity; serialized transaction
  (gap-fix, mutation-proved).
- 1139 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase20-review.md.

## 0.1.21 — 2026-12-09

- SELECT* hardening: all 164 `SELECT *` sites in
  paperclip-db replaced with explicit final-schema column
  lists (fixes the sqlx statement-cache vs ALTER race class;
  deterministic 0043→0044 harness + 50× flake protocol).
- Import issues wave: preview `issuePlans` (unconditional
  create), single-tx apply agents→projects→goals→issues
  with comments + preserved timestamps; recurring aborts
  loud 422; labels/documents/workProducts/attachments/
  monitor deferred loud; export issues stays 422.
- 1118 tests enumerated (1117 passed + 1 ETXTBSY flake,
  isolated-green); scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase19-review.md.

## 0.1.20 — 2026-12-09

- Issues substrate (0044): source_trust + conversation
  columns, author_type backfill/stamps, widened projections,
  conversation recent-comments branch with participant gate.
  Resolve-from-comment stays loud 404 (Blockers A-D named).
- Import goals wave (Rust-invented manifest): preview
  goalPlans + single-tx apply (goal_id first-link + join
  rows, cycle-safe); export goals loud 422.
- 1096 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase18-review.md.

## 0.1.19 — 2026-12-09

- Decisions create_issue origin alignment (positive
  predicate + create guard; X16-8 closed, all six types
  uniform).
- Secrets proposals reduced core (0043): six routes,
  lazy expiry sweep, single-tx secret/binding approval;
  resolver gate tightened to definition-admin (gap-fix).
- 1061 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase17-review.md.

## 0.1.18 — 2026-12-09

- Decisions origin halves complete for comment/status/
  resolve_blocker/assign (create 403 + in-tx deny; all six
  effect types now guarded).
- Secrets access-events (0042) with record funnel at
  resolve/reveal/agent-me/plugin/routine decrypt sites.
- Agent-me secrets reduced core (run-token + running-run
  gate; catalog-labelled, parity gaps loud).
- 1031 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase16-review.md.

## 0.1.17 — 2026-12-09

- Skills DELETE wired with guarded in-tx delete (protected
  + usage rechecked in tx; slug-normalized matcher).
- Decisions cancel_issue_tree executes: BFS signed scope,
  reverse-order cancel; gap-fix fail-closed origin halves
  (executor deny + create-time 403).
- 1006 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase15-review.md.

## 0.1.16 — 2026-12-09

- Verdict interactions creatable via POST /interactions
  (full payload validation; qualityReview loud 422).
- Decisions create_issue executes: NewIssue blockedBy
  substrate with shared in-tx create helper, multi-ref
  strict staleness, claim-once replay. Gap-fix added
  origin-intersection + decider tasks:assign guards
  (deny_decision_intersection) with mutation tests.
- Skills DELETE store ops landed, route stays loud 404
  deferred (U14-2 accepted bounded guard; wiring next).
- 974 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase14-review.md.

## 0.1.15 — 2026-12-09

- Secrets providers (0038): descriptors + health, provider-
  config CRUD/default/health; discovery/remote-import loud
  422 zero rows (no SDK, zero-dep rule).
- User secrets (0039): definitions CRUD + coverage (admin
  gate), me/user-secrets local-managed only, owner isolation.
- Issues wave (0040 presence): diagnostics, activity reads,
  recent-comments, read/archive presence, verdicts submit.
- Access Tier B (0041): invite onboarding manifest/.txt,
  cli-auth challenges + /cli-auth/me (CAS mint in-tx).
- Chat hardening (fail-closed mention gate, limiter eviction;
  ADJ-3/ADJ-4 pins restored by gap-fix) and decisions
  resolve_blocker execution; nil-identity decide/presence
  401 guards.
- 948 tests enumerated, 0 failed (one parallel-load flake
  observed once, clean on rerun); scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase13-review.md.

## 0.1.14 — 2026-12-09

- Chat ingress bounded core (0034): management subset +
  Slack/GitHub webhook ingress (HMAC, dedupe); publications
  and other providers loud 422; 48 management routes absent.
- Access Tier A (0035): invites/join requests/members/admin/
  board keys/bootstrap (26 methods); grant clamps at create
  and mint (smuggling BLOCKER fixed in gap-fix).
- Secrets SECRETS-A (0036): key/provider/owner columns +
  versions; rotate route, metadata-only PATCH split, usage,
  catalog; owner-only user-scope reveal/resolve.
- Case annotations (0037 rebuild, exactly-one CHECK): 7
  routes triple-scoped; PUT/restore remap.
- Import wave 2 projects: preview plans + single-tx apply
  with in-tx recheck; export stays deferred loud.
- Skills writes subset (managed create, subset PATCH, files
  PATCH/DELETE over version inventory) and decisions
  assign_issue execution (D12-4 recorded divergence).
- 894 tests enumerated, 0 failed; scenarios 10/10.
  Record: docs/reviews/2026-12-09-phase12-review.md.

## 0.1.13 — 2026-12-09

- Live scenario suite committed (`scenarios/pc-scenarios.py`):
  10/10 PASS against the Rust server on troll-claimed port 3100
  covering health/session, company isolation, secret hygiene,
  documents/annotations/reference-sync, wake/run lifecycle,
  run-token auth + MCP 44 tools, interaction resolve+wake,
  sourceTrust quarantine lifecycle, decision effects, and
  webhook HMAC fire. Record: docs/reviews/2026-12-09-scenarios.md.
## 0.1.12 — 2026-12-09

- SourceTrust fused slice: trust-preset resolver, run-snapshot
  retain-writer (denied runs settle Failed before execution),
  board-only executionPolicy writers, document/comment
  stamping, reader-relative redaction across heartbeat-context,
  document and comment reads, and cases gates (0029).
- Cases documents (0030) + labels (0031) with detail embeds;
  case annotations deferred loud.
- Decisions effects bounded core: comment_on_issue and
  update_issue_status execute with execution rows; other
  effect types stay deferred loud.
- Company import apply: single-transaction
  company+agents import with preview-drift recheck and
  created-secret rollback; teams install agents-only from
  vendored catalog bodies (updates still deferred).
- Skills files read-only routes; static CIMD registration
  route (registration disabled).
- Final route inventory audit artifact published
  (docs/plans/2026-12-09-phase11-inventory.md).
## 0.1.11 — 2026-12-09

- Responsibilities bounded core (migration 0023, flag-gated,
  board-owner writes, bar-template port).
- Decisions bounded core (0024): HMAC-signed specs, verify on
  decide/dismiss, lazy expiry; effects execution deferred
  loud (execution_status NULL, never faked).
- Cases bounded core (0025): upsert identity, types/list/
  detail/patch/links/events behind enableCases.
- Company portability preview slice: fidelity counts,
  CEO-gated export with recursive credential scrub, agent-safe
  import preview (apply deferred).
- Plugin secrets.resolve (0026 bindings, atomic sync on
  config PUT, 30/min limiter); finance-events B2 (0021,
  receipt-hash idempotency); skills stars/comments/versions/
  fork subset (0028) + teams catalog preview/installed.
- Webhook delivery dedup (0027; `none` mode stays 422 pending
  owner decision D1).
- Runner protocol spike (fake-only, PASS): ticket handshake,
  encrypted channel, terminal commit; production coordinator
  remains NO-GO.
- SourceTrust columns landed inert (0022); fused slice
  deferred loud to Phase 11.
## 0.1.10 — 2026-12-09

- Plugin per-company production spawn: explicit start/stop/
  restart routes, boot seed for configured companies, config
  PUT auto-start only for absent records.
- Document annotations (migration 0019: threads/comments/
  reactions, anchor verify + remap on document PUT/restore)
  and reference-mention sync with related-work read (0020).
  Interaction evaluator widened (pure-fn; review-restriction
  and relayed-human branches, producers deferred).
- Environment instance settings + experimental setter routes;
  routine webhook modes bearer/github_hmac/app_webhook with
  delivery receipts and anonymous-fire auth exemption.
- Skills detail + categories; skills/teams catalog
  list/detail reads over vendored manifests.
- CLI `service` core (byte-pinned systemd/launchd units,
  dry-run, `run --instance`), JSON config compat subset,
  schemaVersion-1 runtime-info; Budget B1 cost breakdowns
  (by-agent-model/provider/biller/project, window spend,
  budget overview/policies/incident resolve).
- `paperclip_runner` adapter type now fails loud
  (coordinator required) instead of process fallback.
## 0.1.9 — 2026-12-09

- MCP tranche 5 (7 tools, 44 total): heartbeat-context tier-1
  read-model, company skills list (migration 0014),
  execution-workspace read (0015), workspace service wait;
  control + connection-intent tools loud-error outside their
  server lanes.
- Interaction resolve/wake: sourceRunId tightening (run-token
  bound actor run), resolver evaluator, accept/reject/respond/
  withdraw/dismiss/skip/cancel with terminal-once CAS and
  post-commit policy-gated wake (migration 0016).
- Document DELETE + agent locked-redirect; plugin http.fetch
  strict SSRF seam (reject-any-non-public incl. CGNAT/reserved,
  pin-first, 1MiB cap), spawn-per-company worker binding,
  lifecycle inbox (0018), atomic plugin-config upsert;
  environments hardening (restricted-view redaction,
  instance-admin writes, blast-radius DELETE, 0017);
  grok HOME heartbeat env fix.
- Residuals: public routine webhook HMAC fire (bounded),
  egress read-side redaction, credential-shaped adapter_config
  rejection at write, WS activity runId, redacting OpenClaw
  config Debug.

## 0.1.8 — 2026-12-09

- Grok ACP enabled for `grok_local` (`grok agent stdio`, deny-all
  permissions): fake-harness spike plus a consented real-handshake
  check at close-out; catalog `supportsAcp` true. Live stream-json
  capture widened the parser additively (`cacheReadTokens`,
  `request_id`).
- MCP tranche 4 (9 tools, 37 total): issue documents (revisions,
  board locks; migration 0010) and thread interactions create/list
  core (migration 0011).
- Lane D store-op swap: 11 pinned `paperclip-db` ops replace the
  pool-SQL helpers in the approvals/environments handlers;
  approval-link gate tightened to upstream parity (board/CEO/
  canCreateAgents).
- Plugin per-company `config.get` (minimal invocation context,
  migration 0013, board-gated write route); workspace preferences
  API slice (migration 0012).

## 0.1.0 — 2026-12-09

- Initial repository: Rust migration design (workflow diagram, architecture,
  crate vetting, ADR 0001, phased plan) from upstream Paperclip v0.3.1.
- `paperclip-domain` crate: upstream status vocabularies and core entities
  with checkout/identifier/budget invariants, tested.
- Phase 1 core parity: `paperclip-db` (24-table portable schema, atomic
  checkout, Postgres prod + embedded SQLite dev), `paperclip-adapters`
  (process/http execution), `paperclip-server` (axum control plane:
  companies, agents, goals, projects, issues, approvals, costs, routines,
  activity, dashboard; heartbeat dispatcher with budget hard-stop; static
  SPA serving), `paperclip-cli` (`paperclipai`/`pc`: run, onboard, doctor,
  env, core client verbs). 130 workspace tests, clippy clean, audit clean.
- Ports claimed in troll (server 3100, UI dev 10000). No existing database
  is used without owner consent; dev default is embedded SQLite.
