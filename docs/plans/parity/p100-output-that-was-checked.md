# P100 · Output that a person checked

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p100-output-that-was-checked`, from P99 · **Next** see `HANDOFF.md`

**What it is.** What an agent without trust writes is kept from other agents: they see a placeholder. Nothing could end that. Now a person who checked it can say so, as in TS (`routes/issues.ts`, `low-trust/promotions`), and what they found stays on the task as a work product.

**Address.** `POST /issues/:id/low-trust/promotions`: `sourceArtifactKind` (`comment`, `document`, `work_product`, `issue`), `sourceArtifactId`, `title`, `summary`. Answers 201 with the work product.

**Threats.**
- An agent vouches for itself or for another one, and so gets text to agents with more rights. Only people may vouch.
- A person vouches for something of another task or company, or of a part that they may not open. It has to belong to the task, and a part has to be readable for them; else 404.
- The text changes while it is checked. What an agent without trust writes later is marked anew.

**Decisions.**
- **CO-a** (differs from TS) Agents get 403, also those with trust. They are shown a placeholder, so they would vouch for what they cannot see.
- **CO-b** (differs from TS) The mark still names the run and the agent that wrote it.
- **CO-c** (differs from TS) A comment that was deleted, and a hidden part, cannot be vouched for.
- **CO-d** A case whose documents were all checked counts as one without output of agents that are not trusted when it is handed over.

**Also** (from the review of P98). Two more reasons for which the server itself ends a run, more acts of people that count, and the same list of acts where channels hand out tasks.

**Checks.** `routes_checked_output.rs`.
