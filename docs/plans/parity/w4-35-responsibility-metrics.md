# W4-35 What a responsibility is measured by

Status: landed 2026-12-25 (written 2026-12-25). Four routes on `/responsibilities/:id/metrics`: `GET`, `PUT`,
`PATCH|DELETE /:metricId`, `POST /:metricId/readings`. TS: `routes/responsibility-metrics.ts`,
`services/responsibility-metrics.ts`, `services/responsibility-metric-store.ts`,
`packages/shared/src/responsibility-metrics.ts`. Follows W4-30.

What it is: a responsibility has a bar, such as "reply within two days", with one metric. Its readings are kept now, so
that they can be drawn over time. Its owner can set up to two more metrics beside it. While nobody chose any, the page
shows what the work under it says: open tasks, and tasks finished per week. An agent that works under a responsibility
reports readings.

## Threat sketch

- Who: another member, an administrator, an agent that works for somebody else or under nothing here, somebody from
  another company.
- What they want: to read a person's numbers, to make a bar look met or missed, or to learn how many private tasks
  there are.
- Way in: the id of a responsibility, a metric or a reading; the older `PATCH` of a responsibility.
- Answer: only its owner sees and sets metrics, and only an agent in a run that they directed sees them. An agent
  reports what is true now, on an active responsibility that it runs or has work under, and in no run that works for
  somebody else. It never dates back or corrects. Tasks are counted under the read rule of who asks.

## Decisions

- **M-a** Every reading of the bar goes into its history, by whichever way it came. Both change in one transaction. A
  reading that is older than what the bar reads only joins the history.
- **M-b** An agent may report through `PATCH /responsibilities/:id` as well, with `metricCurrent` and nothing else, as
  in TS. In a run that the owner directed it changes more since W4-22, and needs no work under it for that.
- **M-c** A value was checked against the bar as it was. When the bar measures something else by the time it is
  stored, the answer is 409. TS checks a change of the bar again, and stores a reading.
- **M-d** Correcting the newest reading changes what the bar reads only when the bar reads that one. In TS it also
  replaces a newer value from before there was a history, and brings back one that was cleared.
- **M-e** The share of the work that runs on routines is not among the metrics from the work yet. It needs W4-21, and
  comes with it. TS leaves it out too when it is not known.
- **M-f** Work totals, the status sentence and the work summary of a responsibility are not part of this. They come with
  W4-26, which shows them.
- **M-h** An agent that may report but not see the dashboard gets only the reading back from `PATCH`. TS answers with
  the whole responsibility.
- **M-g** The log names the metric that carries the history of the bar in every entry. TS leaves it out for some.
