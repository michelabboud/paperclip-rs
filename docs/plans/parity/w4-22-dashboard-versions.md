# W4-22 The versions of a dashboard

Status: landed 2026-12-25 (43065e8, 9252c94), written 2026-12-25. This is the first part: `GET /companies/:companyId/responsibility-dashboard/versions`
and `POST /responsibility-dashboard-versions/:id/restore`, and changes that agents make for a person. The second part is
the conversation on a dashboard and the changes proposed in it; it has its own section below. TS: `routes/responsibility-dashboard.ts`,
`services/responsibility-dashboard-versions.ts`, `services/responsibility-agent-changes.ts`. Follows W4-30 and W4-35.

What it is: an agent that a person asks to do so changes their dashboard: responsibilities, areas, and the work filed
under them. Each such change is saved as a version, with what was there before. The person sees the list, and puts
back any of the last 30.

## Threat sketch

- Who: another member, an administrator, an agent in a run that this person did not direct, somebody from another
  company.
- What they want: to change what a person is responsible for, to read what it was, or to delete it for good.
- Way in: the older routes that change a responsibility or an area, which agents may use now; the id of a version.
- Answer: an agent changes only the dashboard of the person who directed its run, by the check of W4-30. It deletes
  only when that person accepted a card, posted by this agent, that names exactly this responsibility or area. A
  version is shown to its owner and to such an agent, without what it holds; only its owner puts it back, and for
  others it is not found.

## Decisions

- **V-a** The change and its two versions are one transaction. When one of them fails, nothing changed.
- **V-b** A version is compared with the newest one by what it holds, not by a hash. There are no older formats to read.
- **V-c** A version holds all areas that are not archived, those in use, and those that the change touched.
- **V-d** Putting back never deletes: what is there since is let go, and areas that are left empty are archived. The
  restore is a version too. Bars, metrics and readings stay as they are, as in TS; what was deleted comes back without
  them.
- **V-e** Skills that the person cannot see now are neither filed nor taken out by a restore. Agents that are gone are
  not put back.
- **V-f** Changes that a person makes by hand are saved when an agent changes something next, or when they open the
  list.
- **V-g** The local operator, who has no account, can confirm a deletion too.
- **V-h** Giving an agent a task under a responsibility stays with people.
- **V-i** `areaTitle` works on the older routes now: it takes the area with this title, or makes one.
- **V-j** When a version was pushed out while it was put back, the new version does not name it.
- **V-k** Unlike TS, a card that was accepted before a responsibility was made again does not delete it another time,
  and a deleted area is not swapped for one that only holds its name until it is put back itself.
- **V-l** Unlike TS, a deletion by an agent saves a version and names it, like its other changes.
- **V-m** A restore files projects, tasks and routines as they were, also those that the person cannot read now. The
  reading routes still hide them.
- **V-n** A reading by an agent names a person in the log only when that person directed the run. TS names the owner
  also when the run only works for them.

# Second part: the conversation

`GET /companies/:companyId/responsibility-dashboard`, `POST .../responsibility-dashboard/conversation`,
`POST /issues/:id/dashboard-changes` and its `/:interactionId/accept` and `/decline`. TS:
`services/responsibility-dashboard.ts`, `-guidance.ts`, `-interview.ts`.

What it is: a person opens a task with an agent about their dashboard. The agent asks, reads what is there, and
proposes a list of changes on a card. Nothing changes until the person accepts; they may drop some of the changes. What
they accept is saved as a version, so it can be put back.

## Threat sketch

- Who: another member, an administrator, an agent that works for somebody else, the agent of the conversation itself.
- What they want: to read what a person told the agent, to change the dashboard in their name, to slip in a change that
  the person did not see.
- Way in: the task and its cards, the five routes, the older routes that settle cards.
- Answer: the task is read only by its person and by an agent that works for them, not by administrators. Only its agent
  proposes and only its person accepts; to others the task is not found. The card holds what is shown. When a
  sentence or a name that it changes is not the one shown any more, or an area that goes holds more than the card names,
  nothing is done. The older routes do not create, accept or reject this kind of card. They withdraw and dismiss it for
  those who may read the task, which changes nothing on the dashboard.

## Decisions

- **T-a** One conversation is open per person. Beginning again answers with the one that is open, or whose proposal
  waits, whatever mode or agent was asked for.
- **T-b** A new proposal replaces the one that waits, in the same transaction.
- **T-c** Accepting is all or nothing: the changes, the versions before and after, and the card are one transaction.
- **T-d** A change that is filed under a new area cannot be kept without it.
- **T-e** The card of a conversation that is done still waits; that of a cancelled one does not.
- **T-f** For a first dashboard the agent is not woken, as the questions come first. For a change it is.
- **T-g** The guidance is written into the prompt of every run, from the dashboard as it is then. When it cannot be
  read, the run goes on without it, and the log says so.
- **T-h** The conversations of the local operator are kept under `local-board`, the id that they read by everywhere.
- **T-j** Answers to a card of questions wake the agent now, in all tasks, as TS does. What was answered in this
  conversation is written into the guidance. TS sends the answers with the wake.
- **T-k** An agent of the same person in another task sees the proposal that waits when it reads the dashboard, as in TS.
- **T-i** Other kinds of personal conversation (a responsibility, a status report, an automation) come with their own
  features, and need the same rule for who reads them.
