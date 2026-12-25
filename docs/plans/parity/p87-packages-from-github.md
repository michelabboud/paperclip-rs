# P87 · Packages that are on GitHub

Status: landed 2026-12-26 (bbeb665). Written 2026-12-25. Mode: production. **Lane** `lane/p87-packages-from-github`, from P86 · **Next** the rest of the AI accounts

**What it is.** An import can name an address on GitHub (`"source": { "type": "github", "url": … }`) instead of sending the files. TS: `parseGitHubSourceUrl` and `resolveSource` in
`services/company-portability.ts`.

| Address | Package |
|---|---|
| `github.com/o/r` | In the whole repository, on `main` |
| `…/tree/<ref>/<folder>` | In that folder |
| `…/blob/<ref>/<folder>/COMPANY.md` | In the folder of that file |
| `…?ref=…&path=…&companyPath=…` | The same, also for branches with a `/` in their name |

What comes is read and checked as a package that somebody sent (P79–P84).

**Threats.** The server goes to an address that somebody else says.
- The address leads into the network of the server. Only `github.com` over https is asked, and redirects are not followed. The original asks any host.
- Somebody reads private repositories with the sign-in of the server. It is asked without one, as in the original, and Git gets an empty folder as its home, so that it finds no sign-in there.
- A repository is huge, or a small download becomes a lot. A download has 128 MB and three minutes at most, two run at once, and one person starts one at a time. The sizes are added up before
  anything is read: 256 MB together, 61 MB for one file.
- A link in the repository leads to a file of the server. Links and other repositories in it are passed over.
- What was shown is not what comes in, as the branch went on. As in the original each request reads it anew; who wants to be sure names a commit as `ref`.

**Parts.** `services/package_from_github.rs`, on the downloads of skills (`skill_git_snapshot.rs`); called by `validate_import` in `routes_portability.rs`, after it is known that somebody may import.

**Decisions.**
- **BH-a** Git downloads the repository once. The original asks GitHub for a list and then for each file, of which it allows 60 lists an hour for the whole server.
- **BH-b** Without a branch called `main` the one that the repository shows first is taken, not only `master`.
- **BH-c** All files of agents, skills, projects, tasks, and the attachments come along. The original only takes texts, so that files of tasks and agents are missing.
- **BH-d** GitHub Enterprise is not asked, as the address could be anything. It is in the backlog.

**Checks.** In `package_from_github.rs` (addresses, a package in a folder, a missing `main`) and `tests/skill_git_snapshot.rs` (the first branch and a large file with real Git).
