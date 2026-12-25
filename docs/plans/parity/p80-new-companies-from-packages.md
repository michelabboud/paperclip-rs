# P80 · A new company from a package, and packages as zip files

Status: landed 2026-12-25 (67570a2). Written 2026-12-25. Mode: production. **Lane** `lane/p80-new-companies-from-packages`, from P79 · **Next** P81 (large packages in parts)

**What it is.** The page for bringing in a company sends a package to `/api/companies/import`, which was missing here. It takes a package as JSON or as one zip file, makes
a new company of it or puts it into one that is there, and can answer at once and go on with the work. TS: `routes/companies.ts` and `importBundle` in
`company-portability.ts`. Finishes P25 except for its parts in P81 and P82.

| Address | What it does |
|---|---|
| `POST /api/companies/import/preview` | What would come of it. Writes nothing |
| `POST /api/companies/import` | Does it. `?async=1` answers 202 with a job |
| `GET /api/companies/import/jobs/{jobId}` | How far the job is, for whoever began it |

**Threats.** The package comes from somebody else, and may be large.
- Somebody makes companies, or puts agents into one that is not theirs. A new company needs an administrator of the server; one that is there needs a member who may make agents.
- A small file fills the memory. A zip file says how large it gets and is held to that: 512 MiB for one file, four times the largest upload for all. JSON is measured before it
  is read, also the `manifest.json` in a package, and settings are counted while they are read. Two packages are worked on at a time, also when whoever sent one is gone;
  whoever comes third is asked to try again. A preview is at most 64 MiB long and shows 32 MiB of files, and eight of them are in memory until they are read or nobody reads on for 30 seconds. Who could bring nothing in uploads nothing.
- Links between tasks are made so that checking them takes forever. All tasks first get places that suit all links, so that the order of the files does not matter; each check
  then only looks at what a link changes, and gives up after ten million steps.
- Half a company is left when something goes wrong. The company and all that is in it are one change of the database, and the files of its agents are taken away again.
- Somebody reads the job of another person. For anybody else it is not there.

**Parts.**
| Part | Where |
|---|---|
| Routes, uploads, jobs | `routes_company_import.rs`, `services/import_jobs.rs` |
| Zip files | `services/package_zip.rs` |
| Where a package goes, and bringing it in | `routes_portability.rs` `target_of`, `preview_of`, `bring_in` |
| A company with all that is in it | db `new_companies.rs`, `import_all` |
| Loops in links | db `loops.rs` |

**Decisions.**
- **BA-a** Zip files are read by a small reader of our own on `flate2`, which is here already. Of a zip library only one way to pack would be used, and its limits would still have to be ours.
- **BA-b** An import into a company that is there leaves its name, description and rules as they are. The original writes those of the package over them when the package has any.
- **BA-c** What is in a company is not replaced. For a new one, `replace` means the same as `rename`.
- **BA-d** Agents that run a program of their own (`process`, `http`) do not come in, also not for an administrator. The original lets those of an administrator in. A package is
  from somebody else, and nobody reads each setting of it.
- **BA-e** Agents of a new company do not wait for an approval, as in the original: whoever makes the company lets them in.
- **BA-f** The limits of what one package has are higher than in P79, as comments are part of the settings: 250 000 parts and 64 MiB in all files, 256 KiB above one text.

- **BA-g** A zip file has at most 256 MB here unless the operator says otherwise, and 1 GB in the original. All of it is in memory.
- **BA-h** What a company agreed to about sharing feedback does not come along. Somebody else agreed to it, on another server.
- **BA-i** The older addresses of one company work the same way now: they take 10 MB, `pauseAutomations`, and a wish for skills, which is a warning and no error any more.

**Known limits.** A job is only known until the server starts again, as in the original. Uploads that are larger than the limit need P81. What an import does not bring in yet is
in `BACKLOG.md`.

**Checks.** In each of the files above.
