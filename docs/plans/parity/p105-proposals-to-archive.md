# P105 · Proposals to archive

Status: landed 2026-12-26 (ed8c2a9). Written 2026-12-26. Mode: production. **Lane** `lane/p105-proposals-to-archive`, from P104 · **Next** see `HANDOFF.md`

**What it is.** `POST /companies/{id}/decision-archive-proposals`: an agent that tidies up asks a person whether up to 50 things that waited for long can be laid aside. The question is a decision with the answers `archive` and `keep`. `POST /agents/{id}/lifecycle/retry` is answered too.

**How.** `routes_archive_proposals.rs`. Each thing goes into the signed snapshots of the decision as `attention:<kind>:<id>`, with its version and when something last happened to it. On `archive` all are laid aside in one write, or none (`Store::shelve_reviewed`). The agent is woken with the answer.

**Threats.**
- An agent makes a decision look like such a proposal, or has more laid aside than was asked: only the server writes these snapshots, and they are signed.
- Something was laid aside that a person did not see like that: a change since the question refuses all of it (`archive_proposal_stale`).
- An agent proposes what it may not read, or a person agrees to what they may not read: both are checked, at the answer again (`archive_proposal_authority_changed`). A refusal does not say which one it was.

**Decisions.**
- **PA-a** (differs from TS) Waving the question away keeps the things. In TS it takes the first answer without effects, which is `archive`.
- **PA-b** A decision counts as a proposal by its signed snapshots, not by its `metadata`.
- **PA-c** (differs from TS) Agents are set up at once here, so that `lifecycle/retry` always answers 409, as TS does for one that is ready.

**Checks.** `routes_archive_proposals::tests`.
