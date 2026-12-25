# P36 Project repositories

Status: running, 2026-12-24. Covers four routes and what they need:
`GET /companies/:companyId/project-repositories`, `PUT /projects/:id/repositories`, and `GET`, `PUT
/projects/:id/git-authorization`. TS: `routes/projects.ts:307-346`, `project-repositories.ts`,
`project-git-authorization.ts`, `tool-access.ts listGitHubRepositories`.

## Threat sketch

- A member learns the names of private repositories that only somebody else reaches. The list uses only sign-ins the
  person may use, administrators included. A run without a task works for the owner, whoever caused it, so an agent
  needs a run with a task and standard trust, and gets R-9.
- Somebody steers commands of this machine by changing what they run on. Choosing repositories needs the same right as
  changing a workspace that has commands.
- A project uses a person's sign-in without their word, or another account than they meant. Only that person can say
  so, from a browser session, and it holds for the account it was then.

## Decisions

- **R-1. The list is asked of GitHub each time and not saved.** TS saves the names in the grant. We keep no copy of
  private names. What a project uses later is asked again before it is used.
- **R-2. One list for projects and for skills.** The one for skills never worked: its address was refused by our own
  check. The list of branches did not work either, as its question mark was encoded.
- **R-3. Viewers see no list.** In TS they do. Here viewers use no saved credentials anywhere.
- **R-4. A connection that signs in lists what its app is installed for.** One with a token lists what the token
  reaches.
- **R-5. The project keeps the id of GitHub** in the metadata of the workspace, as in TS. When a repository is renamed,
  choosing it again follows. An address written by hand stays as it is when it is the same one.
- **R-6. A repository a project has can stay when whoever changes the choice does not reach it.** Others they do not
  reach cannot be added.
- **R-7. Giving a sign-in to a project is saved with the id of the GitHub account.** In TS it moves on to another
  account when that person signs in with it.
- **R-9. An agent lists what the sign-ins of the organization reach**, those that whom it works for may use. In TS it
  also sees what only that person reaches, although nobody gave it their sign-in.
- **R-11. Only the server notes which repository was chosen.** The id, address and privacy GitHub gave are kept in the
  metadata of the workspace as in TS, but nobody can send them, imports included, and they go when the address changes.
- **R-12. It takes a signed-in person to choose**, for a project as for a task, and no key of theirs.
- **R-10. Consent ends when its person signs out or leaves**, and does not come back when they sign in again.
- **R-8. A local installation without users gives none**, as it has no sign-ins of persons.

## Step 2: checkouts

A workspace of a project that names a repository and no folder gets a checkout made by the server, and runs work in it
or in worktrees of it. TS: `ensureManagedProjectWorkspace`, `resolveConfiguredOrManagedProjectCwd`,
`git-credentials.ts`, `project-git-authorization.ts resolve`. Closes the backlog entry of W2-40 E2a.

Threats: a login reaches the disk, an argument, a log, an agent or another host than GitHub; a project gets a repository
its giver did not mean; a checkout is made for work that is not trusted; what somebody left in a checkout is lost.

- **C-1. Place.** `<server folder>/project-repositories/<workspace id>/<hash of the address>`, for the server's user
  alone. Another address is another folder, and the one before stays with what is in it.
- **C-2. Only `https://github.com/<owner>/<repository>`**, as for further repositories (T-7). Other addresses still
  need a folder, and the run says so.
- **C-3. First as anybody could, then with the sign-in given to the project**, when the repository is not public. TS
  decides by a saved mark; we need none.
- **C-4. Before a login is used**, all of this is asked anew: the consent holds, for the same GitHub account; its
  person is an active member and no viewer; the connection is active and there for the whole company; the task and its
  agent are trusted with standard work; GitHub says that this sign-in reaches a repository of this name, with the id
  the workspace notes. The sign-in is renewed first when needed.
- **C-5. How git gets it.** By a helper for `https://github.com` only, which reads it from the environment of that one
  git process. Redirects are not followed with it, and no address is rewritten, as no setting of the host or the
  repository is read. Agents are not given it. As in TS, a program of the same user of the host could read it from that
  process while it runs; agents that must not are to run as another user.
- **C-6. A worktree starts from the newest base**, so bringing a private base up to date uses the login the same way.
  When there is no login for that any more, work starts from what is there, and the run says so.
- **C-8. Only for `github.com` itself.** A server whose people sign in at another GitHub sends none of that to this one.
- **C-9. The order of the workspaces decides**, as in TS: the one the task or project names, the primary one, then the
  oldest. One that cannot be fetched ends the run with the reason, and work does not go to the next one instead.
- **C-10. A sign-in is spent only on what a person chose from the list** (R-11). An address somebody wrote, as agents
  can, is fetched as anybody could and not otherwise. TS uses the consent for nothing a run does; here runs use it, and
  the page where it is given has to say so.
- **C-7. A checkout is made once**, one server at a time, in a folder beside it that is renamed when it is complete.

Then W2-41 T4: repositories from the list for a single task, with the sign-in of the person who asks. Agents cannot ask
for those before they get credentials of their own (BACKLOG).

## Not in this step

- Credentials of GitHub for agents (BACKLOG, 2026-12-24).
- `repositoryIds` when a project is created (BACKLOG, 2026-12-24).
