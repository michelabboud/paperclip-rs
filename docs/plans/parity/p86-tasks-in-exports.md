# P86 · Projects, tasks and routines in exports

Status: landed 2026-12-26 (bbeb665). Written 2026-12-25. Mode: production. **Lane** `lane/p86-tasks-in-exports`, from P85 · **Next** packages from GitHub

**What it is.** An export (P85) has the company, its agents and skills. This adds projects, tasks with all they have, and routines, as our import (P79, P82, P83) reads them. TS:
`exportBundle` in `services/company-portability.ts`.

| Of the company | Becomes |
|---|---|
| A project that is not archived | `projects/<name>/PROJECT.md`, and in `.paperclip.yaml` its lead, date, look, state, variables without values, and its workspaces |
| A task | `tasks/<identifier>/TASK.md`; its state, times, labels, comments, results, parent and what it waits for in `.paperclip.yaml` |
| Documents and files of a task | `tasks/<identifier>/documents/<key>.md`, `blobs/<hash>` |
| A routine | `tasks/<title>/TASK.md` with `recurring: true`, and its rules below `routines` |

`projects`, `issues` and `projectIssues` choose some. A task brings its project along. Links to what is not exported are left out and counted in a warning.

**Threats.** Tasks are what a company talks about in private.
- Whoever exports gets private projects and tasks that they may not open. Only what they can read here is exported (`resource_visibility`, for tasks, projects and routines). The original gives all.
- Variables of projects hold secrets. As for agents, those that are secrets only leave by name, and plain ones with their value.
- A comment names the person who wrote it by an id. Only that it was a person leaves, as in the original.
- Settings of a task for its agent and workspace hold secrets or paths of the host. They pass the same filter as those of agents.
- A trigger of a routine has an address or a secret. Neither leaves.
- Commands, services and folders of a project hold secrets or paths of the host. Only what would be shown unmasked, names no path and is taken by an import leaves; the rest is named in a warning.
- What an agent without trust wrote would be trusted after an import, as a package cannot say so. Such comments, documents, results and files are left out and counted.
- A company has more tasks than one import takes (20,000). The export says so and asks to choose fewer.

**Parts.** `services/exported_tasks.rs`, called by `services/company_export.rs`; reads of many tasks at once in `paperclip-db`.

**Checks.** The round trip of P85 with a project, tasks that wait for each other, a comment with a file, a document and a routine; one private task that another member does not get.
