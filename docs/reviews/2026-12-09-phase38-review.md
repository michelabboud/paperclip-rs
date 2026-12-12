# Phase 38 review — DL-B publish transaction (checkpoint/0.1.40)

Date: 2026-12-11. Base: `checkpoint/0.1.39` (1476 tests enumerated).
Result: **1502 tests enumerated** (coordinator `--list` verified;
full workspace run 1502 passed / 0 failed). No migration
(through 0055), zero new routes (catalog unchanged, 285 paths /
373 ops recounted exact), zero new dependencies.

Workflow: 12 agents (5 research, architect, DB, SRV, security +
correctness reviews, gap-fix, synthesis). DB lane ran alone
first; reviews are independent session-model lanes (muse-wonder
ids still not in this session's catalog). Gap-fix ran and fixed
all three MEDIUMs with mutation proofs.

## Slice verdicts

- PUB publish transaction — PASS as bounded (E38-1…E38-25).
  One DB op (`publish_skill_source_scan`) owns the whole
  transaction in exact upstream step order: lease/revision
  guard, repository-empty rule, selected-found check,
  per-candidate selected/mint with hash compare, state/trust
  patches, verbatim entries overwrite, removed reconcile,
  source stamp (HEAD/tree/lease-clear/next-sync/failure
  reset), in-tx activity. Rollback is tx abort with zero
  partial writes (mutation-proven). Server
  `skill_publish.rs` owns selection derivation, newSkillKey
  and slug rules, hash computation, inventory omit-rules,
  overlay metadata keys, and warnings. Storage-disabled
  inline versions only; snapshots table, package store,
  and FK hardening deferred loud. Contract correction
  ratified: the `Existing` target variant gained
  `source_id` (pinned snippet was unaddressable).
- HASH — PINNED byte-order, E37-10 CLOSED. ICU-subset
  replication rejected; sha256 over the compact
  `[path, executable, byteLen]` header plus raw file bytes,
  kind excluded (upstream parity), repository second-level
  hash included. Golden vectors V0–V11 pinned in-contract
  (divergent V7/V8/V9/V11 byte values asserted). snapshotHash
  lives only in `source_metadata_json`; no upstream
  fingerprint exists. Standing warning: never point this
  hash at a TS-shared database.

## Reviews

0 BLOCKER from both reviewers. All three MEDIUMs FIXED by
gap-fix with mutation proofs restored: (1) pre-write size
caps in the DB op (candidates ≤10000, markdown ≤100MiB,
inventory ≤10000 files / ≤100MiB, `InvalidData` fields);
(2) dangling `skill_id` now retained per upstream
(contract E38-16 amended); (3) trust-patch arm test added
(synced + trust-change patches trust without minting).
One unresolved carried loud to DL-C: caps `InvalidData`
fields map to `Store(String)` in the service, not
Unprocessable — HTTP disposition belongs to DL-C, with its
must-fix guards (never accept a wire-supplied hash; derive
the publish actor from auth).

## Carried LOWs (loud, deferred)

Invalid-base64 hashes as empty (direct-caller only); kind
excluded from hash (parity); removal UPDATE by id only
(safe by scoped construction); lease None/expiry boundary
pin; empty-string skill error unreachable via scan;
removed-reconcile HashMap order; PG branch sealed
untested; fullName-null overlay serialization;
markdown/key-clash messages unpinned (error variants
pinned). Standing: DL-C create/importFromUrl wiring,
DL-D real adapters (GitHubRead HTTP, git snapshot
subprocess, limiter wiring, audit delegate E37-9),
snapshots table + package store, Blockers A–D, D1, D6,
OAuth-AS, PG proof 0006–0055.

## Coordinator gates (0.1.40)

fmt `--check` clean; enumeration exactly 1502; full workspace
1502 passed / 0 failed; clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only); catalog
285/373 exact; both smokes PASS; scenarios 10/10 (both
binaries built). Disk: hygiene hold honored — no new
coordinator builds until disk recovered past 50G free
(was 68G at gate start); pre-gate `cargo clean` per the
standing lesson.

Dispositions: contract §10. Inventory: §35 addendum. Next:
Phase 39 — DL-C wiring (manual create + importFromUrl arms
over DL-A scan + DL-B publish, with caps→422 mapping,
wire-hash ban, actor-from-auth; detail entries route).
