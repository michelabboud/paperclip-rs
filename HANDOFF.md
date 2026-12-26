# HANDOFF: paperclip-rs migration (updated 2026-12-26)

Goal: finish all Rust migration tasks. Branch
lane/w2-42-recovery-actions. TS original, read-only:
~/projects/paperclip at d3d362864e.

Current handoff: docs/handoffs/2026-12-26-handoff-landing-train.md

## Where we are

- W5-20 AI connections: closed. S1 to S4 and their review fixes are
  on this lane (last: 66b1480), reviews accepted, CI green.
- W2-17 task privacy, plan docs/plans/parity/w2-17-task-privacy.md:
  done. S1 to S5 are landed, each after an accepted deep review. What
  is left over is in BACKLOG.md.
- P10 routine history and trigger edits: done, S1 to S5d landed (6d3c3dd).
- Agent rights and masked agent settings: done, landed (7e0ea3a).
- P12 project workspaces: S1 (managing them) and S2 (jobs) landed.
- W2-34 secrets: the original addresses, and deleting one with all that
  uses it, landed (3136ac1).
- W2-40 execution workspaces and services, plan
  docs/plans/parity/w2-40-execution-workspaces.md: landed. What is left
  over (E6c, merged pull requests, services in a shared folder) is in
  BACKLOG.md and the plan.
- W2-41 the workspace of a task, plan
  docs/plans/parity/w2-41-task-workspace.md: T1 (choosing one) landed
  (a8727da), T2 (sharing a worktree) and T3 (further repositories)
  landed (a54543a).
- GitHub: sign-ins are renewed, a project has repositories chosen from a
  list, the server fetches them for runs, and a person can choose a
  private one for a single task (W2-41 T4). Landed 2026-12-25 (572ceda).
  New projects that begin with repositories: landed (c720df0).
- P15 history of agent settings, plan
  docs/plans/parity/p15-agent-settings-history.md: landed 2026-12-25.
- P16 instruction files of agents, plan
  docs/plans/parity/p16-agent-instructions.md: landed 2026-12-25. Runs are
  told their instructions and work in a copy of the agent's files.
- W4-19 built-in agents: landed 2026-12-25 (3f0477a).
- W4-28 summaries and W4-16 status cards, with the reads W4-10, W4-11 and
  W4-12: landed 2026-12-25 (3c8c95e).
- W4-36/37/31 workflow templates, inbox rules for agents and managed agent
  profiles, with the reads W4-02, W4-03 and W4-07: landed 2026-12-25
  (e29c44b).
- W4-14/15 decision queues with the attention feed W4-17/13: landed
  2026-12-25 (f2d36cf).
- W4-18 claim, close and transfer, with the history of W4-17: landed
  2026-12-25 (de4f4ac).
- W4-20 training examples: landed 2026-12-25 (90eb0ef).
- W4-30 and W4-08 work under a responsibility and its runs, and W4-35
  its metrics: landed 2026-12-25 (710a4c3). The activity feed works again
  for agents of a named person.
- W4-22 versions of a dashboard, and changing it by talking to an agent:
  landed 2026-12-25 (43065e8, 9252c94).
- W4-27 and W4-09 status reports: landed 2026-12-25 (e958a2e).
- W4-26 agreeing on a bar: landed 2026-12-25 (b137055).
- W4-29 offers to repeat a task and W4-21 agents that wake at their own
  interval, checks at each wake-up and automating a task by talking:
  landed 2026-12-25 (462ea01). An agent whose settings have an interval on
  now really wakes at it, and that spends tokens.
- W4-25 the decision model: landed 2026-12-25 (33a46be).
- W4-23 short acknowledgements by a quick model: landed 2026-12-25
  (fcd6408).
- W4-32 how a responsibility stands, and its summaries: landed 2026-12-25
  (fc6d219).
- P29 and P32 the audit and the documents of many tasks: landed 2026-12-25
  (1c906ab).
- P17 and P18 (the log of a run, sessions that go on from run to run), P19
  silent runs, W2-06 uploads and logos, W2-07 files of tasks, W2-09 files of
  cases and W2-10 files of workspaces: landed 2026-12-25 (f4317a3).
- P31 pictures of agents, P24 pictures of the org chart, P30 link previews
  and P28 announcements: landed 2026-12-25 (b42bf85). Announcements are on
  unless PAPERCLIP_ANNOUNCEMENTS_ENABLED=false.
- P17b/c, P37 to P52: landed 2026-12-25 (867f8a2). Agents get their skills,
  a task wakes its agent, a run is told why it runs, agents give work to
  others, look again later (monitors), make the tasks of an accepted plan,
  are tried again after a busy model or a restart, and watch tasks. Company
  secrets reach runs. People answer in words, retry tasks, decide on reviews
  nobody looks at, and vote on what agents write. Agents that are woken spend
  tokens.
- P53 programs from outside, who they are and their keys: landed 2026-12-25
  (d5f0f6a).
- P54 to P57 channels, posts, following events, answers and labels for
  programs: landed 2026-12-25 (3509859).
- P58 and P59 programs take tasks for a while and hand them on: landed
  2026-12-25 (27012d0). Migration 0168.
- P60 questions, P61 schedules and P62 schemas for programs: landed 2026-12-25
  (2d7c828). Migrations 0169 and 0170.
- P63 to P67 for programs and the board (many tasks at once, reading and
  changing tasks, data on the board, channels whose tasks the server hands
  out), P68 copies of the database, P69 holding new work back before an
  update, and P70 to P73 costs (booking, corrections, what providers say,
  subscriptions): landed 2026-12-25 (70e308b). Migrations 0171 to 0176. The
  server copies its database every hour unless
  PAPERCLIP_DB_BACKUP_ENABLED=false.
- P74 agents work with the AI accounts of the company: landed 2026-12-25
  (75c387d).
- P75 people sign in to plans of Claude, ChatGPT and Grok, and P76 accounts
  that do not work any more are marked and asked for: landed 2026-12-25
  (eee758e). Migration 0177.
- P77 work waits while an AI account is used up, and P78 new agents may use the
  account they are made with: landed 2026-12-25 (8e1e1f2).
- P79 agents, projects and tasks come in from a package of files as the original
  writes it: landed 2026-12-25 (398ad90).
- P80 to P84 a package becomes a new company, also as a zip file, in parts and
  while nobody waits, with all that its tasks have, its files, and its skills:
  landed 2026-12-25 (67570a2, 812b734, 8ee600e). Migration 0178.
- P85 to P92 an export is a package again, with projects, tasks and routines;
  packages come from GitHub; sign-ins to ChatGPT are renewed and shared accounts
  work in the setup test; costs are reported as the pages read them, also of
  agents over ACP; and budgets hold for all runs: landed 2026-12-26 (bbeb665).
  Migration 0179.
- P93 to P99 a used-up budget stops work and lets it go on once, cases are handed
  over, agents say what hinders them, messages interrupt a run, invited agents get
  their skills, and tasks that stand still go on or are asked about: landed
  2026-12-26 (729c5a5). Migrations 0180 to 0182. The server now starts runs for
  tasks nobody works on; HEARTBEAT_SCHEDULER_ENABLED=false turns that off.
- P100 a person lets agents read what an agent without trust wrote: landed (fea060a).
- P101 to P106 what agents' programs tell a service of the company, a key pair for
  each agent, programs of agents are not taken for the person at the computer,
  sign-ins are for those who manage them, proposals to archive decisions, and steps
  for workspaces that were left behind: landed 2026-12-26 (ed8c2a9). Migrations 0183
  to 0185.
- P107 to P118 people and agents start chats, adapters can be switched off, labels of
  tasks, a blocked task says who unblocks it, new tasks bring their plan and are made
  once, tools for projects and new tasks, onboarding events, session goals, and Slack:
  messages go out once, linked people have agents work from there, what happened can be
  looked through, and a new connection is tried out: landed 2026-12-26 (88008b5).
  Migrations 0186 to 0192.
- P119 to P121 Paperclip makes the Slack app of an agent, somebody writes to themself in
  Slack to finish its setup, and agents read Slack for the person their run works for:
  landed 2026-12-26 (c63cd09).
- P123 an agent pauses on a task where its last runs changed nothing: landed 2026-12-26
  (85082b3).
- P122 and P124 agents write in Slack within the rules for tools, and what a person
  approved is done: landed 2026-12-26 (7e07922; migration 0196).
- Waiting: p126-tool-servers, p128-connect-apps, p127-assigned-tools and p129-app-sign-in,
  each on top of the one before. Migration 0197.
- The latest migration here is 0196.
- CI on this lane runs all server and db tests. Its only failures are 7 of the 0074
  ledger pins below. About 1,480 server tests were skipped while P101 to P106 landed,
  because GitHub leaves out later steps when one fails; that is fixed, and they pass.

## Next frontier

Sources: docs/plans/parity/wave-{2,4,5}-split.md and the residuals in
each plan's build record. Running: the W4 cluster (w4-02/w4-03 plans exist;
w4-30/35/36/37 need plans), deferred b/c slices, remaining wave 5
(W5-01..19, W5-21, W5-22; W5-01, W5-07 and W5-19 have no
prerequisites). FINAL PHASE (user-mandated): about 10 scenarios,
simple to complex, run on Rust AND TS (install node modules in
~/projects/paperclip), compared in a full report; TS failures must be
genuine semantics, not technicalities. Coordinator ESCALATE items: the
8 stale 0074 ledger pins (store.rs, phase19/27/31/32/36/37/44_store.rs,
NEVER edit without ESCALATE), and landing tags.

## Who does the work

Since 2026-12-23 Claude sessions develop, test and fix directly. Since
2026-12-26 Ari may help again through hexe. No Fable without Michel's
consent. Deep reviews: a fresh Opus 5.5 at xhigh.
Security-floor work gets a deep review per slice, on a commit SHA,
before the next slice builds on it.

## Standing constraints

- Destructive actions only as authorized hygiene: own, idle,
  regenerable, one directory at a time, after the checks.
- Ports only via troll (3100 paperclip-rs, 10000 ui).
- Never foreign databases: temp PAPERCLIP_HOME or in-memory SQLite.
- Cargo: CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
  CARGO_PROFILE_TEST_DEBUG=0, -j 8, -p <crate>, --test-threads=4.
  Heavy steps only below load 25 and with 20 GB free. When the host
  stays busy, CI runs the same fmt and clippy gates on every push to
  lane/**.
- New test modules need their own line in .github/workflows/ci.yml,
  in the job they belong to (lint, store, server-unit, server-routes).
- Commit and push every landing.
- Migrations: 3 edits only (.sql, MIGRATIONS in
  crates/paperclip-db/src/lib.rs, the phase13_store.rs pin). See
  above for the latest.
- /mnt/d is off-limits. /tmp/paperclip-* may belong to other sessions.
- The repo is public: open security gaps are kept outside the tree.
