# P96 · Messages that are heard at once

Status: landed 2026-12-26 (729c5a5). Written 2026-12-26. Mode: production. **Lane** `lane/p96-messages-at-once`, from P95 · **Next** the addresses that are still missing (recovery actions)

**What it is.** What a person says while an agent works waits for the end of that run. The page has a button to stop the run, so that it is heard at once; its address answers 404 here. TS: `routes/issues.ts` (`queued-comments/interrupt`, `…/steer`, `context/compact`), `services/context-compaction.ts`.

**Addresses.**
- `POST /issues/:id/queued-comments/interrupt` with `queueId`, `revision` and `targetRunId`: stops the run and answers with the queue as it is then. 409 when the messages or the run are not those that were seen, or no run of the same agent is before them.
- `POST /issues/:id/queued-comments/:commentId/steer` and `POST /issues/:id/context/compact`: only the native runner of TS can do these. For all other agents TS refuses, and so do we, after the same checks.

**How.** The queue is checked and the run stopped in one transaction, with the lock under which the next run begins. The waiting run is there already and is next.

**Threats.**
- Somebody stops the run of a private task or chat. The same rule as for a comment with `interrupt`; a chat only by whose it is.
- A click stops the wrong run, as the one that was seen ended meanwhile. See above.
- The next run speaks for whoever clicked. It speaks for who wrote the messages, as before.

**Decisions.**
- **MA-a** (differs from TS) For whom the next run speaks is decided by who wrote the messages, not by who clicked.

**Checks.** `routes_queued_comments.rs`.
