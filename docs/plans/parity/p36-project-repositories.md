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
- **R-10. Consent ends when its person signs out or leaves**, and does not come back when they sign in again.
- **R-8. A local installation without users gives none**, as it has no sign-ins of persons.

## Not in this step

- Using the sign-in given to a project, and fetching private repositories: W2-41 T4.
- Credentials of GitHub for agents (BACKLOG, 2026-12-24).
- `repositoryIds` when a project is created (BACKLOG, 2026-12-24).
