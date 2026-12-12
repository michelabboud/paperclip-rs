# Phase 37 review — DL-A scan core + entries schema (checkpoint/0.1.39)

Date: 2026-12-11. Base: `checkpoint/0.1.38` (1431 tests enumerated).
Result: **1476 tests enumerated** (coordinator `--list` verified;
full workspace run 1476 passed / 0 failed). Migration 0055
added (through 0055), zero new routes (catalog unchanged, 285
paths / 373 ops recounted exact), one dependency EDGE added
(`async-trait` direct for paperclip-server; crate already in
tree via adapters, Cargo.lock +1 line, zero new crates).

Workflow: 13 agents (6 research, architect, DB, SCAN, security
+ correctness reviews, gap-fix, synthesis). DB lane ran alone
first; reviews are independent session-model lanes
(muse-wonder ids still not in this session's catalog).
Gap-fix ran for the security MEDIUMs; the correctness
MEDIUMs never reached it (script read only security findings
into the gap-fix input) and were fixed inline by the
coordinator — recorded loud.

## Slice verdicts

- SCAN — PASS after gap-fix (E37-1…E37-8/E37-11/E37-12).
  `GitHubRead` + `GitSkillSnapshot` traits and the pure scan
  core (ref resolution to immutable commit, root grouping,
  nearest-root ownership, 1000/10000/100MiB/1MiB limits with
  verbatim messages, typed repository-exceeds fallback,
  repo-mode unsafe omission, release-once lifecycle), the
  inspect port, classify port, and the limiter pure port
  landed in `services/skill_scan.rs` — 40 tests, fakes only,
  zero network/git/process. Recorded divergences: byte-order
  roots vs upstream localeCompare (E37-10, DL-B), frontmatter
  scalar subset (E37-8), no snapshot/resolved sha equality
  check (upstream parity; DL-D must enforce), additive
  `has_read_blobs()` trait method.
- SCHEMA — PASS after gap-fix (E37-13…E37-16). Migration
  0055: `company_skill_source_entries` (inspection_json,
  selection CHECK, UNIQUE(source_id,path), cascades),
  5 versions columns as plain TEXT no-FK (snapshots table
  deferred), created-index swap, 2 source partial uniques.
  Entries ops (list/upsert) + `set_skill_version_package`
  landed; parser gained case-preserved `full_name`.
  Ledger bumps 54→55 mechanical, plus a phase35 seed
  derivation fix so distinct seeds survive the new partial
  uniques — ratified same class. Route `entries:[]`
  unchanged (E37-16; DL-C wires it).

## Reviews

Security: no BLOCKER. Both MEDIUMs FIXED by gap-fix with
failing-without tests: (1) batch-prefetch 1MiB-actual bypass
(insert filters + trait-default drop + cache-hit check);
(2) entries upsert never verified `skill_id` belongs to the
company (now SELECT-scoped, atomic reject). Correctness: no
BLOCKER; two MEDIUMs the gap-fix lane never received —
inline-code prefix case-sensitivity vs upstream `/i`, and
frontmatter dup-key first-wins / trailing-comment /
non-string scalars — FIXED inline by the coordinator
(case-insensitive prefixes, last-wins, comment strip,
YAML non-string guard) with a parity test. Coordinator also
fixed 9 clippy errors in the SCAN lane's code (8 machine
suggestions + 1 test type alias); behavior-identical,
skill_scan tests rerun green. Second coordinator-side
clippy cleanup in two phases.

## Carried LOWs (loud, deferred)

Entries cloned before count cap (upstream parity);
size=None skips pre-allocation gate (DL-D must supply
sizes); snapshot-sha acceptance (DL-D MUST enforce
equality); inspect fence/malformed-% edges fail-visible;
store upsert length caps absent (scan asserts pre-write);
invalid legacy base64 reads empty (DL-B input discipline);
UTF-16 length parity on astral paths; inspect index-cap
swallow (unreachable in scan flow). Standing: DL-B publish
tx + snapshotHash ICU decision (E37-10 BLOCKED, needs
golden vectors), DL-C create/import wiring (E35-12/E35-13),
DL-D real adapters (GitHubRead HTTP, git snapshot
subprocess, limiter wiring, audit delegate E37-9),
Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0055.

## Coordinator gates (0.1.39)

fmt `--check` clean; enumeration exactly 1476; full workspace
1476 passed / 0 failed; clippy `-D warnings` clean (after
coordinator fixes); audit 0 vulnerabilities (1 allowed
chrono RUSTSEC-2026-0543); Cargo.lock version + one
dep-edge line; catalog 285/373 exact; both smokes PASS;
scenarios 10/10 (both binaries built). Disk: pre-gate clean
per the standing lesson; suite ended at 4.4G free, green.

Dispositions: contract §9. Inventory: §34 addendum. Next:
Phase 38 — DL-B publish transaction (entries/versions/
stamp writes over the DL-A scan result, storage-disabled
inline versions first; snapshotHash ICU decision pinned
with golden vectors before any hash stamping).
