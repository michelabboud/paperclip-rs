# Phase 42 review — worker publish swap-in (checkpoint/0.1.44)

Date: 2026-12-12. Base: `checkpoint/0.1.43` (1616 tests enumerated).
Result: **1671 tests enumerated** (coordinator `--list` verified;
full workspace run 1670 passed / 0 failed after one
runner_spike timing flake proved green isolated, plus the
same-batch phase42_worker budget test green isolated and on
suite rerun). Migration 0056 landed (through 0056), zero new
routes (catalog unchanged, 286 paths / 375 ops), zero new
dependencies.

Workflow: 4 research lanes + architect + sequenced
DB -> SVC -> WIRE lanes + security/correctness reviews +
gap-fix + synthesis, with a parallel subscription hexe
`ari-sol` auth-audit lane harvested per-hunk by the
coordinator. Review findings again stranded partly in result
notes; the coordinator dispositioned inline from the full
report index (standing mitigation).

## Slice verdicts

- Budgets (E42-1..E42-4) — PASS as bounded. Two independent
  token buckets (512MiB initial / 128MiB automatic) with
  monotonic stamps; charge before provider work, settle only
  on scan success capped at capacity, failures retain the
  charge. The upstream quirk (automatic `retryAfterSeconds`
  not honored by `skillSourceRetryAt`) is reproduced
  faithfully; initial `retryAfterMs` ceil formula honored.
- B1 substrate (E42-5) — PASS as a deliberate defer. No
  `connection_grants` tables landed; grant-pinned rows fail
  closed (empty descriptors, reconnect stamp, lease cleared)
  with zero provider hits, pinned by test. Ready DDL is
  recorded in the contract for the Phase 43 head.
- DB ops (E42-6..E42-8) — PASS as bounded. Guarded lease
  claims for bindings and due sources, token-guarded
  link/fail stamps, unchanged stamp, find-by-unnumbered
  repository ref; the link-only `process_pending` op is
  deleted. Micro-decisions recorded in the contract
  (selection LIMIT slots consumed by filtered rows, portable
  settle caps, house `now()` stamp).
- Worker flow (E42-9..E42-14) — PASS with recorded
  deviations (contract §8): binding-arm package-fallback
  scan vs due-arm plain scan per upstream arm bodies;
  checkCommit activity logged after the unchanged stamp
  commits (no activity channel on the scan audit sink);
  per-company pending->due->admit-again sweep approximation;
  Insert conflict fallback provenance-only; provider-None
  precedes authorize so every claimed row stamps unavailable.
- Threading (WIRE) — PASS. Spawn moved after
  `AppState::new`; deps are `SkillWorkerDeps` built from
  state clones; abort-on-shutdown preserved.
- Reviews — security: no HIGH/CRITICAL; F1 MEDIUM (re-pend
  lease fence) + F2 viewer replay + F3 nil-board fence + F4
  unbounded due arm (LOWs). Correctness: F1 MEDIUM (HEAD
  tracking lost on Insert) + F2 oversized guard + F3
  per-skill authorize (MEDIUM-LOWs) + F4-F8 LOWs (due
  budget scope, checkCommit full_name gate, chosen
  connection/grant stamp, probe malformed arms, empty-id
  normalization). The gap-fix lane fixed all twelve at root
  cause with mutation-proven tests, including reaching into
  the publish/routes layers for C-F6. Carried: S-F4
  tick-deadline half (global budget + per-scan timeouts
  bound the work), C-F2 predicate-level test depth, C-F3
  binding-arm integrated deny test absent.
- Hexe auth harvest — PASS as merged. The lane (terminal
  exit 20: sandbox denied socket binds; its targeted suites
  passed in-lane) restructured candidate attempts to acquire
  the limiter permit before decrypt with a fresh credential
  per attempt, tightened permit matching to
  limiter+company+caller, made managed-import provenance
  stamps chosen-only (preference fallback removed), redacted
  secret rows in Debug, and dropped foreign metadata from
  access events. The coordinator merged per-hunk into the
  final tree, reconciling the stamp path with gap-fix C-F6:
  one stamp channel (`PublishSourceStamp`) carries the
  CASE pairing rule. Recorded divergence: an existing
  (connection, grant) pin stays paired (connection stamped
  only when the stored grant is NULL) where upstream `:339`
  stamps the connection unconditionally; adopted as the safe
  reading, pinned by the hexe route test. Socket suites the
  sandbox blocked are green in the main tree
  (skill_github_auth 26, skill_github_http 17,
  skill_scan_wiring 3, phase41_grant_routes 7,
  routes_skills_import 33).

## Carried

- B1 `connection_grants` substrate + resolver grant arm +
  `github.code` OAuth refresh — Phase 43 head (DDL ready in
  contract §8).
- B2 per_user/per_agent policies, B3 agent run credentials —
  BLOCKED (substrate/carriers unopened).
- E41-8 faithful status-keyed fallthrough — BLOCKED on a
  `ScanError` status carrier (interim message predicate
  reused).
- E42-11 403-deactivation — BLOCKED (no denial status
  carrier).
- S-F4 tick deadline half; C-F2/C-F3 test-depth caveats.
- Older carried items unchanged (X16-9, W15-1/W15-4/W15-5,
  Y17-7, D1, D-W2, resolve-from-comment Blockers A-D,
  Phase 39/40/41 LOWs).

## Gates (coordinator, final tree)

- `cargo fmt --all --check` clean.
- `cargo clippy -p paperclip-server -p paperclip-db
  --all-targets -- -D warnings` clean.
- `cargo audit`: 0 vulnerabilities, 1 allowed
  (chrono RUSTSEC-2026-0543).
- Enumeration 1671; full workspace suite 1670 passed + 1
  runner_spike flake (isolated-green); catalog recount
  286/375; Cargo.lock version-only diff.
- Both smokes PASS; live scenarios 10/10 at 0.1.44.
- In-memory SQLite + 127.0.0.1:0 stubs only; zero external
  network; no real vendor CLIs.
