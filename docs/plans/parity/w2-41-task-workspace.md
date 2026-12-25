# W2-41 The workspace of a task, and further repositories in it

Status: written 2026-12-24, next after W2-40. Dev mode as the project.
Everything here says where programs work and what is fetched, so every slice
is on the security floor (deep review per slice, before it lands).
Owner: the coordinating Claude session. Tasks run back to back.
TS original (d3d362864e): `routes/task-workspaces.ts`,
`services/execution-workspaces.ts` (`inspectTaskWorkspace`,
`selectTaskWorkspace`, `validateSelection`,
`applyPendingTaskWorkspaceSelection`), `services/task-workspace-access.ts`,
`services/execution-workspace-repositories.ts`,
`services/task-workspace-tools.ts`.

A task says where its next run works: in a folder of its own, in a workspace
of a project, or in the working copy of another task. It can ask for further
repositories, which are put below that folder before a run begins.

## Threat sketch

- Somebody has a task work in the files of a project or task they may not
  read, or an agent that is not trusted does.
- A choice that was allowed when it was made is used after the right to it is
  gone.
- A branch or folder is chosen that commands of a project then run on, by
  somebody who may not name commands (P7 of W2-40).
- Two tasks work in one folder at once, or one closes it under the other.
- An address leads the server to a host inside its network, to a file, or to
  a helper program; or a login for one repository goes to another.
- A repository is put outside of the folder, or over files that are there.
- An answer tells of a private task or project, or shows a login in an
  address.

## Slices

| # | Slice | Needs |
|---|---|---|
| T1 | `GET` and `PUT /issues/:id/workspace` for `task_directory` and `configured_source`: revision, request key, what waits, and taking it over when the next run begins | W2-40 E2d |
| T2 | `existing`: the working copy of another task, and closing one that several tasks use | T1, W2-40 E6 |
| T3 | `POST /issues/:id/workspace/repositories` for public addresses: saved, listed, and fetched before a run | T1 |
| T4 | Repositories of a connected account, and the tools for agents | T3, renewing GitHub sign-ins (slice 3 of the sign-in contract), and the list of project repositories (P36) |

## Decisions

- T-1 A choice waits until no run of the task works any more and the next one
  begins, as in TS. Until then the task shows both.
- T-2 The right to it is asked when it is chosen and again when it is taken
  over, for the agent that runs then. When it is gone the run is refused, and
  says so without naming what it is.
- T-3 An agent chooses only for the task its run works on, and not with low
  trust (P6 of W2-40).
- T-4 `configured_source` can be of another project, as in TS. The policy of
  that project then says how it is worked on; the task stays in its own.
- T-5 A workspace that several tasks use stays open until all of them are
  over, and one run works there at a time.
- T-6 Further repositories go below `.paperclip-repositories/`, which git is
  told to ignore there and not in the repository, under a name made from the
  address. What is there is never written over or switched to another ref.
- T-7 Only `https` addresses without a login are fetched, by the runner of
  W2-40 without hooks, helpers or keys. TS also asks connected accounts (T4).

- T-8 The choice replaces the workspace settings of the task, and settings
  given to the task later replace the choice, as in TS. A task whose source
  is of another project is then back in its own.
- T-9 A task placed under another one does not take over a source of another
  project. TS passes the choice on; here somebody chooses it for each task,
  so that the right to it is asked for each.
- T-10 Whoever chooses a source whose project names commands needs the right
  to name commands (P7), and agents never have it. A working copy that the
  installation does not make is refused, not replaced by the shared folder.
- T-11 The revision counts choices, their taking over, a change of the
  worktree, and settings given to the task. It is shown with the task. Who
  may not read the project of the task is not told of a choice.
- T-12 A run of an agent whose work is not trusted works in a source of its
  own project only, and nobody's run works in one whose project asks for
  such work.

- T-13 Who may not see the workspace a task is tied to is told of none
  (TS answers 404), so that another one can still be chosen.
- T-14 Who reads a task and not the other project sees the id of its
  workspace, and the branch and the addresses of services in the comments of
  the task. That comes with T-4.

- T-15 A task joins the working copy of another one when whoever chooses it
  sees the workspace, which takes seeing every task that works there. The
  right to name commands is needed when any are set up for it, as in T-10.
- T-16 A task that is hidden from people who see the workspace now does not
  join it: they could not see or close it any more. TS allows that. A task
  that is hidden later still hides it, as in TS. One that is deleted lets go
  of it when all of them saw it; in TS it hides it for ever.
- T-17 The working copy stays that of the task it was made for. Only a run of
  that task makes it again, opens it again after it was closed, or changes
  what is set up for it. Its services count for the runs of all, and so does
  the prepare command its last run was given. Only its own task is told of
  the branch and the services in a comment. A task does not choose the
  working copy that was made for it, but the workspace it was made from.
- T-18 A run stays queued while one of another task works there, or has not
  ended all of its processes. TS lets several work in it at once. The
  workspace knows the run that works in it, so it is not closed, its branch
  is not put right and its services stay, also when the task is taken out
  of it meanwhile. A second run of the same task waits in the queue too. A
  task that has a worktree and works in the shared folder waits as well.
- T-19 An agent that is CEO starts services and jobs without a task there, so
  no project is asked for trust, only the agent and its run.
- T-20 Further repositories go into the worktree of a task, or the folder it
  has for itself, and not into the shared folder of a project, where other
  tasks work at the same time. TS puts them there too. For a folder of its
  own the task need not have been started before.
- T-21 Only `https://github.com/<owner>/<repository>` is an address, as in TS,
  so no request leads into the network of the host. Git gets an empty home,
  as it reads logins from a file there without a word.
- T-22 One that is there is not looked into again. When its folder is gone it
  is fetched anew at the ref that was asked for. TS fetches the old commit,
  and is stuck when the remote does not have it any more.
- T-23 A request can be taken back with `DELETE`, or get another ref, while
  nothing is in its place and no run fetches it, also when it was fetched
  before: the branch can be gone since, or the repository. One that never
  came is also taken back when something else is there, which stays. In TS a
  task whose repository cannot be fetched is refused every run until
  it gets another workspace.
- T-24 Closing a worktree takes along what was fetched when git finds nothing
  there that the remote did not have. Else it is refused, as for any other
  repository in it. TS deletes it with the work in it. Commits that only the
  log of git still names are not looked for, as in the worktree itself.
- T-25 A task under another one takes over the requests in the folder of that
  one for its first run, as in TS, but only from one that is open: others can
  read the task below than the one above.
- T-26 A person can choose a repository for a task from the list of what they
  reach at GitHub (P36). Who chose it and the id GitHub gave it are saved, no
  login. A run fetches it as anybody could, or else with a sign-in that person
  may use at that moment, after GitHub confirms name and id, while they are a
  member who sees the task, and only for work that is trusted.
- T-27 Agents do not choose from the list; TS lets them. They have no
  credentials of their own yet (BACKLOG), and an address they write uses
  nobody's sign-in.
- T-28 What a person chose is not passed on to tasks below, as an agent can
  place tasks there. The run says so. TS passes it on.
- T-29 It takes a signed-in person, no key of theirs. A choice waits when they
  sign out, and goes on when they sign in again: it names one repository for
  one task, unlike what is given to a project, which ends for good.
- T-30 A public repository is fetched by its name, and its id is not asked for.
  When one that was chosen is deleted and somebody else takes its name, that
  one is fetched, as with any address (BACKLOG).

## Evidence

Tests for every route with each refusal, and an attack test per line of the
threat sketch, with real repositories in temporary folders.
