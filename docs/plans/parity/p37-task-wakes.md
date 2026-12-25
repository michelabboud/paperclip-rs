# P37 · A task wakes its agent

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production.

**Goal.** What happens to a task starts the agent that works on it, as in the original: nobody has to wake it by hand.

**Why now.** The parity list counted addresses that were missing. The addresses of tasks were there, but creating, giving, moving and
commenting woke nobody; only `POST /agents/{id}/wakeup` did.

**Threat sketch.**
- Someone comments on a private task that they can read only as an administrator, so that a run speaks for them there. The same check as for
  a wake-up by hand holds: then nobody is woken.
- Someone writes a task under the task of another person, or moves theirs on, so that a run does what they wrote in that person's name. When
  a person gives or moves a task, the run speaks for that person, as when they wake the agent by hand. (TS lets it speak for the person of the
  task.)
- Someone closes a task so that a run on another task speaks for them. A run that a closed task starts speaks for the person of its own task,
  never for who closed the other.
- The run of the task above learns of a private part. It is told only which parts there are, not what is in them.
- An agent takes up the closed task of another, or a run without trust does it. Both are refused.
- Agents wake each other or themselves for ever and spend money. What a run does or says on its own task wakes nobody, however it asks for
  it. A run that waits is not joined by a second one, whatever other agents say. The budget and the limit of waiting runs hold as before.

| What happens | Who is woken | Reason |
|---|---|---|
| A task is created with an agent, or given to one | that agent | `issue_assigned` |
| It leaves the backlog; `blocked` or closed becomes `todo`; a person sends `in_review` back to `todo` | its agent | `issue_status_changed` |
| Somebody else comments | its agent, with the comment | `issue_commented` |
| A comment takes a closed or blocked task up again | its agent, with the comment | `issue_reopened_via_comment` |
| The last task it waited for is done | its agent | `issue_blockers_resolved` |
| It is blocked by tasks that are all done | its agent | `issue_blockers_resolved` |
| The last part of it is closed | its agent | `issue_children_completed` |

Never for a closed task, for one in the backlog only when somebody comments, and not when it is given or moved while it waits for another.
Under a pause the wake-up is owed, and made up for when the work goes on.

**Also part of this.**
- `status` when a task is created. Without it: `todo` with an assignee, else `backlog`.
- `reopen` and `resume` on a comment. What a person says on a closed or blocked task of an agent takes it up again without either.
- A run waits while another holds the task it is for. Before, only runs for comments did, and others ended as `checkout_conflict`. Of two that
  are claimed before either holds the task, the second goes back to the queue.
- A run that was woken by one of the above, or by an answer to a card, can work on a task in review, which stays in review.
- A change of a task is made to its end also when whoever asked for it has gone, so that the agent hears of it.

**Decisions.**
- **TW-a** Two blockers that end at once wake an agent once: the key of the wake-up holds which tasks were waited for and when the last was
  done. TS keeps the time a task was blocked for that, which would need a column here.
- **TW-b** A cancelled blocker frees nobody, as in TS: somebody has to say what happens instead.
- **TW-c** The run of a task above gets the ids of its parts, without the titles and last comments that TS sends along.
- **TW-e** Somebody who checks a task out over the API without working on it holds up the runs that wait for it, until they release it or the
  checkout is taken for dead after an hour. Before, those runs were cancelled at once.
- **TW-d** An agent can take up only its own tasks. In TS a manager of the agent can too.
- **TW-f** When somebody closes a task, the run of the task above or of one that waited speaks for the person of that task. It does what is
  written there, which who closed the other has not asked for.

**Not yet.** `comment`, `reopen`, `resume` and `blockedByIssueIds` when a task is changed; `blockedByIssueIds` and labels when it is created;
agents that give tasks to others; `interrupt`; a mention of another agent; what TS tells the task above when a part is stopped; its limit on
runs that change nothing (`issue-rewake-throttle.ts`); the state `in_progress` when a run begins. All are in `BACKLOG.md`.

**Checks.** Tests in `routes_issues.rs`: each row of the table and what wakes nobody, comments that wait for a run, a run in review, who may
take up what.
