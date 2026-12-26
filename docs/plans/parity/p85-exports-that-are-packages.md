# P85 · An export that is a package

Status: landed 2026-12-26 (bbeb665). Written 2026-12-25. Mode: production. **Lane** `lane/p85-exports-that-are-packages`, from P84 · **Next** P86 (projects, tasks and routines in exports)

**What it is.** An export was a manifest with two files, which nobody could bring in again. Now it is a package that this server and the original read: the company, its agents with
their instructions, and its skills. TS: `exportBundle` in `services/company-portability.ts` and `company-export-readme.ts`.

| Of the company | Becomes |
|---|---|
| Name, description, logo, whether new agents need a yes | `COMPANY.md`, `.paperclip.yaml` and `images/company-logo.*` |
| An agent | `agents/<name>/AGENTS.md` with its other files, and its settings in `.paperclip.yaml` |
| A skill | A folder below `skills/` with all files, or for one from elsewhere only where it is from, unless `expandReferencedSkills` is said |
| A picture that a text shows | `blobs/<hash>` |
| The agents together | `images/org-chart.png` and `README.md` |

`agents`, `skills` and `selectedFiles` choose some of it. The preview is the same without the picture. Projects, goals and tasks are still refused with a message.

**Threats.** An export leaves the company, and agents that lead one may ask for it.
- Secrets leave with the settings of an agent. They are taken out as before, and variables only keep their names. Texts of instructions and skills leave as they are, as in the original.
- An agent whose instructions are files of the host lets somebody read these. Only administrators can export such an agent.
- A text names a file that its reader may not see, and the export brings it. Each one is asked for with the rights of whoever exports, and has to be of this company.
- Skills that only some projects may use become known to all. They are left out, and a warning says how many.
- Exports fill the memory. All files of one are at most 256 MB, only two are made and three sent at once, and
  whoever comes then is asked to try again. That also counts when somebody breaks off, and no answer may take longer than 15 minutes.

**Parts.** `services/company_export.rs`, `services/package_yaml.rs`, `routes_portability.rs`.

**Decisions.**
- **BF-a** The manifest is what our own reader finds in the files, so both say the same.
- **BF-b** All settings are said. The original leaves out those that are as usual there, and what is usual changes.
- **BF-c** A file of an agent or a skill that has the name of one that begins something, such as another `AGENTS.md`, is left out with a warning. The original exports it, and it
  becomes an agent of its own.
- **BF-d** A skill from GitHub without a fixed commit comes with its files, as nobody could bring it in otherwise.

- **BF-e** An import takes all files of an agent that can be kept here, also those that are no text, up to 5000. The original only takes texts. What stays behind is said in a warning,
  and no longer refuses the whole package.
- **BF-f** What cannot be read of one agent or skill does not stop the export; a warning says so.

**Checks.** In `company_export.rs` a company is exported, brought in and exported again; also in `package_yaml.rs` and `routes_portability.rs`.
