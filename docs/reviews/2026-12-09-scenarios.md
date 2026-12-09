# Live scenarios — 10/10 PASS (2026-12-09, checkpoint/0.1.12 binary)

Script: `scenarios/pc-scenarios.py` (committed). Run from repo
root: `python3 scenarios/pc-scenarios.py`. It spawns
`target/debug/paperclip-server` on troll-claimed port 3100
with a fresh temp `PAPERCLIP_HOME`, authenticated deployment,
board cookie session, and fake `process` adapters only (no
real vendor CLIs, no external DB; SQLite under the temp home).

| # | Scenario | Verifies |
|---|----------|----------|
| S1 | Health + session | `/api/health` sqlite/0.1.12, get-session |
| S2 | Company isolation | two companies/prefixes, B list excludes A issue, unknown company lists empty for instance admin |
| S3 | Secret hygiene | create/list never echo value; credential-shaped `adapterConfig.env` rejected at write |
| S4 | Documents bundle | comment reference-sync (`related-work`), document PUT, annotation thread with anchor selector |
| S5 | Wake + run | fake process wake → succeeded, events carry output, locks released, cost summary shape |
| S6 | Run-token + MCP | token capture from child env, tamper 401, run-id mismatch 422, heartbeat-context read, MCP stdio `tools/list` = 44 |
| S7 | Interaction | run-token create (`request_confirmation`, `wake_assignee`), settle, board accept, wake-after-resolution token, replay accept 409 |
| S8 | SourceTrust | board sets low-trust policy → agent PUT stamps `quarantined` → board raw; agents raw while policy low; after board clears policy, standard agent reads exact upstream placeholder + null title, board still raw |
| S9 | Decision + effect | run-token create (provenance), unknown option 422, board decide → execution `executed`, comment lands on issue |
| S10 | Webhook | HMAC fire bad-signature 401 (no run), good signature 202, exactly one new webhook-sourced run |

## TypeScript comparison

A live TS boot was not attempted: upstream checkout has no
`node_modules` and no pnpm on PATH; install + embedded
Postgres binary download were out of scope for this pass.
Comparison is at source-shape level: every asserted shape
above is pinned from upstream bodies opened during Phases
1–11 (validators, `source-trust.ts` placeholder constant —
byte-identical in S8, decision `signed_spec` /
`decision-spec-v1` format, MCP tool set exact-match in the
stdio test), and Rust responses matched those pins live.

## Notes from failures en route (all scenario-side, server correct)

- Duplicate default issue prefix across companies → 409 (correct).
- Strict decision staleness correctly skipped the effect when
  the origin run's settle touched `updated_at` between
  snapshot and decide; deciding while the run is live works.
- Interaction wake requires `continuationPolicy:
  wake_assignee` (confirmation default is `none`).
- Run tokens die at settle (live-status check); scenarios act
  while the fake run sleeps.
