# Phase 36 review — connection writes + scan discovery (checkpoint/0.1.38)

Date: 2026-12-11. Base: `checkpoint/0.1.37` (1418 tests enumerated).
Result: **1431 tests enumerated** (coordinator `--list` verified;
full workspace run 1431 passed / 0 failed). Migration 0054
added (through 0054), +3 ops (catalog 285 paths / 373 ops
recounted exact), zero new dependencies.

Workflow: 12 agents (6 research, architect, DB, SRV, security +
correctness reviews, synthesis). DB lane ran alone first;
reviews are independent session-model lanes (muse-wonder ids
still not in this session's catalog). Gap-fix was skipped a
third time by the script's findings-in-notes blind spot —
both reviews again returned findings only via notes despite
explicit evidence-prefix instructions. The coordinator
recovered them from the result index and fixed inline.

## Slice verdicts

- CW connection writes — PASS as bounded (E36-1…E36-14) with
  two coordinator fixes below. Migration 0054 adds the
  minimal `tool_applications` parent (FK-less alternative
  rejected at pin time), rebuilds `tool_connections` with
  the 16 must-add columns + legacy backfill + indexes
  (8 runtime/credential columns deferred loud).
  `create_tool_connection` is one tx with the verbatim
  duplicate-name Conflict and rollback; update is
  COALESCE-keep with the agentInstructions tri-state;
  archive is soft (status/enabled/refs) with last-sibling
  application auto-archive. Routes are board-only with the
  upstream validation order and the 400/422/409/404 split
  (new `ApiError::BadRequest`); projection widened 6→22
  keys (upstream 31; health/enrichment deferred). DELETE
  returns the bare archived projection (200, idempotent).
  NOT performed, loud: default-grant creation, credential
  binding sync (apply op has no caller), runtime slot,
  removal teardown counts, stored-content deletion,
  Sheets/remote/stdio guards, projectionClass enum,
  class-3 allowlist.
- DL scan/publish discovery — DISCHARGED (summary only,
  contract §10). Substrate sized: schema widening M, scan
  pure core L, GitHubRead auth adapter M-L, git snapshot
  subprocess L, publish tx M-L, create/importFromUrl
  wiring M, package store full L / storage-disabled v1 S.
  Recommended chunking DL-A (trait seam + fake snapshot +
  storage-disabled versions) → DL-B (publish tx) → DL-C
  (create/import wiring) → DL-D (real adapters). No code.

## Reviews

Correctness: COMPLIANT E36-1…E36-14, no BLOCKER; one MEDIUM
(PATCH merged-secret 422 untested) FIXED inline by the
coordinator (foreign-secret rejection case + refs-unchanged
assert). Security: no BLOCKER; body-level existence oracle
on load-before-gate surfaces (cross-company 404 body
`company {id} not found` vs missing `Tool connection not
found`) FIXED inline (masked gate on GET/PATCH/DELETE;
test now asserts the body). Soft-deleted-secret
attachability ACCEPTED loud — upstream `assertSecretRefs`
has no `deleted_at` filter either (parity; latent until a
runtime resolver lands). `deleteStoredContent` ignored is
contract pin E36-10. Lane seed fix for 0054 NOT NULLs
landed in SRV (DB-lane MEDIUM discharged in-lane).

## Carried LOWs (loud, deferred)

Sensitive-key screen exact-match only (upstream parity);
archive sibling queries inherit PK uniqueness; no
`UNIQUE(company_id,name)` (supplied-app duplicate names —
upstream parity via uid); pluginKey empty-string guard
(pin wins); expiresAt string-only (pin); rest_api auto-app
type divergence (pin); GUID accepts 32-hex form; non-JSON
bodies get axum default 400; legacy 0054 backfill
construction-only over an empty table; PG mirror sealed
deferred (through 0054). Standing: DL-A scan/publish
chunk, connection grants/runtime substrates, removal
teardown + stored-content, Blockers A–D, D1, D6, OAuth-AS,
PG proof 0006–0054.

## Coordinator gates (0.1.38)

fmt `--check` clean; enumeration exactly 1431; full workspace
1431 passed / 0 failed; clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only); catalog
285/373 exact; both smokes PASS; scenarios 10/10.

Disk/scenario notes: pre-gate `cargo clean` freed 22.9G; the
suite ended at 1.6G free (100%) but green, and a second clean
preceded clippy. First scenario runs failed S6/S7 (8/10)
because the coordinator's selective rebuild after clean
missed the `paperclipai` CLI binary S6 spawns — coordinator
error, not a regression; 10/10 after building
`paperclip-cli`. Standing rule: after any clean, build BOTH
binaries before scenarios.

Dispositions: contract §11. Inventory: §33 addendum. Next:
Phase 37 — DL-A chunk (scan trait seam + fake snapshot +
storage-disabled versions + entries schema), per §10 sizing.
