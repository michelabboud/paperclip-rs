# Phase 39 review — DL-C wiring (checkpoint/0.1.41)

Date: 2026-12-11. Base: `checkpoint/0.1.40` (1502 tests enumerated).
Result: **1527 tests enumerated** (coordinator `--list` verified;
full workspace run 1527 passed / 0 failed). No migration
(through 0055), zero new direct dependencies (Cargo.lock +1
edge for the `test-support` self dev-dependency), catalog
286 paths / 375 ops recounted exact (+1 path / +2 ops).

Workflow: 5 research lanes + seams/tests lanes + architect,
then CORE/MC/IU/ER implementation lanes and security +
correctness reviews. CORE landed inside the SRV-MC lane.
Review and gap-fix lanes are independent session-model lanes
(muse-wonder ids still not in this session's catalog). The
recurring script flaw stranded review findings in result
notes again; the coordinator dispositioned inline (recorded
loud, standing mitigation: read the full result index).

## Slice verdicts

- MC manual create — PASS as bounded (E39-10…E39-14).
  Board-gated POST with strict allowlist validation
  (wire `snapshotHash`/`hash`/`commitHash` keys 422
  `unknown field` before scan), pre-scan authorize on
  `{git, repositoryUrl}`, plain scan (no package fallback),
  per-skill authorize against keys minted from a pre-minted
  source id, Insert publish, 201 widened detail. Stored
  hash is always the service-computed one; duplicate
  answers the db unique conflict verbatim (409).
- IU importFromUrl managed arm — PASS as bounded
  (E39-15…E39-20). Fork is managed-vs-legacy, not
  remote-vs-local: github.com URLs and bare 2-seg key-forms
  proceed; skills.sh-shaped, 3-seg, non-github https, and
  single-file `.md` forms keep the loud
  `REMOTE_IMPORT_DEFERRED` 422 (deliberate scope cut).
  Longest-ref probe continues only on `ScanError::NotFound`;
  visible-only dedup with HEAD-match disjunct; union-prev
  selection on Existing; 201 `{imported, warnings}` only,
  imported rebuilt post-publish so unchanged re-imports
  are included.
- ER detail entries widening — PASS as bounded
  (E39-21…E39-23). One async `detail_json` projection
  behind list, settings PATCH return, MC 201 source, and
  the new GET detail; entries are the verbatim db rows
  path-ordered, source-level visibility only (present=false,
  excluded/new, error, and null-skillId rows included).
  GET detail keeps the pinned upstream order: visible-assert
  no-period 404 first, period 404 for removed/absent rows.
  Worker stays link-only (E39-24).

## Reviews

No BLOCKER recorded. One security MEDIUM — probe path
injection (decoded owner/repo interpolated raw into the
probe `api_path` before any charset check, latent behind
the deferred reader) — FIXED inline by the coordinator:
db-charset validation before the probe in
`routes_skills.rs`, with a traversal test (`own%2Fer`,
`%2e%2e`, `re%2Fpo` -> 422, zero rows written). DL-D's
real HTTP client must re-encode/normalize probe segments.
One coordinator gate find (not a review lane): the lanes
registered POST create and GET detail without catalog
rows; the recount gate caught the unchanged 285/373 and
the rows were added inline (286/375).

## Carried LOWs (loud, deferred)

Wire `connectionId` persisted unverified — DL-D must
company-scope grant resolution before trusting it
(confused-deputy risk). `test-support` fakes are `pub`
when the feature is enabled (binary-only crate,
accepted). E39-17 HEAD-match disjunct, E39-18 rescan,
E39-19 union-prev, and MC optional body fields
(`packageMode`, `trackingRef`, `connectionId`,
`excludedFolders`) unexercised at route level
(inspection-verified). Standing: DL-D real adapters
(real GitHubRead HTTP reader replacing the loud deferred
default, git snapshot subprocess, limiter wiring, audit
delegate E37-9), snapshots table + package store,
legacy import arm, `projects[]` widening (E35-6.3),
Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0055.

## Coordinator gates (0.1.41)

fmt `--check` clean; enumeration exactly 1527; full
workspace 1527 passed / 0 failed; affected rerun after
the catalog edit (sources 8, create 7, import 25)
green; clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543);
catalog 286/375 recounted; both smokes PASS;
scenarios 10/10 (both binaries built). Disk: 34-47G
free during gates (other sessions active); hygiene
hold threshold noted — cargo clean after commit per
standing discipline. A `--version` probe leaked a
server on port 3100; stopped by exact pid after
cmdline verification before scenarios.

Dispositions: contract §§8–10. Inventory: §36 addendum.
Next: Phase 40 — DL-D real adapters (GitHubRead HTTP
client with probe re-encoding, git snapshot
subprocess, limiter wiring, audit delegate E37-9);
then connection grants/runtime, chat remainder,
issues families, UI parity last.
