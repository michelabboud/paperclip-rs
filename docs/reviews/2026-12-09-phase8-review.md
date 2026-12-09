# Phase 8 review — workflow run and coordinator close-out

Workflow (16 agents): 6 research lanes (MCP tranche 5 +
heartbeat-context, interactions+documents, plugin host,
environments hardening, Rust substrate gaps, risk+residuals),
architect contract (`docs/plans/2026-12-09-phase8-contract.md`),
parallel DB/MCP/plugin/heartbeat lanes, integration, security +
correctness reviews, gap-fix, synthesis. Zero new dependencies
(reqwest workspace edge reused for the plugin fetcher).

## Delivered

- **S1 MCP tranche 5** (7 tools → 44, matching upstream):
  heartbeat-context tier-1 bounded read-model, skills list
  (migration 0014), execution-workspace read (0015),
  `paperclipControlIssueWorkspaceServices` loud-error-only,
  wait with honest timeout shape, connections_search/request
  loud outside-heartbeat only (H2 deferred with reason).
  Routes consolidated in `routes_mcp5.rs` vs the contract-pinned
  three-file split — coordinator accepts the consolidation
  (functionally complete; split is cosmetic churn).
- **S2 Interaction resolve/wake**: `sourceRunId` tightening first
  (`Actor::Agent.run_id`, Some only via run-token), resolver
  evaluator, accept/reject/respond/withdraw/dismiss/skip/cancel
  verbs, terminal-once CAS, post-commit policy-gated wake with
  idempotency `interaction:{id}:{status}` (migration 0016
  claim+delivery tx). Evaluator is fail-closed narrower than
  upstream (no system actor / relayed-human exception) —
  recorded deviation, never permits where upstream denies.
- **S3 Document follow-ups (bounded)**: DELETE (board-only,
  locked 409) and agent locked-redirect. Annotations,
  reference sync, sourceTrust resolver deferred explicitly.
- **S4 Plugin**: `http.fetch` strict seam (capability first,
  None→-32004, reject-any-non-public + pin-first via promoted
  adapters guard, 30s, no redirects, 1MiB loud cap, userinfo
  rejected; gap-fix widened the guard to CGNAT/reserved ranges
  100.64/10, 198.18/15, 240/4). Spawn-per-company binding
  (workers keyed `(plugin, company)`, host-sourced company,
  state/events/entities/config enforcement live) — but no
  production spawn trigger yet: `start_for_company` is
  test-only, HTTP drives the instance incarnation. Recorded
  deviation; trigger design is a Phase 9 item. `db.*`,
  `secrets.resolve`, tools/jobs/webhooks stay -32004.
  `set_plugin_config` race fixed (atomic ON CONFLICT upsert);
  lifecycle inbox list/ack (0018), producer deferred.
- **S5 Environments hardening**: restricted-view redaction,
  instance-admin writes, enum+strict validation, rename,
  null-clear patch, blast-radius DELETE (local +
  instance_default reasons; 0017 partial index + instance
  settings). Instance-default and managed-sandbox-only flag
  have DB ops but no setter routes yet — Phase 9 item.
- **S6 Grok HOME**: heartbeat inserts server `HOME` into
  `grok_local` ctx env when config HOME absent/empty
  (fake-grok proven, fail-closed preserved).
- **S7 Residuals**: public routine webhook HMAC fire (bounded
  slice: `x-paperclip-signature`/`-timestamp`, replay window,
  secret-less fail-closed; other signing modes deferred loud),
  egress read-side redaction, credential-shaped
  `adapter_config` rejected at HTTP write, WS `activity.logged`
  runId wired, OpenClaw config Debug redacted. Postgres
  advisory lock correctly unwritten (conditional on an
  owner-authorized PG proof).

## Reviews

Security: no BLOCKERS. One MEDIUM (CGNAT range in SSRF guard)
and two LOWs (interaction run-existence oracle, latent
cross-company joins) — all fixed in gap-fix with
mutation-proven regression tests. Correctness: S7 was FAIL at
review (4 items missing/half) plus red clippy; gap-fix landed
all of them plus the CGNAT widening. Two pre-existing flaky
adapters tests (gemini probe cache, hermes fake-argv) failed
once each under full-parallel load and pass on rerun —
recorded, files untouched this phase.

## Coordinator close-out

Disk 137G avail. `cargo fmt --all --check` clean; 624 workspace
tests pass; clippy `-D warnings` clean; `cargo audit` 0
vulnerabilities over 371 crates (1 allowed unmaintained-`chrono`
warning); both live smokes PASS. Lockfile diff is version-only
plus the reqwest edge. Owner-decision updates: plugin
`http.fetch` implemented under the strictest proposed policy
(recorded in the Phase 8 contract); npm `manifest.js` execution
stays NO-GO discovery-only; Postgres live proof stays deferred
(no owned instance; existing databases never touched).

## Residuals (BACKLOG Phase 9)

Plugin per-company production spawn trigger; environment
instance-default + sandbox-only setter routes; document
annotations/reference-sync/sourceTrust; interaction evaluator
upstream-parity widening (system actor, relayed-human);
plugin `secrets.resolve` after binding audit, `db.*`/tools/
jobs; UI parity API groups; `paperclip_runner`; Postgres live
proof for 0006–0018.
