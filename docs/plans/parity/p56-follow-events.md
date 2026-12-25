# P56 · Programs follow what happens in channels

Status: landed 2026-12-25 (3509859). Written 2026-12-25. Mode: production. Fourth part of what programs from outside need. TS:
`services/headless-board-event-stream.ts`, `GET /events/wait` and `/events/stream` in `routes/headless-queues-events.ts`.

**Goal.** A program waits for the next thing that happens, or gets all as a stream, and misses nothing when it comes back.

**Threat sketch.** Somebody follows what they may not read, or goes on after they were let go or their key was taken back. A follower that is slow or
forgotten must not hold up the server, its end, or others. A filter that is not understood must not become no filter.

**How.** Whoever follows reads the log from where they were (`Store::events_after`), a few entries at a time, and then only what they may read at that
moment. A bell (`LogBell`) that rings after an entry was saved says when to look again; every 15 seconds they look anyway. Numbers are seen in
their order, as one writes at a time. Addresses: `GET /companies/:id/events/wait` (one entry, or 204 with `X-Paperclip-Cursor`) and
`/events/stream` (`Last-Event-ID` or `after` says from where). Filters: `channel`, `issueId`, `event`, `label`, `mentions`.

**Decisions.**
- **FE-a** Nothing is kept in memory for a follower. In TS entries that come while the log is read are kept there and merged.
- **FE-b** Who they are and what they may read is asked again at each look, so a stream ends soon after its key is taken back. In TS it goes on.
- **FE-c** After a wait without an answer the cursor is the last entry that was looked at, so that the next one does not read them again. In TS it
  is where the wait began.
- **FE-d** Streams end when the server does. Requests of whoever does not read the answer are given up after a minute, so they do not hold it up.
- **FE-e** Labels are those that the entry tells, as each entry tells them. TS looks for older ones elsewhere.
- **FE-f** A filter by schema is refused until there are schemas.
- **FE-h** `Last-Event-ID` wins over `after`, as whoever comes again asks at the same address. In TS `after` wins, and all comes again. The
  first thing in a stream tells its place too.
- **FE-g** An entry of a channel that is gone is shown to nobody.

**Not here.** Entries for answers, changed labels, claims and the rest, which come with what makes them.

**Checks.** Tests in `routes_program_events.rs` and `program_followers.rs`.
