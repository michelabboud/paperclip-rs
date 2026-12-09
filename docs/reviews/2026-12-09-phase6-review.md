# Phase 6 review — workflow run and coordinator close-out

Workflow (16 agents): 6 research lanes (including read-only
forensics on the installed Grok Build binary), architect contract
(`docs/plans/2026-12-09-phase6-contract.md`), parallel
grok/MCP/plugin/environments lanes, integration lane, security +
correctness reviews, gap-fix lane, synthesis. Zero new
dependencies.

Owner direction honored: grok and cursor merged into one binary
(`~/.local/bin/grok` → `~/.grok/bin/agent-host`, grok 2.0.15
`[unified]`; `cursor` survives only as a forwarding shim to the
same host). `grok_local` was retargeted to that binary; `cursor`
is kept byte-identical as legacy (comment-only marking, no wire
change), so existing `cursor` configurations keep executing.

## Delivered

- **S1 Grok Build** (`vendor/grok.rs`): stream-json parser
  (`system`/`thinking`/`assistant`/`result`, accumulate-on-result
  cursor pattern), equals-form `--resume=`/`--single=` always
  emitted (incl. empty), session split
  (`sessionId`=resume, `newSessionId`, `forkSession`,
  `continueSession` with conflict Config errors), `grok-build`
  omit-sentinel retired (`--model` verbatim when configured),
  `permissionMode` enum-validated with closed-gate
  `bypassPermissions` as a Config error, bounded 2s
  `env_clear()` `--version` probe (unified → ProbeOk with version
  detail; legacy → Probe error). INT added `--single` to
  `secrets_from_args` prompt redaction. `engine=acp` stays a loud
  Config reject (spike-gated §4.5, handshake unproven).
- **S2 MCP tranche 3**: 7 tools → 28 total. Guarded
  `paperclipApiRequest` (verb allowlist, traversal/scheme/
  backslash rejection, `/api` normalization, malformed body =
  tool error pre-request) + approval links (4) and comments (2)
  over migration 0008, fetch-then-`require_company`, server-derived
  authorship, cross-company link 404 with no row.
- **S3 Plugin events bus**: `events.emit`/`events.subscribe`
  only, capabilities checked first, pattern/filter validation,
  ≤128 chars / ≤64KiB / 100 subscriptions bounds, `plugin.`-
  prefix spoof guard, session-bound plugin identity, `try_send`
  delivery via the worker stdin channel, subscriptions cleared
  on EOF/stop. `http.fetch` stays `METHOD_NOT_IMPLEMENTED`
  (-32004) behind the `http.outbound` gate constant — the SSRF
  seam is designed on paper, owner decision pending.
- **S4 Environments core**: migration 0009 + 5 board-only routes
  (`GET+POST /api/companies/{cid}/environments`,
  `GET+PATCH+DELETE /api/environments/{id}`), duplicate-name and
  second-local 409s, bad stored JSON 500 (never `{}`).
  Probe/leases/secret-binding/capabilities explicitly out.
- Lane D store ops never landed: both route files keep
  documented pool-SQL helpers as the INT swap point (semantics
  pinned identical; DB-half store tests still owed, Phase 7).

## Security review — no blockers

Adversarial review found NO BLOCKERS on any surface: grok argv/
env hygiene and bounded probe, cursor comment-only diff, plugin
caps checked first with session-bound identity, MCP actor
passthrough (no caller-supplied actor headers; guard rejects
traversal before any request), environments board-gated with
company gate, `--single` prompt redaction wired end-to-end.
Lesser items L1–L8 recorded as hardening backlog (Phase 7):
plugin emit takes `companyId` from params (invocation scope
absent — pre-existing gap class shared with `config.get`);
probe buffers `--version` output before truncating; trusted
`args` passthrough can duplicate flags; environments
single-local check-then-insert TOCTOU (name-UNIQUE backstop);
no explicit length caps beyond axum defaults; prompt visible in
`/proc` cmdline inherent to `--single=` argv.

## Correctness review — dissent and adjudication

The correctness reviewer called four items ship-blocking: agent
link/comment within own company (vs upstream board/ceo),
environment verbatim reads + any-board writes on instance rows,
unlink-absent `{ok:true}`, plugin emit into arbitrary
`companyId`. The gap-fix lane verified each against the Phase 6
contract text and pinned tests and found all four
contract-mandated (§5.1 agent link within own company, §5.1
unlink `{ok:true}`, §7.2 board-only verbatim rows, §6.1 emit
honest boundary). Coordinator adjudication: shipped as
contracted; the dissent stands on record here. Tightening any of
them is a contract change (upstream-parity auth tiers +
invocation scope do not exist in the Rust Actor/PluginHost
models) and is queued as Phase 7 work in BACKLOG. Test count
independently reproduced by the reviewer (535) and by the
coordinator (537 after gap-fixes).

## Gap-fixes (mutation-proven)

Three real defects fixed in owning files, each test proven by
revert → fail → restore:

- Grok probe `truncate(4096)` panicked off a UTF-8 char boundary
  on >4KiB `--version` output → `bounded_probe_text()` at the
  last char boundary ≤4096 + regression test.
- Plugin `events.emit` accepted whitespace-only names → trim-empty
  reject (upstream parity) + validation case.
- Corrupted cross-company link rows leaked in approval/issue
  lists → company filter on both list directions + seeded test.

## Coordinator verification

- Disk freed first (only `target/debug/incremental` deleted;
  4.3G → 12G avail). Host disk remains at 99% — flagged.
- `cargo fmt --all --check` clean.
- `cargo test --workspace`: 537 passed, 0 failed.
- `cargo clippy --workspace --all-targets -- -D warnings` clean.
- `cargo audit`: 0 vulnerabilities over 371 crates, 1 allowed
  warning (unmaintained `chrono` via rmcp, RUSTSEC-2026-0543).
- Live smokes PASS: `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py`.
- Grok spike gate §4.1: verified first-hand that the installed
  binary answers `grok --version` with
  `grok 2.0.15 (...) [unified]` (the probe's accepted shape).
  The live `stream-json` wire format (usage nesting, cost level,
  `--single=` acceptance) is NOT proven against the real binary:
  contract §4.1 defines the spike as fake-harness only (no real
  runs), so the parser stays fake-pinned to help-documented
  shapes and the §4.1 fallback STOP remains open until a
  consented real run. Recorded as Phase 7 residual, not hidden.

## Residuals (BACKLOG Phase 7)

Grok live wire proof and ACP spike; MCP tranche 4 (16 tools,
documents/interactions scope decisions); plugin `http.fetch`
(owner SSRF seam), invocation/company scope, `db.*`,
`secrets.resolve`, tools/jobs/webhooks, npm install decision;
Lane D store-op swap; environments + approval-link tightening
(contract changes); remaining UI parity groups; paperclip_runner
PRP mega-slice; Postgres live proof for migrations 0006–0009.
