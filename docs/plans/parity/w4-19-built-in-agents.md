# W4-19 Built-in agents

Status: done 2026-12-25 (3f0477a), reviewed; CI green but for the seven stale 0074 pins. Eight operations below `/companies/:companyId/built-in-agents`: `GET` list,
`GET :key/status`, `POST :key/{provision,reconcile,reset}`, `POST :key/routines/:routineKey/{enable,disable,run}`. TS:
`routes/built-in-agents.ts`, `services/built-in-agents.ts`. Follows P16. W4-16 (status cards) and W4-28 (summaries)
need it.

What it is: agents that Paperclip brings along. Four are known: Briefs, Learning, Reflection Coach and Summarizer. The
last two come with instructions, a skill and a routine, which are the same everywhere until somebody changes them. A
company shows for each of these whether it is as delivered, changed, or behind a newer delivery. All of it is off until
an administrator turns on `enableBuiltInAgents`.

## Threat sketch

- Somebody makes an ordinary agent pass for a built-in one to get its rights. What marks one is set by the server
  alone, and is not among the settings that can be sent.
- Setting one up is a way around the approval that new agents need, or around the right to make agents. It takes the
  same right, waits for the same approval, and changing the adapter of one that works is refused while approvals are on.
- A delivery overwrites what somebody wrote into the instructions, the skill or the routine. Only what is still as it
  was delivered is replaced. Putting back what was delivered is asked for by name, by somebody who may change it.
- The list shows settings of agents to people who may not see them. It leaves them out.

## Steps

1. **See.** What marks a built-in agent, where a delivery is recorded, the definitions, `GET` list and status.
2. **Set up.** `provision`, `reconcile`, `reset`, with approvals, rights, instructions, skill and routine. Deep review.
3. **Routines.** `enable`, `disable`, `run`. At the start of the server, those there are brought up to date.

## Decisions

- **B-1. One of a kind per company is a rule of the database**, as in TS since its migration 0192. TS also ends extra
  ones while it lists them, for data from before that rule. There is none here, so that reading changes nothing.
- **B-2. The files are part of the server**, not read from the disk with a copy in the code to fall back on.
- **B-3. None is made by itself**, as in TS now: a new company begins with its own agents only.
- **B-4. A question that waits for an answer is shown only to those who may read the task it is in.** TS names that task
  to everybody in the company. Private tasks are private here too.
- **B-5. Of the metadata, only what makes the agent a built-in one is shown.** TS shows all of it.
- **B-6. `reconcile` is no way around the approval of new agents.** In TS it makes an agent at once. Here one that is not
  there yet waits as it does with `provision`. Changing the adapter or the budget of one that is there also needs
  `agents:configure`, and `reset` the rights to change what it puts back.
- **B-7. What a person decided stays decided.** TS gives an agent its rights again, its name, and its skill whenever it
  brings it up to date, and turns its routine off when a newer one comes. Here rights and skill are given once, the name
  is put back only by `reset`, and a routine that was turned on stays on.
- **B-8. An agent uses the newest version of its skill,** not the one there was when it was set up.
- **B-10. Turning the routine on or running it wakes a paused agent only for somebody who may do that,** which takes the
  right to make agents. In TS the right to assign tasks is enough. At the start of the server nothing comes back that
  somebody removed; `reconcile` brings it.
- **B-11. The chief of a company is not given `agents:configure` and `skills:create` by itself.** TS gives them at every
  start, also after somebody took them away.
- **B-9. The model is not checked against a list.** Rust has no list of models yet.
