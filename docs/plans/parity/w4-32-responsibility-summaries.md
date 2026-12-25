# W4-32 How a responsibility stands, and its two paragraphs

Status: landed 2026-12-25 (fc6d219), written 2026-12-25. Follows W4-23 (the calls), W4-30 and W4-35. TS: `services/responsibilities.ts`,
`services/responsibility-summaries.ts`, `services/responsibility-summary-generator.ts`, `routes/responsibilities.ts`.

Part 1: the roll-up that `GET /companies/:companyId/responsibilities` and `GET /responsibilities/:id` were missing. No plan
had it. Part 2: `GET /companies/:companyId/responsibilities/summary` and `GET /responsibilities/:id/summary`.

## Outcome

- The dashboard says for each responsibility how it stands, what its work says (late projects, blocked tasks, routines that
  failed, who has open tasks) and the numbers behind that. It has totals in which nothing counts twice, numbers for each
  area, and the work that is under nothing.
- The page of one also lists its projects with their progress, its first 200 tasks and its routines with their last run.
- Both have a paragraph made of these facts. When the company has short texts by a model on (W4-23), that writes them anew.

## Threat sketch

- What: titles of private tasks and names of private projects; in part 2 the money of the company and the key of a
  shared connection.
- Who: the owner of a dashboard, or an agent in a run for that person, who may not open all that is filed there.
- Way in: names, but also counts, a day or a sentence about something that they cannot open.
- Answer: every query takes the rule of who may read a task or a project, also for counts. A summary is kept apart for each
  reader's own facts.

## Decisions

- **F-a** A routine in a project that the reader cannot open is left out, as in W4-21. TS names it.
- **F-b** A task whose project the reader cannot open is listed without that project, as everywhere in this port. That it
  is there through some project is still said.
- **F-c** The tasks of a project are listed open ones first before the list is cut at 200. TS cuts first by the last change,
  so that it can leave out open tasks.
- **F-d** An area is shown while it is active or something is filed there. This port showed every proposed one, TS does not.
- **F-e** Days are days in UTC.
- **F-f** A text by a model is kept in this server only and is gone when it stops, as in TS. It is shown while the facts are
  the same, and up to six hours longer while its statuses and numbers still hold and all that it can name is still there.
  TS shows such an older text to whoever may see the dashboard. Here it is only for who has the same rights as the one it
  was written for, as it can say counts.
- **F-g** Only a person who looks at it makes a model write, at most once a minute for each summary, and ten minutes after a
  failure. A key that may only read does not, which TS allows.
- **F-h** A server that wants no key can write here too. TS wants one.
- **F-i** What a model wrote is refused when it has lists, links, marks of a format, mentions of all, or is too long. Its cost
  is booked all the same.
- **F-j** When only proposed responsibilities wait, the text counts all that are not named; the original counts only the
  five names that it kept.
- Skills and artifacts in the page of one (`skillsFor`, `artifactsFor`) are not here yet; see `BACKLOG.md`.

Tests: `routes_responsibility.rs` (`rollup_tests`), `routes_responsibility_summaries.rs`,
`services/responsibility_rollup.rs`, `services/summary_facts.rs`, `services/summary_text.rs`.
