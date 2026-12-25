# 0004 — A run gets a folder with its own skills, and is told of them

Date: 2026-12-25. Status: accepted.

## Context

An agent has skills from the library of its company. Each is a folder with a `SKILL.md` that says how to do something.
The original links them into the folders where each program looks: `~/.gemini/skills`, `~/.cursor/skills`,
`~/.claude/skills` and so on. Those belong to the user of the server, so all agents of all companies share them, and what
one agent has shows up in the runs of others. Only Claude Code and Codex get folders of their own there, each in its own
way.

## Decision

Before a run the server writes the skills of its agent to `companies/<company>/agents/<agent>/run-skills/<run>`, and
takes them away when it ends. The run is told in its prompt which ones it has, what each is for, and where its `SKILL.md`
is. Claude Code, Gemini CLI and Kimi are also given the folder as an option, so that they may read it or load the skills
themselves. Which skills a run sees is decided as for a request of that run.

## Alternatives rejected

- **Link them into the home folder, as the original does.** Skills leak between agents and companies, and the server
  changes files of its user.
- **A home folder for each run.** The sign-ins of the programs are in it, and each keeps them in another way.
- **The whole text of each skill in the prompt.** That costs tokens in every run, also for skills it does not need.
- **One folder for all runs of a company.** A run could change what others are told.

## Consequences

It is the same for every program, also for new ones. OpenCode asks before it reads outside the folder of the task, so there the
agent needs `dangerouslySkipPermissions`; its Skills page and the log of the run say so. The list of skills costs some tokens in each run, at most 16 KiB of
text. A session goes on only while the skills are the same, as it remembers what they said.
