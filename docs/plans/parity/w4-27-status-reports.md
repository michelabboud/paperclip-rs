# W4-27, W4-09 How a responsibility stands, in words

Status: landed 2026-12-25 (e958a2e), written 2026-12-25. Covers W4-09 (the two reads) as well. Follows W4-22 and W4-35. TS:
`routes/responsibility-status-reports.ts`, `services/responsibility-status-reports.ts`,
`services/responsibility-status-reporter.ts`, `services/responsibility-status-guidance.ts`.

`GET /companies/:companyId/responsibilities/status-reports`, `GET` and `POST /responsibilities/:id/status-report`,
`POST /responsibilities/:id/status-report/request`.

What it is: beside its number, a responsibility has a status that somebody wrote: behind, at risk, on track, or not
known yet, with a line that says why. The agent with the best view of the work writes it, or its person. The person can
ask for an update; that is a small task for the agent, whose prompt holds how the work stands.

## Threat sketch

- Who: another member, an administrator, an agent that works for somebody else, an agent that works under the
  responsibility and is not directed by its person.
- What they want: to read how somebody's responsibilities stand, or to write that in the name of another.
- Way in: the four routes, the task that asks for an update, the prompt of a run.
- Answer: only the person, and an agent whose run they directed, read it. Who else may write gets back what it wrote
  and no more. The author is who calls, never a field. The task is read only by its person and its agent. A prompt
  lists only work that the agent may read for that person.

## Decisions

- **S-a** Tasks for one person have a column `personal_to`, which decides who reads them. It replaces the rule of W4-22
  by origin, and the kinds that follow (W4-26, W4-21) use it.
- **S-b** Whether an update is wanted is found from the open request and the reports, not kept.
- **S-c** One update is asked for at a time. After a report, it can be asked for again while the task is still open.
- **S-d** Unlike TS, an agent that may write but does not see the dashboard does not get the other reports in the
  answer.
- **S-e** Unlike TS, the reminder on other work is given only in runs that the person of the responsibility directed.
  Otherwise its title would be in the prompt of work for somebody else, or of work that only falls to that person
  because nobody else is named. Who works on it in the open can still say there what it wrote, as in TS.
- **S-e2** Unlike TS, an agent without standard trust is not told how the work stands, as it could not write a status either.
- **S-f** Who reports is found as in TS: the most work, then the last change, then who runs it, then the oldest; else
  the top of the organization. An agent whose managers are gone, missing or in a circle takes no work. The agent for a
  new conversation about a dashboard is found the same way now.
