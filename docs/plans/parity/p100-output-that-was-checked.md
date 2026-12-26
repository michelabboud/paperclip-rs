# P100 · Output that a person checked

Status: landed 2026-12-26 (fea060a). Written 2026-12-26. Mode: production. **Lane** `lane/p100-output-that-was-checked`, from P99 · **Next** see `HANDOFF.md`

**What it is.** What an agent without trust writes is kept from other agents: they see a placeholder. Nothing could end that. Now a person who checked it can say so, as in TS (`routes/issues.ts`, `low-trust/promotions`), and what they found stays on the task as a work product.

**Address.** `POST /issues/:id/low-trust/promotions`: `sourceArtifactKind` (`comment`, `document`, `work_product`, `issue`), `sourceArtifactId`, `title`, `summary`, and maybe `sourceUpdatedAt` (not in TS). Answers 201 with the work product.

**Threats.**
- An agent vouches for itself or for another one, and so gets text to agents with more rights. Only people may vouch.
- A person vouches for something of another task or company, or of a part that they may not open. It has to belong to the task, and a part has to be readable for them; else 404.
- The text changes while it is checked. What an agent without trust writes later is marked anew, on a work product and in the title, description, labels or data of a task too. Whoever vouches can say when what they read was last changed (`sourceUpdatedAt`); 409 when it was changed since.

**Decisions.**
- **CO-a** (differs from TS) Agents get 403, also those with trust. They are shown a placeholder, so they would vouch for what they cannot see.
- **CO-b** (differs from TS) The mark still names the run and the agent that wrote it.
- **CO-c** (differs from TS) A comment that was deleted, and a hidden part, cannot be vouched for.
- **CO-d** Documents of a case that were checked do not count as output without trust when the case is handed over. An agent without trust that wrote in the case still does.
- **CO-e** (differs from TS, where files have no mark) The files of a comment and of a work product are vouched for with it. Those of a document or task are not.
- **CO-f** A fast answer to a comment that was checked has no mark: nobody checked the answer.

**Also** (from the review of P98). Two more reasons for which the server itself ends a run, more acts of people that count, and the same list of acts where channels hand out tasks.

**Checks.** `routes_checked_output.rs`.
