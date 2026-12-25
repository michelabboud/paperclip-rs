# P84 · Skills of a package, and which agent has which

Status: running. Written 2026-12-25. Mode: production. **Lane** `lane/p84-skills-of-packages`, from P83 · **Next** an export that is a package itself

**What it is.** The agents of a package came without their skills. Now its skills come into the library of the company, and each agent has those that the package gives it. TS:
`importPackageFiles` in `services/company-skills.ts` and `desiredSkillRefMap` in `services/company-portability.ts`.

| Of a package | Becomes |
|---|---|
| A folder with a `SKILL.md` | A skill with one version that has all files below it |
| `skills` of an agent | What the settings of the agent name, under the keys that the skills have here |
| A skill whose key or name is taken | One with another name, or with `skip` the one that is there |
| A skill of Paperclip | The one of this server |

Skills come when skills or agents are asked for, as in the original. The preview decides all of this, and the import does the same.

**Threats.** The package comes from somebody else, and agents do what skills say.
- A skill says that it is one of Paperclip, that somebody checked it, or that it belongs to a project. Keys of Paperclip are only taken from this server, and of where a skill is
  from only what a package can know is kept.
- A skill from the internet brings scripts, or changes later. Those with scripts, and those of GitHub without a fixed commit, stop the import as in the original.
- Somebody brings in what the rules of the company forbid. These rules are asked for each source, and what they do not allow is left out.
- Somebody learns of skills of a project that they may not see. The new one gets another name, and nothing is said of the other.
- A small package becomes a lot, as a skill also has the files of skills below it. All together are at most twice the size of the package and 64 MB, and one skill 100 MB and
  10,000 files.
- A file name leads out of the folder of a run. Such a skill is left out.

**Parts.** `services/imported_skills.rs`, db `imported_skills.rs`, `routes_portability.rs`.

**Decisions.**
- **BE-a** Files that are no text come along too. The original leaves them out without saying so, and the skill then names files that are not there.
- **BE-b** The rules for skills of the company count for imports. The original does not ask them.
- **BE-c** A skill with a key of Paperclip that this server does not have is left out and the preview says so. The original refuses the package, or takes it when it says to be from
  Paperclip.
- **BE-d** A name that two skills of the package have leads to neither. The original takes the last one.

**Checks.** In `imported_skills.rs`, and `agents_come_with_their_skills` in `routes_company_import.rs`.
