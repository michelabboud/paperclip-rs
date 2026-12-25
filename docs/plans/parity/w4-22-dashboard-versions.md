# W4-22 The versions of a dashboard

Status: running, written 2026-12-25. This is the first part: `GET /companies/:companyId/responsibility-dashboard/versions`
and `POST /responsibility-dashboard-versions/:id/restore`, and changes that agents make for a person. The second part is
the conversation on a dashboard and the changes proposed in it. TS: `routes/responsibility-dashboard.ts`,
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
