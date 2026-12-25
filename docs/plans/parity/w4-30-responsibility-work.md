# W4-30, W4-08 Work under a responsibility

Status: landed 2026-12-25 (written 2026-12-25). Four operations on `/responsibilities/:id`: `POST file`, `POST unfile`,
`POST delegate`, `GET runs`. TS: `routes/responsibilities.ts`, `routes/responsibility-runs.ts`,
`routes/responsibility-owner.ts`, `services/responsibilities.ts`, `services/responsibility-runs.ts`.

What it is: a person keeps a dashboard of what they are responsible for. Projects, tasks and routines are filed under
a responsibility or moved to another one, an agent gets a task under it, and its page shows what ran for it.

## Threat sketch

- Who: another member, an administrator, an agent of the company that works for somebody else; somebody from another
  company.
- What they want: to read a person's dashboard, or to learn of private tasks by filing them or by looking at runs.
- Way in: the id of a responsibility, a task or a routine; the activity feed; a run that works for a person who never
  asked for it.
- Answer: one check says whose dashboard an actor may see: their own, or that of the person who directed the run. Work
  is filed only when its reader could open it. Runs are shown under the read rule of their task. The feed shows entries
  about dashboards to their owner alone.

## Decisions

- **R-a** Agents read a dashboard only in a run that its person directed, as in TS. Until now every agent of the
  company could read all of them. The local operator has no account: a run is theirs when they wrote what woke it, or
  made its task by hand, which the task remembers (`made_by_operator`). Tasks from a package or an outside message name
  nobody either and are not theirs. Where people sign in there is no local operator.
- **R-b** Agents change nothing here yet. In TS each of their changes for a person is saved as a version that the
  person can take back. Those versions come with W4-22, and the right to file comes with them. Until
  then an agent that takes a responsibility over is not told to file its routine; it tells the person.
- **R-c** A responsibility that stopped being active while somebody gives work to an agent answers 409, and no task is
  made. TS makes it.
- **R-d** When several routines made the same task, a run on it names the one that did so last. TS names any.
- **R-e** Whether an agent can be given work goes by its own status. TS looks at those it reports to as well.
- **R-f** In the activity feed an agent sees no entry about a dashboard, as in TS.
- **R-g** On these routes the responsibility of somebody else is not found. The older routes that change one still
  answer 403.
