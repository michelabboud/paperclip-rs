# Phase 10 review — workflow run and coordinator close-out

Workflow (16 agents): 6 research lanes (responsibilities+
decisions, cases+import/export, plugin secrets+registry,
finance B2+skills/teams, runner spike design, sourceTrust
substrate+risk), architect contract
(`docs/plans/2026-12-09-phase10-contract.md`, 1656 lines,
migrations ledger 0021–0028), parallel DB/MCP/plugin/CLI
lanes, integration, security + correctness reviews, gap-fix,
synthesis. Zero new crates (one pre-existing workspace `sha2`
edge added to paperclip-db; hand-rolled WS client instead of
the dev-promotion).

## Delivered

- **S1 Responsibilities core (0023)**: 11 routes behind the
  `enableResponsibilities` flag (404 default), board-owner
  writes, agent writes 403 loud, pure bar-template port
  (`responsibility_bars.rs`). File/unfile/delegate/lookup/
  rollups deferred.
- **S2 Decisions bounded core (0024)**: 8 routes, HMAC-signed
  spec (`decision-spec-v1`, signing key env≥32 or 0600 file,
  fail-fast at boot), verify-on-decide/dismiss, lazy expiry,
  stats. `execution_status` stays NULL + `effectsDeferred`
  metadata — effects/continuations/archive deferred loud,
  never faked succeeded.
- **S3 Cases bounded core (0025)**: 8 routes (upsert identity,
  types/list/detail/patch/links/events, issue-cases) behind
  `enableCases`; documents/labels/attachments/handoffs and
  retained-source privacy deferred loud (company-gate
  divergence recorded).
- **S4 Portability preview-only**: fidelity counts + CEO-gated
  export (company+agents) with recursive default-deny scrub
  + agent-safe import preview. Apply/zip/GitHub/transfers
  deferred loud. Gap-fix hardened the scrubber (camelCase
  keys, separate-arg argv) after security found a leak.
- **S5 Plugin secrets.resolve (0026)**: bindings migration,
  atomic sync-on-config-PUT (cross-company 422 before
  persist), capability-first 9-step resolve handler with
  30/60s limiter, declaredTools/Jobs passthrough. Registry
  table/tools/jobs/db.* remain unmet prerequisites, recorded.
- **S6 Finance B2 (0021)**: board-only record with receipt-hash
  idempotency (same-hash replay, diff-hash 409), belongs
  checks, server-forced source, summary/by-biller/by-kind/list.
- **S7 Skills subset (0028)**: stars + comments full, versions
  read + snapshot-create, fork-precheck + DB-only fork
  (reassign rejected loud); teams preview-plan + installed
  list. Teams install deferred loud (catalog bodies decision
  D5 open — stub agents would fake-install semantics).
- **S8 Webhook dedup (0027)**: delivery-key find-first/join/
  replay-409 with sha256-truncated scoped run ids. **`none`
  mode NOT shipped**: lane P shipped it, security/correctness
  flagged missing D1 owner approval, gap-fix reverted to 422
  + fail-closed fire. Recorded divergence, gate stands.
- **S9 Runner spike PASS (fake-only)**: Rust fake runnerd ↔
  Rust server handshake (ticket → encrypted welcome →
  commands → events → proposed → terminal commit) + 6
  negatives, 127.0.0.1:0, zero new deps. Honesty limit in
  code: proves self-consistency transcribed from upstream
  sources, NOT interop vs real runnerd/TS plane. Production
  coordinator remains NO-GO; adapter arm untouched.
- **S10 SourceTrust DEFER-LOUD (coordinator adjudication)**:
  migration 0022 columns + store ops landed; server writers,
  snapshot retain-writer, stamping and reader-relative
  redaction did NOT land (D2 writer-authz decision
  unrecorded). Columns are inert — no reachable writer, no
  quarantine claimed, no leak. Removal/renumber would
  violate the owner's no-destructive rule, so the fused
  4-part slice is Phase 11's first item with the recommended
  pin recorded in the Phase 10 contract (board-only policy
  writers). Cases shipped without the trust gate per its
  recorded company-gate divergence.

## Reviews

Security: BLOCKERs on decisions id seam (fake verify),
export scrub leak, none-without-D1, S10 fuse violation.
Correctness: NO-GO until BLOCKER-1/2 resolved, others real.
Gap-fix: all fixed with mutation-proven regression tests
except S10 (adjudication above) and the upstream-identical
decisions idempotency MEDIUM (no silent semantics change).
13 integration clippy errors cleared in gap-fix.

## Coordinator close-out

Disk 97G avail. fmt clean; workspace tests green (count in
commit record); clippy/audit/smokes re-run by coordinator.
Lockfile diff: version bump + sha2 edge only.

## Residuals (BACKLOG Phase 11)

S10 fused sourceTrust (writers+snapshot+stamping+redaction);
final upstream-vs-Rust route inventory audit against all
1222 upstream routes; decisions effects execution; cases
documents/labels/handoffs; import apply; skills files/
sources/policy/test-runs; teams install (D5); plugin registry
prerequisites; webhook none (D1) + test receipts; runner
Phase-11 gate (DB-backed registry + real runnerd interop
decision D6); Postgres live proof 0006–0028.
