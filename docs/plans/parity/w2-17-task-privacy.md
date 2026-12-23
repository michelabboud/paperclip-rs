# W2-17: task privacy and access grants

Builder: strong. Production mode. Every slice gets its own deep
security review before the next one builds on it. Tasks run back to
back.

**Goal.** One rule decides who may read a task and one decides who may
read a project, in every place that reads them. On top of that rule:
the four grant routes, and setting a task or project private.

**Threat sketch.** Callers are signed-in people, agents and runs of the
same company. They try to learn about work they were not given through
a direct link, a list, a count, a search result, a parent or blocker
reference, a run log, or by starting work on it. A second risk is
lockout: an assignee who cannot open their own task. Reads are refused
with the same answer as a missing task. Missing proof means no access,
and never turns private work open.

**Order rule.** Reads are enforced (S1 to S4) before anything new can
make work private (S5).

TS sources (d3d362864e): `services/authorization.ts:613-825` (the
predicate), `routes/issues.ts:5640-5850` and `:14930-15075` (management
check, grants, routes), `services/issues.ts:3868-3930`, `:10970-11183`,
`:11800-11825`, `:12100-12165`, `:12375-12400` (create and update),
`services/projects.ts:1093-1118` (project made private).

## The rule (TS `issuePrivacyCondition`)

A principal is a user or an agent. It may read a task when any holds:

1. The task is `open`, has no privacy parent, and is in no private
   project.
2. On the task itself, or on an ancestor reached by the walk, the
   principal is responsible, creator or assignee (user), or assignee
   (agent); or holds an unrevoked grant; or is a member of that node's
   private project.
3. Neither the task nor any ancestor reached by the walk is private or
   in a private project.

The walk follows `privacy_parent_issue_id` in the same company, and
only onto an ancestor that is private or in a private project. `UNION`
ends it on a cycle. Access flows down, never up or sideways.

An agent acting for a person needs both to pass, and the person needs
an active membership. An effective instance admin and the trusted local
board bypass the rule. The personal-conversation owner check stays in
front of it and is not bypassed.

A project is readable when it is open or the principal is an access
member, with the same agent-and-person intersection. Reading a task
does not grant its project.

## Frozen decisions

- D63 Enforce only. `PAPERCLIP_ISSUE_PRIVACY_MODE` (`off`, `shadow`) is
  not ported.
- D64 Frozen absent, no substrate: private channels
  (`issues.channel_id`, `channels`, `channel_access_members`) and the
  external authorizing user.
- D65 Migration 0109 adds `issue_access_grants` (TS columns, checks and
  both indexes), `issues.privacy_root_issue_id`,
  `issues.privacy_parent_issue_id` with their company indexes,
  `projects.privacy_owner_user_id` and
  `projects.personal_owner_user_id`. SQLite allows one active grant per
  task and subject through a partial unique index; TS uses an advisory
  lock for the same result.
- D66 Existing rows: no visibility is changed. Every task with a
  parent gets it as privacy parent (TS 0313); a row that is private
  today gets itself as privacy root. A new task takes its parent's
  privacy, else that of the task its creating run was for, else its
  project's (S1, so nothing opens up under private work before S5).
  "Its parent's privacy" looks one step further up, as the rule does,
  so a row that reads `open` below a private task counts as private;
  TS checks only the parent's own row. An import sets its links
  first and then inherits top down; TS imports set no privacy.
  Deleting a task clears the root and parent links to it; TS refuses
  to delete a root that is still referenced.
- D72 A task stores its creator (person or agent) and responsible
  person (TS order: the person the agent acts for, the run's, the
  parent's, the creator; a routine's task takes the routine's). An
  imported task names nobody, as in TS. The placeholders `local-board`
  and `unknown` are never stored as people, except on the local
  board's own onboarding chat, whose owner check relies on it.
- D73 An agent key whose responsible label is not a user ID reads with
  the agent's own rights. People here are UUID users, and key checks
  already treat such a label as naming nobody; reading it as a person
  without membership would hide every task from older keys.
- D74 Someone else's personal chat answers as a missing task on every
  direct route, for administrators too. TS says so for reads but
  refuses a message with "Only the conversation owner can send
  messages", which confirms the chat exists. The owner check is part
  of the one SQL rule. `local-board` is an owner like any other: the
  local operator's chats are not open to signed-in people, or to
  administrators. Claiming the board does not move them (as in TS). The
  chat's own agent may read it when its
  credential names no person, as in TS. Migration 0110 records the
  person on chats made before 0109.
- D75 References inside readable answers: a hidden parent or project is
  blank; hidden blockers, ancestors and related work are left out. TS
  shows a locked stub with the identifier. Diagnostics report how many
  were left out, as in TS. A workspace shows only when its project and
  every task using it are readable.
- D77 An approval is read as in TS: by whoever may read every task it is
  linked to or names. A decision is read by whoever may read the task it
  came from and every task it would change, those under a task it would
  cancel included; TS checks that only when the decision is made. Counts
  of decisions cover the readable ones. An entry in the activity feed is
  read by whoever may read what it is about, questions, decisions,
  approvals and runs too (TS filters only tasks, projects and cases), and
  names the run it came from only to that run's readers.
- D79 A case is read as in TS: by whoever may read every task and project
  recorded as its source: projects it was in, tasks linked to it, and the
  task an agent was working on when it wrote there. Agent writes from
  before this was recorded cannot be traced to a task. A routine stays visible to the company, as in
  TS, but names its project, parent and linked tasks only to their readers.
- D80 What a tool did is read by whoever may read the task and the run it
  was called for: the audit feed, a connection's activity, a run's
  decisions, and calls held back for approval, which only a reader may
  decide on. TS filters none of these by task. Each call goes by its own
  task, also when the run has none. A call made through a gateway that is
  bound only to a private project counts as the company's own. Company-wide
  totals (exports, usage, runtime health) and the counts that decide
  whether a rule has enough approvals still count every call; the rule's
  error does not say how many there were, though a rule that is made
  records the number. The reason given with a
  proposed secret stays visible, since it is what the decision rests on.
- D81 Settings that apply to a task or project (tool gateways, profile
  bindings, policies, budgets, an agent's project list) keep its ID for whoever
  manages them: an ID names nothing, and leaving it out would misstate
  where the setting applies. Pointing a setting at a task or project
  needs read access to it; copying a policy keeps the IDs it had. Gateways
  are listed only for those who manage tools. Changing a gateway or handing
  out its tokens needs read access to the work it is bound to; turning it
  off does not. A skill's test runs are read with the skill, as in TS, but
  the test task's own documents and questions only by that task's readers,
  who alone may cancel or delete the run. An import matches existing
  projects by name only among those the importer may read. A skill scanned
  or imported from a project belongs to the company, but the project, its
  folder and its path are named only to the project's readers, and an audit
  by anyone else covers the stored copy. Importing a skill by path works
  only from projects the importer may read, and a single file must be
  Markdown. Where project folders lie inside each other, the innermost one
  decides, for each skill found and each file taken. A skill without a
  name is still called after its folder, whoever reads it: the importer
  chose to share it.
- D82 A run works on its task only while its agent, and the person it
  speaks for, may both read it. A task open to everyone passes, also for
  someone who is not a member (a comment there still gets its answer; the
  run's own requests are refused as before). That is checked when the run is claimed
  and again just before its prompt is built; a run that fails is
  cancelled (`issue_access_lost`) and the task's locks are released. A
  run already working finishes; its requests are checked one by one. The
  choice of a person nobody asked for (the one noted when the run was
  queued, the routine's, the task's or its parent's, the company default,
  oldest owner, oldest member) skips anyone who may not read the task.
  Last comes the user whose action woke the agent; without one the run
  speaks for nobody and reads with the agent's own rights: every task
  assigned to it. TS checks only the workspace and picks that person
  without a check. As in TS, being an administrator does not count for the
  person behind an agent. So waking an agent on a private task the caller
  takes no part in is refused at once, after a comment too (the comment
  stays). A stop is noted in the task's activity without
  naming the person, and does not settle work a pause still owes.
- D78 Costs by project put spending on projects the reader may not see on
  the line without a project, so totals hold. TS names every project.
  Single finance events keep their amounts in the same way and lose the
  task, project, run and description the reader may not see.
- D84 Making work private, as in TS: with everything below it, by either
  parent link; opening it opens only the task itself, and only when
  neither its project nor anything above keeps it private. A private task
  without a project moves to its person's "My private tasks" project,
  made on first use, and leaves it when opened. The local operator, who
  has no user record, gets such a project too (TS has a real user there).
  Different from TS, such a project cannot be opened; its tasks can.
  Assigning a private task gives lasting access until it is revoked.
  A subtask belongs to the person responsible for the task above it, so
  that person can open it even when someone else made it private.
  Members of a private project are listed, added and removed as in TS.
  Grants that come with an assignment or a change of privacy are not
  filed in the feed; the task's access list shows them. A task cannot be moved to another project or parent yet (PATCH
  ignores both fields), so "move this task out" is advice for later.
- D85 Different from TS: the access list of a task does not name a task
  above it that the reader may not open, only that access is inherited.
  Grants, members and changes of visibility are filed in the feed under
  the task or project, so only its readers see them; TS files grants under
  a type every member can read. A gateway token a client holds works only
  while the person who made it may open the work the gateway is bound to.
  TS's break-glass reading by administrators is not needed: here they may
  open ordinary private work, though not other people's personal chats.
- D86 Different from TS: a change of privacy or assignee locks nobody out
  and lets nobody in by accident. Opening a project gives its members the
  private tasks in it (source `project`), which leaving the project, or
  making it private again, takes back. Opening one task hands its readers
  the private tasks directly below it. Whoever closes a task keeps it.
  Work below it that was private already keeps exactly the readers it had:
  it no longer inherits from what is closed above it. A project is not
  closed (422, with a count) while it holds a private task that one of its
  members could not open. People who left the company stop being members
  then, and whoever closes the project follows an owner who left; both are
  filed in the feed. A private task they left behind still counts when it
  was shared with nobody, and then takes an instance administrator. Being an
  instance administrator gives no place in a project. Whoever
  joins a private project later reads all of it, as in TS. Work cut loose
  this way stays apart: it is shared, and can be opened, on its own, and
  what its people opened below it stays open. Opening a task inside a
  reopened project hands its subtasks on for good, also to someone who
  leaves the project afterwards. In TS the readers of what is closed get such work
  too, and an opened task can end up with no reader but an administrator. A person may give a
  private task to someone else only if they manage its access, also through
  a decision, since being assigned gives lasting access; TS lets any reader
  do it. An agent may still hand its task over. A tool session, and a run's
  gateway token, stop working on a task its run or its opener may no longer
  read. Members who leave the company hand over their open tasks only, as
  in TS.
- D83 A wakeup key sent by a caller is kept apart from the keys the server
  makes itself and from other callers' keys. A key replays the run it
  made, and TS shares one set of keys per company, so a guessed key
  answered with another task's run. A key sent with a tool call likewise
  belongs to its caller and task.
- D76 No reader is exempt from the read rule. An administrator goes through
  it like anyone else (the rule already lets them read ordinary private work),
  so no route may skip it for them. Whoever ports the other personal task
  kinds (responsibility dashboard and bar, status update, automation
  conversation) must store `conversation_user_id`, since that is what makes a
  chat personal. Releasing a hold needs read access to its root, as in TS,
  so that someone can always lift it; the answer leaves out the members its
  reader may not open, and only readable ones are woken anew. Starting a hold,
  or a resume, changes tasks and needs read access to all of them, which is
  stricter than TS.
- D67 The rule lives once, in `crates/paperclip-db/src/
  resource_visibility.rs`, as a SQL condition with bound values. It is
  used by single reads, batches and lists, always before `LIMIT` and
  counts. The hand-written copies are deleted, not kept beside it.
- D68 Raw store loads stay for scheduling and settlement. Request
  handlers use the scoped loads.
- D69 Management (TS `assertCanManageIssuePrivacy`): people only, on
  this exact task: instance admin, responsible, creator, assignee, or
  company owner/admin. Read access is checked first.
- D70 Grants: POST on a task without a privacy root is 409 "Open issues
  do not require access grants". The subject must be an agent of the
  company or an active user member, else 422. A repeat returns the
  active grant with 200, a new one 201. Revoke touches only this task's
  own active grant, else 404.
- D71 `privacy-constraints` returns hints only (`publicBlockedBy`,
  `leavesPersonalProject`), never an ID or a name.

## Slices

- **S1 Rule and data.** Migration 0109, `resource_visibility.rs`, the
  tree rule and every copied helper moved onto it: recent tasks, user
  profiles, company overview, inbox, chat reads, external objects,
  issue summaries, company search, issue costs, feedback reads, work
  products, `readable_agent_issues`. Tests: each arm of the rule for
  user, agent and agent-for-person; cycle; foreign-company parent;
  revoked grant; sibling and parent stay hidden; single, batch and list
  agree on the same fixtures.
- **S2 Direct reads and writes.** Task and project loaders, lists,
  documents, comments, interactions, checkout and release, tree
  control, heartbeat context. Hidden equals missing by UUID and by
  identifier. Hidden parents, blockers and projects are left out of
  readable answers. A refused write changes nothing. Creating a task
  under a parent or in a project the caller cannot read is refused as
  "not found" (a new task copies its parent's responsible person).
- **S3 Cross-resource reads.** Activity, runs and events, approvals,
  decisions, cases, costs, routines, responsibility links, secrets
  metadata, portability, live socket. Filter before limits and totals.
  First `GET /heartbeat-runs/{runId}/issues`. Also: tool gateways and
  their execution, tool profile binding, plugin tools, skill test runs,
  connection intents, resource memberships, project names and paths in
  skill browsing and scanning, catalog previews and an agent's project
  access; a work product placed on a hidden project or workspace; one
  answer for hidden and missing on agents' chat reads and for
  signed-out callers. Project names and IDs in company-wide lists
  (artifacts, feedback, search, inbox), and environment leases (TS does
  not filter leases; here D76 applies to them too).
- **S4 Dispatch.** Recheck before a run is admitted and before the
  prompt is built. Settlement and lock release still finish after
  access is lost. A run on a personal chat speaks for the chat's owner,
  or for nobody when that is `local-board`; it never falls back to
  another member, who could not read the chat (TS avoids this because
  `local-board` is a real user there).
- **S5 Making work private.** The four grant routes; `visibility` on
  create and PATCH with inheritance, descendants and assignment grants;
  project `visibility` with its descendant pass; personal private
  project for a private task without one.

## Records

- S1: accepted at 91836bc after two review rounds, landed as a534078,
  CI green. Older tests that encoded the previous copies (tree
  control, external objects, issue summaries, artifacts) were aligned
  with the TS predicate. The rule agreed with an independent model on
  random fixtures (written outside the repo). Not run on Postgres.
- S2: accepted at fb30fc1 after three review rounds. f162b04 corrects
  one older skill-source test to D73. CI first showed that chats of the
  local operator were read as nobody's; fixed before landing. The full
  test list (74 test files and about 450 unit tests CI never ran) was
  run on S2 with part of S3, and on 8caddb3, before task privacy: 23
  tests fail on both, none only with task privacy after f162b04. Those
  23 are in BACKLOG.md. Not run on Postgres.
- S3: accepted in two halves, each after a rejected first round: 5dbdde5
  (what is told about a task elsewhere) and ee3ea05 (tools, secrets,
  chats, links and skills). CI now runs every server and db test. Not
  run on Postgres.
- S4: accepted at 6c3d47a after a rejected first round. The reviewer
  found that a stopped reply hid the work a pause still owed. Not run on
  Postgres.
- S5: accepted at 6d309cf after four rejected rounds. The reviewer found
  tasks left without a reader, closed work reaching into private work
  below it, and projects that could not be closed after their owner had
  left. The final rules (D84, D86) held in several thousand random
  sequences on an independent model of them, for people only. Not run on
  Postgres.
