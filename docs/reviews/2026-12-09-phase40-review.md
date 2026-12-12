# Phase 40 review — DL-D real adapters (checkpoint/0.1.42)

Date: 2026-12-12. Base: `checkpoint/0.1.41` (1527 tests enumerated).
Result: **1578 tests enumerated** (coordinator `--list` verified;
full workspace run 1564 passed + 1 load flake isolated-green).
No migration (through 0055), zero new routes (catalog unchanged,
286 paths / 375 ops recounted exact), zero new dependencies
(Cargo.lock version lines only).

Workflow: 4 research lanes + architect + parallel HTTP/git
implementation lanes + wiring + security/correctness reviews +
gap-fix + synthesis. Review/gap-fix lanes are independent
session-model lanes (muse-wonder ids still not in this
session's catalog). Findings again stranded partly in result
notes; the coordinator dispositioned inline from the full
report index (standing mitigation).

## Slice verdicts

- HC HTTP reader + audit — PASS as bounded (E40-1..6, E40-15).
  `HttpGitHubRead` joins the operator-configured base with
  per-segment decode-then-encode, rejects bad owner/repo
  charsets and dot segments with zero requests, maps
  statuses upstream-faithfully (404 only to `NotFound`,
  limited to `TooManyRequests` with retry-after/reset/date
  parsing), caps bodies, and never logs the token. The
  audit is a real in-memory port (research proved no HTTP
  delegate exists upstream; the temp-dir round-trip is
  not replicated). `connection_id`/`grant_id` stay None.
- GS git snapshot — PASS as bounded (E40-7..12). Bare init,
  `check-ref-format`, one shallow hardened fetch, rev-parse,
  `ls-tree`, `cat-file` blob/batch — no clone/checkout ever.
  RAII 0700 temp dir, 180s TERM-to-KILL group discipline,
  128MiB download and 32MiB tree caps, stderr classified
  never forwarded. Uncached v1: upstream's 10-minute/4-entry
  snapshot cache is deferred whole (recorded divergence).
- Limiter (E40-13/14) — PASS as bounded interim, BLOCKED
  for true fairness. Charging/permit semantics match the
  pure port, but per-(company,caller) keys cannot be
  derived through the current trait/channel; sentinel keys
  are pinned honestly until a trait extension lands.
- Wiring (E40-16) — PASS as bounded. Production readers
  install in `AppState::new` from `PAPERCLIP_GITHUB_API_BASE_URL`
  / `PAPERCLIP_GITHUB_TOKEN`; the deferred bundle remains
  for tests, which now assign it explicitly (zero-network
  preserved; one fallout test caught a real api.github.com
  call and was fixed lane-side).

## Reviews

Security: 0 BLOCKER, 0 MEDIUM, 4 LOW. Correctness: F1 MEDIUM
(`with_scan` future-drop wedged the limiter slot) + F2/F3
LOW. Gap-fix fixed F1 (RAII guard), F2 (bounded pump joins),
temp-dir chmod, and Config Debug redaction — all
mutation-proven. The Phase 39 probe-encoding MEDIUM was
confirmed fixed at both the route gate and the HTTP layer.

## Parallel hexe lanes (owner-directed)

Per owner instruction, independent `gpt-6.2-sol` hexe lanes
ran in parallel on subscription profiles only (`ari-sol`);
the single API-billed dispatch was stopped on owner
instruction before producing anything (zero harvest).
Security lane (exit 0): four fixes harvested after
coordinator diff review — probe repo/ref validation
(incl. malformed `.git`), exact commit-integrity check
before snapshot reads, fixed reader diagnostic messages
(no client/log disclosure), probe bounds (64KiB URL,
255-char refs, port rejection). Its lib.rs doc hunk was
superseded by E40-16 wording and excluded. Correctness
lane: hexe finalization failed (exit 9, receipt
unconfirmed, child process itself code 0); the worktree
was identified by elimination and harvested only after
full coordinator review — explicit-null rejection for
optional create fields, npx slug normalization aligned
with candidate names, repo-mode re-inspection entrypoint
errors, and tests discharging the Phase 39 carried LOWs
(E39-17 HEAD-match, E39-18 rescan, E39-19 union-prev,
slash-ref probe, MC optional fields). Its probe
strip-then-validate hunk was subsumed by the security
validator; coordinator aligned its test sha and the
deferred-reader setup to the merged semantics.

## Carried LOWs (loud, deferred)

E40-13 per-(company,caller) limiter keys BLOCKED (trait
extension follow-up). Snapshot cache deferred. F3:
retry-after parse-failure fallthrough diverges from
upstream but matches pinned E40-5. Operator-only http
base URL accepted-risk per E40-1. Mid-run cancel/timeout/
cap kill paths implemented but only pre-cancelled is
fixture-tested. E40-11 batch-error wording collapses
upstream's distinct strings (contract verbatim). Audit
deep pattern fidelity was panic-skim + tests only in
workflow review (hexe security lane found no additional
audit defect). Standing: per-connection grant resolution
(wire `connectionId` still persisted unverified),
worker publish swap-in (E39-24), snapshots table/package
store, legacy import arm, `projects[]` (E35-6.3),
Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0055.

## Coordinator gates (0.1.42)

fmt `--check` clean; enumeration exactly 1578; full
workspace 1564 passed + 1 cursor_cloud load flake
(isolated-green); targeted clippy (server+db)
`-D warnings` clean — coordinator ran targeted rather
than workspace clippy under hygiene #4 (workspace clippy
was clean lane-side in gap-fix); audit 0 vulnerabilities
(1 allowed chrono); catalog 286/375; both smokes PASS;
scenarios 10/10 (two 8/10 pressure runs at 99% disk,
then 10/10 twice on the same binary). Hygiene #4:
mid-phase `cargo clean` removed 32.1GiB, bridge replies
sent; close-out builds used `CARGO_INCREMENTAL=0` and
targeted `-p` builds.

Dispositions: contract §6. Inventory: §37 addendum. Next:
Phase 41 — per-connection grant resolution (E40-6/E40-13
follow-ups) + connection grants/runtime + worker publish
swap-in; then chat remainder, issues families, UI last.
