# Phase 28 review — provenance consumers + compensation (checkpoint/0.1.30)

Date: 2026-12-09. Base: `checkpoint/0.1.29` (1298 tests enumerated).
Result: **1305 tests enumerated** (coordinator `--list` verified;
full workspace run 1304 passed + 1 isolated-green timing flake,
0 regressions). Zero new routes (catalog unchanged 279/364),
zero new migrations (through 0050), zero new dependencies.

Workflow: 11 agents (2 verify, architect, DB, T1, SRV-P2,
INT, security + correctness reviews, gap-fix, synthesis).
Reviews ran as independent session-model lanes (muse-wonder
ids still not in this session's catalog — Phase-21…27
precedent). Coordinator note on process: the T1 lane BLOCKED
correctly — it ran parallel to DB and its E28-9 prerequisite
op did not exist yet (lane-ordering flaw in the workflow
script, mine). Reviews caught the absence (correctness
BLOCKER + security MEDIUM); gap-fix implemented T1 on the
landed DB prerequisite. INT's 1303 snapshot predates T1;
coordinator gates below are the first full run of the final
tree.

## Slice verdicts

- P2 provenance consumers — PASS as pinned (E28-5/E28-6/
  E28-7). Fork inherits `access_source_id` verbatim
  copy-through in-tx (retain clone/re-scope and the 409
  fork CAS NOT ported — deferred with the producer family;
  divergence inert while producers are deferred). Exactly
  two public_link 403 guards shipped verbatim (`Project
  skills cannot be published through a public link.`):
  PATCH before scope parsing, fork before the generic 422.
  The create-side guard has no Rust correspondence (no
  `forkedFromSkillId` allowlist) — recorded loud, nothing
  faked. Unrestricted public_link still falls through to
  the standing 422 (upstream parity). Import carry:
  frontmatter `metadata.accessSourceId` stamps via widened
  upsert (COALESCE preserve on conflict; no existence
  validation, upstream parity; blank⇒preserve micro-
  divergence recorded).
- T1 sync-failure compensation — PASS via gap-fix
  (E28-8/E28-9/E28-10). One new bounded read op
  (`list_agent_user_secret_declarations`; the §1 premise
  that a for-target list existed was falsified pre-lane and
  amended). Create: terminate → purge plain → purge user,
  both sets on both failure branches, every step attempted
  (swallowed terminate removed on this path). Patch:
  pre-write dual snapshot; restore-both ONLY on second-sync
  failure; agent keeps new config (E24-2). Chain success ⇒
  original sync error; any step failure ⇒ loud 500
  (`ApiError::internal`). Both regression tests
  mutation-proved both directions. Parity record (E28-10):
  upstream is atomic via caller transactions; Rust
  compensation is best-effort convergence — shared-tx
  stays deferred loud, E24-2/E25-11 narrowed not discharged.
  Hire-approval path untouched (recorded).

## Reviews and gap-fix

- Correctness BLOCKER-1 + security MEDIUM: T1 absent
  (secret-binding residue on terminated agents). FIXED by
  gap-fix at root (compensation + E28-9 caller + 2 tests).
- P2 evidence accepted by both reviews with no changes.

## Carried LOWs (loud, deferred)

Fork guard tests requested scope only (effective-scope
guard rides the public_link substrate); verbatim inherit
(E28-5 accepted); unvalidated claimed accessSourceId on
import (upstream parity, fail-closed today); store subset
op unguarded (sole caller is the guarded PATCH);
guard-vs-validation precedence on doubly-invalid input;
non-string sharingScope laxity (pre-existing); `''` retain
micro-divergence. Evidence gap (recorded): the
compensation-failure⇒500 surface has no runtime test — no
deterministic in-request fault seam exists; inspection
coverage only. Standing: shared-tx, producers/decideReads,
connection arm (E24-8), Blockers A–D, D1, D6, OAuth-AS,
PG proof 0006–0050, skills remote arms (SSRF).

## Coordinator gates (0.1.30)

fmt `--check` clean; enumeration exactly 1305; full workspace
1304 passed (sole failure `expired_ticket_closes_at_hello`
in runner_spike — timing flake under full-suite load,
isolated rerun green; file untouched this phase; gemini
flake absent); clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only); both smokes
PASS; scenarios 10/10.

Dispositions: contract §13. Inventory: §25 addendum. Next:
Phase 29 — smaller chunk per BACKLOG.
