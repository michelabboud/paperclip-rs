# P17 c · The skills that come with Paperclip

Status: running. Written 2026-12-25. Mode: production. Follows P17 b. TS: `ensureBundledSkills` in `services/company-skills.ts`,
`defaultRoleSkillSelections` in `routes/agents.ts`.

**Goal.** Agents know how to work with this server, as in the original: each company has the skills that come with Paperclip, and leading
agents begin with those that their instructions speak of.

**Threat sketch.** Every agent reads these in each run, so whoever changes one steers all agents of a company. They are read-only for
everybody, nothing else can be imported under their keys, and what is found there with another text is replaced by a new version.

**What is built.**
- The texts are part of the server (`assets/built-in-skills`, unchanged from the original, MIT, see its `NOTICE.md`).
- `services/built_in_skills.rs` gives each company what it lacks: when the server starts, when a company is made, and every five minutes.
- A new CEO has five of them, the first agent of a company also `first-task`, when their adapter reads skills.
- A description over several lines (`>` or `|`) is read as one, also in skills from repositories. It was shown as `>` before.

**Decisions.**
- **BS-a** TS never changes one that a company has. Here a newer server brings a new version, since the text tells how to call that server.
- **BS-b** `slack` and `agentmail` stay out until their connectors are there, as nothing in them would work.
- **BS-c** They cannot be deleted. In TS they come back when the library is read next.
- **BS-d** The older releases of the `paperclip` skill (V0, V7), which TS offers to choose, are left out: they tell of an older server.

**Not yet.** The texts name some addresses that are not here: handing over cases, `schemas`, `kv-labels` of a task, resolving a card from a
comment, checking a monitor now. An agent gets 404 there (BACKLOG).

**Found by the review.** Forking a skill took the version of the skill that was forked, any skill and not only these. Migration 0161 gives such
skills their last version back. The description of a built-in skill can no longer be changed, and what differs from the server's is replaced.

**Checks.** Tests in `services/built_in_skills.rs` (each file is part of a skill; given once; replaced when changed), `routes_skills.rs`
(read-only), `routes_agent_file_edits.rs` (what a new agent has), `services/skill_scan.rs` (long descriptions).
