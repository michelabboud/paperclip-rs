# P17 b — The skills of an agent

Status: running, written 2026-12-25. TS: `routes/agents.ts` (`/agents/:id/skills`, `/skills/sync`),
`adapter-utils/src/server-utils.ts`, `services/company-skills.ts` (runtime entries). Mode: production.

Threat sketch: who may choose the skills of an agent can have it run anything, as with its command → the same right,
`agents:configure`, and people only. A skill of a private project must not reach a run that may not read the project →
the library is read as the run itself, also when its task may only read what is open to all. A skill tells of itself in
the prompt → one line, with a limit, so that it cannot add lines of the server. File names of a skill come from
elsewhere → written below the folder of the run without following links. A run could change a skill for others → each has
its own copy.

## What is built

1. `services/agent_skills.rs`: which skills the settings name (`paperclipSkillSync`), found by key, id or a short name
   that only one has; adding, taking away, replacing.
2. `GET /api/agents/{id}/skills`, `POST /api/agents/{id}/skills/sync`, and `desiredSkills` for a new agent.
3. `services/run_skills.rs`: the skills of a run, see [ADR 0004](../../adr/0004-skills-of-a-run.md).

## What differs from TS

- **SK-a** How a run gets its skills: ADR 0004. So all adapters that run here are `ephemeral`, and no entry has a path.
- **SK-b** A skill is what the library shows: its newest version, or its text when it has none. TS reads the folder of a
  local skill anew each time.
- **SK-c** The answer names the skills in the home folder of the server (Claude Code) to administrators only.
- **SK-d** One that cannot be had is left out of a run with a warning. TS does the same, but fails a run whose task names
  a skill; tasks that name skills are not ported.
- **SK-e** When somebody else changed the settings meanwhile, the change is made again on those. TS overwrites them.

Left for later: the skills that come with Paperclip in the library of each company, skills of connected apps in runs,
skills that a task or comment names, skills of connectors (Slack, AgentMail).

Tests: `services/agent_skills.rs`, `services/run_skills.rs`, `routes_agent_skills.rs`, `services/heartbeat.rs`
(`a_run_has_the_skills_of_its_agent`).

**After the review.** What runs leave behind is looked for at all agents every few minutes, not only when the agent runs again. The activity
feed says how many skills were chosen, not which. A name that several skills have can be taken away. Who may not change an agent that reads
files of the host may not choose its skills either. The skills of a run may have 256 MiB together. A skill that was imported from a folder has
only its `SKILL.md`, so what it refers to is missing without a word. Only people may choose skills; in TS agents with the right may too.
