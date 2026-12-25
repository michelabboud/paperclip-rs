# P79 · Reading a company that comes as a package

Status: landed 2026-12-25 (398ad90). Written 2026-12-25. Mode: production. **Lane** `lane/p79-company-packages`, from P78 · **Next** P80 (new companies from a package, zip files, P25)

**What it is.** The original gives a company away as files: Markdown for people (`COMPANY.md`, `agents/…/AGENTS.md`, `projects/…/PROJECT.md`, `tasks/…/TASK.md`,
`skills/…/SKILL.md`) and `.paperclip.yaml` for the rest. Until now only a `manifest.json` could be brought in here, which nothing but this server writes. The same
addresses (`/api/companies/{id}/imports/preview` and `/apply`) now take such a package. TS: `buildManifestFromPackageFiles` in `company-portability.ts`.

**Threats.** The files come from somebody else.
- They lead out of a folder, or name the files of another agent. All paths are cleaned, and agents get folders of their own with a new id.
- They make the server run out of stack, memory or time. Settings go 64 levels deep at most. Slugs, paths, agents, variables, files of skills and warnings all have
  a limit, no work grows with the square of what is sent, and the reading is done away from other requests.
- They bring keys, rights or programs along. What is read is only a manifest: it goes through the same checks as one that is sent as such.
- They have agents start by themselves, or keep what is said to a provider. New agents have no heartbeat and no such log until somebody turns them on.

**Parts.**
| Part | Where |
|---|---|
| Reading the files | `services/company_package.rs` |
| Using them where no manifest is sent | `routes_portability.rs` `validate_import` |
| Instructions of new agents, written before the agent is there | `write_first_files`, db `import_apply_atomic` (`id`) |
| What an agent may not bring along to its runs | `quiet_runtime` |

**Decisions.**
- **AZ-a** The settings are read by the same small part of YAML that the original knows, and not by a library: another reader would find other values in the same file.
- **AZ-b** An agent whose role is not said, or unknown here, gets the general one, with a warning. The original writes `agent`, which is no role.
- **AZ-c** Instructions that cannot be kept (too large, no text) stop the whole import before anything is written. The original warns and goes on without them.
- **AZ-d** An AI account that a package names does not come along, as it is one of another server. The one that whoever an agent works for chose is fine.
- **AZ-e** Two agents, projects or tasks with the same slug stop an import. The original gives both agents the instructions of the first one. Slugs have no slash.
- **AZ-f** One import brings in at most 1000 agents, 1000 projects, 1000 goals and 20 000 tasks. The settings of a package have at most 100 000 parts and 16 MiB in one file, and what new agents begin with has at most 64 MiB. The original has no such limits.

**Known limits.** Tasks that repeat still stop an import with tasks, as before. Skills, labels, documents, attachments and pictures are read and shown but not brought in.
Files from GitHub are not fetched. An export from here is not a package yet. All of them are in `BACKLOG.md`.

**Checks.** In `services/company_package.rs` and `routes_portability.rs`.
