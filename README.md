<p align="center">
  <img src="docs/assets/rust-migration-hero.jpg" alt="Paperclip transforming into Rust gears and an orange crab claw" width="100%">
</p>

<h1 align="center">paperclip-rs</h1>

<p align="center">
  <strong>The Paperclip control plane for companies of AI agents — migrated to Rust.</strong>
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <a href="Cargo.toml"><img alt="Rust 1.94+" src="https://img.shields.io/badge/rust-1.94%2B-dea584.svg"></a>
  <a href="https://github.com/paperclipai/paperclip"><img alt="Based on Paperclip by Paperclip AI" src="https://img.shields.io/badge/based%20on-Paperclip%20AI-lightgrey.svg"></a>
</p>

---

## What is this?

**paperclip-rs** is a ground-up Rust migration of
[Paperclip](https://github.com/paperclipai/paperclip) — the open-source
control plane for running companies made of AI agents: org charts, goals,
tasks with single-assignee atomic checkout, agent heartbeats, budgets with
hard stops, approval gates, routines, costs, and activity.

Same external behavior and `/api` vocabulary as upstream (`PAP-12` issue
identifiers, the same status strings, the same company tenancy rules) —
rebuilt as one native Rust workspace: no Node runtime for the server, no
pnpm workspace, one binary plus a CLI, Postgres in production and an
embedded SQLite file for zero-config local dev.

> **How this migration was made:** directed by
> [Michel Abboud](https://github.com/michelabboud) and implemented with
> **Muse Code powered by muse-ember-1.1** (Meta's Muse model family),
> working from a structured migration plan with independent code and
> security reviews at each phase. Every phase is built, tested, reviewed,
> and committed as its own checkpoint. AI-assisted code is disclosed here
> rather than hidden — the same tests, reviews, and license terms apply
> regardless of who (or what) typed a given line.

### At a glance

| | Upstream Paperclip | paperclip-rs |
| --- | --- | --- |
| Language / runtime | TypeScript, Node 24, Express | Rust, tokio, axum |
| Server | `server/` (Express) + pnpm workspace | `crates/paperclip-server` (one binary) |
| Database | Drizzle + Postgres (embedded sidecar locally) | sqlx — Postgres prod, embedded SQLite dev |
| Agent execution | 15 adapter types, native runner | `process` + `http` plus Claude/Codex/Gemini/OpenCode vendor CLIs |
| UI | React SPA served static | Same React SPA, served by the Rust server |
| CLI | `paperclipai` / `pc` (commander) | `paperclipai` / `pc` (clap) |

## Quickstart

```sh
cargo run -p paperclip-cli -- onboard -y   # writes ~/.paperclip-rs instance
cargo run -p paperclip-cli -- run          # server on http://127.0.0.1:3100
curl localhost:3100/api/health
```

Ports are managed with the maintainer's `troll` port manager on this
machine: server `3100` and UI dev `10000` are permanently
claimed for this project (`troll env paperclip-rs`). Tests bind port 0.

Configuration: copy [.env.example](.env.example) to `.env`. Never commit a
real `.env`; secrets live in the instance dir (`secrets/master.key`, mode
0600). **No existing database (Postgres, Redis, or other) is ever used
without the owner's explicit consent** — local dev defaults to an embedded
SQLite file under `~/.paperclip-rs`.

## Workspace layout

| Crate | Role |
| --- | --- |
| `crates/paperclip-domain` | Status vocabularies, entities, and invariants identical to upstream wire format |
| `crates/paperclip-db` | sqlx store, portable 24-table Phase-1 schema, atomic checkout |
| `crates/paperclip-adapters` | `process` / `http` agent execution (argv-only, SSRF-guarded) |
| `crates/paperclip-server` | axum control plane: auth extractor, `/api` routes, heartbeat dispatcher, routines ticker, static UI |
| `crates/paperclip-cli` | `paperclipai` / `pc` — `run`, `onboard`, `doctor`, `env`, core client verbs |

Design docs: [ARCHITECTURE.md](ARCHITECTURE.md) ·
[workflow diagrams](docs/workflow-diagram.md) ·
[modular phases plan](docs/plans/2026-12-09-modular-phases-plan.md) ·
[crate vetting](docs/reports/2026-12-09-dependency-vetting.md) ·
[runbook](RUNBOOK.md) · [backlog](BACKLOG.md)

## Status

- **Phase 1 (done):** core parity slice — domain, store, adapters, server,
  CLI. 130 workspace tests, clippy and `cargo audit` clean, live
  end-to-end smoke (company → agent → issue → wake → settled run).
- **Phase 1.5 (done):** authenticated mode (browser sessions, board
  claim, first-admin claim, auth rate limiting), per-run HS256 JWTs
  minted into agent environments and bound to run rows,
  `local_encrypted` secrets (AES-256-GCM, one blob per secret), and
  the credential redaction walker applied to audit/activity writes.
- **Phase 2 (done):** vendor CLI adapters for Claude Code, Codex,
  Gemini, and OpenCode (`claude_local`, `codex_local`, `gemini_local`,
  `opencode_local`) — argv-only execution, streamed output parsing,
  session/usage/cost mapping, permission-bypass gates defaulting off.
- **Phase 3 (done):** Cursor, Grok, Kimi, and Pi CLI adapters plus
  the Hermes gateway (REST/SSE) adapter; adapter catalog routes
  (`GET /api/adapters`, `/{type}/config-schema`); WebSocket live
  events (`/api/companies/{id}/events/ws`) with per-tick actor
  revalidation. Deferred with reasons in the Phase 3 contract:
  cursor_cloud (SDK-only), openclaw/acpx/ACP, paperclip_runner, MCP.
- **Phase 4 (done):** MCP stdio server (`paperclipai mcp`, rmcp,
  14 tools), plugin subprocess host (bounded NDJSON slice,
  discovery off by default), hermes_local and openclaw_gateway
  adapters, acpx_local retired-tombstone parity. See the phased
  plan.
- **Phase 5 (done):** MCP tranche 2 (7 more tools, 21 total),
  ACP engine for claude/codex/gemini/kimi (hand-rolled JSON-RPC
  over stdio; permissions always denied, no MCP injection),
  cursor_cloud over its HTTP/SSE API, and plugin completion
  (DB-backed state + entities, board-gated UI serving,
  node_modules discovery). Still deferred by contract:
  paperclip_runner (coordinator/PRP-only), real-agent ACP/Cursor
  interoperability (fake-harness proven only), remaining MCP
  tools, plugin http.fetch/events/tools/jobs surface.
- **Phase 6 (done):** grok_local retargeted to the merged Grok
  Build 2.0.15 binary (stream-json parser, equals-form argv,
  bounded `--version` probe; cursor kept byte-identical as
  legacy), MCP tranche 3 (7 tools, 28 total: guarded
  paperclipApiRequest + approval links/comments, migration
  0008), plugin events bus (emit/subscribe, migration-free),
  and environments core registry CRUD (migration 0009). Still
  deferred: grok ACP (spike-gated), plugin http.fetch (owner
  SSRF-seam decision), 16 MCP tools, remaining UI groups,
  paperclip_runner.
- **Phase 7 (done):** grok ACP enabled (`grok agent stdio`,
  deny-all; fake spike + consented real-handshake proof),
  MCP tranche 4 (9 tools, 37 total: issue documents +
  interactions core, migrations 0010/0011), Lane D store-op
  swap with approval-link gate tightened to upstream parity,
  plugin per-company `config.get` (migration 0013), and
  workspace preferences (migration 0012). Still deferred:
  heartbeat-context, skills catalog, interaction resolve/wake,
  plugin `http.fetch` and spawn-per-company binding, remaining
  UI groups, paperclip_runner.
- **Phase 8 (done):** MCP tranche 5 (44 tools total:
  heartbeat-context, skills, workspace-runtime reads),
  interaction resolve/wake with sourceRunId tightening,
  document DELETE + locked-redirect, plugin `http.fetch`
  strict SSRF seam + spawn-per-company binding + lifecycle
  inbox, environments hardening, grok HOME env fix, routine
  webhook HMAC fire, egress read redaction. Still deferred:
  plugin per-company production spawn trigger, document
  annotations/reference-sync, remaining UI groups,
  paperclip_runner.
- **Phase 9 (done):** plugin per-company spawn trigger,
  evaluator parity widening, document annotations +
  reference sync, environment instance setters, webhook
  signing modes (bearer/github/app) with receipts, skills/
  teams catalog reads, CLI service core + JSON config compat,
  Budget B1 breakdowns. Still deferred: responsibilities,
  decisions, cases, import/export, finance tier B2, plugin
  secrets.resolve bindings, paperclip_runner (NO-GO).
- **Phase 10 (done):** responsibilities core, decisions
  bounded core, cases bounded core, portability export/preview,
  plugin secrets.resolve, finance B2, skills subset + teams
  preview, webhook dedup, runner spike (fake-only PASS).
  sourceTrust remains inert columns (fused slice next); webhook
  `none` mode and teams install await owner decisions.
- **Phase 11 (done):** sourceTrust fused slice complete,
  cases documents+labels, decisions effects bounded core,
  import apply (company+agents), teams install (agents-only),
  skills files read, final inventory audit published
  (187 present + 28 divergent of 1282 upstream routes; the
  752-route feasible long tail is future phases).
- **Phase 12 (done):** chat ingress bounded core (0034,
  Slack/GitHub HMAC ingress), access Tier A (0035, 26
  methods), secrets SECRETS-A (0036: rotate, PATCH split,
  owner-only user scope), case annotations (0037 rebuild,
  7 routes), import wave-2 projects, skills writes subset,
  decisions assign_issue. 894 workspace tests; scenarios
  still 10/10. Remaining long tail stays deferred loud.
- **Phase 13 (done):** secrets providers+configs (0038) and
  user secrets (0039), issues diagnostics/activity/presence/
  verdicts (0040), access onboarding + cli-auth (0041), chat
  fail-closed mention gate + limiter eviction, decisions
  resolve_blocker. 948 workspace tests; scenarios still
  10/10. Remaining long tail stays deferred loud.
- **Phase 14 (done):** verdict interactions creatable,
  decisions create_issue executes (with origin + decider
  intersection guards), skills DELETE store ops landed
  (route wiring next under U14-2 ruling). 974 workspace
  tests; scenarios still 10/10.
- **Phase 15 (done):** skills DELETE wired with guarded
  in-tx delete; decisions cancel_issue_tree executes with
  fail-closed origin authority at create and execution.
  1006 workspace tests; scenarios still 10/10.
- **Phase 16 (done):** decision origin halves complete for
  all six effect types; secrets access-events (0042) and
  agent-me reduced core. 1031 workspace tests; scenarios
  still 10/10.
- **Phase 17 (done):** create_issue origin alignment (all
  six decision types uniform); secrets proposals reduced
  core with definition-admin resolver. 1061 workspace
  tests; scenarios still 10/10.
- **Phase 18 (done):** issues trust/conversation substrate
  (0044) with participant-gated conversation branch; import
  goals wave (preview + single-tx apply). 1096 workspace
  tests; scenarios still 10/10.
- **Phase 19 (done):** SELECT* hardening (164 explicit-list
  sites; fixes the ALTER/cache race class) and import issues
  wave (preview plans + single-tx apply with comments and
  preserved timestamps; recurring aborts loud). 1118
  workspace tests; scenarios still 10/10.
- **Phase 20 (done):** SELECT* closure (server site plus 8
  dotted-star sites; star grep zero workspace-wide) and
  skills rename (new POST route, single-tx store with
  upstream append-version semantics). 1139 workspace tests;
  scenarios still 10/10.
- **Phase 21 (done):** secrets declarations mediation
  (0045 table + store ops + widened approval apply;
  proposer-keyed fallback with uniform 404 surface).
  1158 workspace tests; scenarios still 10/10.
- **Phase 22 (done):** chat publications staging ledger
  (0046 table; create/status/replay/resolve staged, live
  dispatch deferred loud). 1183 workspace tests; scenarios
  still 10/10.
- **Phase 23 (done):** chat foundation (0047: resources,
  principals upserted at ingress, identity links; consulted
  at ingress deferred loud) + heartbeat user-secret guard.
  1213 workspace tests; scenarios still 10/10.
- **Phase 24 (done):** declaration sync writers on agent
  create/update + skills legacy substrate (0048, import
  local arm; remote arms SSRF-deferred loud). 1236 workspace
  tests; scenarios still 10/10.
- **Phase 25 (done):** skills-import boundary gate (E24-9
  shipped halves; provenance deferred loud) + plain
  secret_ref twin sync on agent writes. 1262 workspace
  tests; scenarios still 10/10.
- **Phase 26 (done):** log-redaction sweep (token/code
  query pairs dropped everywhere) + chat endpoint lifecycle
  finish/test-status (0049). 1287 workspace tests; scenarios
  still 10/10.
- **Phase 27 (done):** path-segment log redaction (6 pinned
  templates) + skills provenance substrate/gate (0050;
  producers deferred loud). 1298 workspace tests; scenarios
  still 10/10.
- **Phase 28 (done):** provenance consumers (fork inherit,
  public_link guards, import carry) + sync-failure
  compensation on agent writes. 1305 workspace tests;
  scenarios still 10/10.
- **Phase 29 (done):** hire-path compensation parity +
  create-path shared transaction (row + both syncs atomic;
  patch still compensated). 1311 workspace tests; scenarios
  still 10/10.
- **Phase 30 (done):** patch shared-tx + approval-in-tx
  (atomicity arc complete on agent writes; portability
  sibling stays compensated). 1315 workspace tests;
  scenarios still 10/10.
- **Phase 31 (done):** skill-sources DB subset (0051, 4
  routes, adopt binding-only) + portability approvals
  in-batch. 1329 workspace tests; scenarios still 10/10.
- **Phase 32 (done):** connections substrate (0052 +
  apply op, store-only) + skill-sources sync-worker op
  (store-only, exact-match stamp). 1344 workspace tests;
  scenarios still 10/10.
- **Phase 33 (done):** worker trigger (5s ticker, global
  budget, authorize callback, stamp guard, per-binding
  isolation) + tool-connection reads (2 routes, catalog
  285/370). 1363 workspace tests; scenarios still 10/10.
- **Phase 34 (done):** authorization substrate (0053,
  decide() tranche) + worker platform re-decide arm +
  adopt project:read gate. 1395 workspace tests;
  scenarios still 10/10.
- **Phase 35 (done):** decideReads consumers (visibility
  wired into 8 surfaces) + fork retain producer + loader
  existence gates. 1418 workspace tests; scenarios
  still 10/10.
- **Phase 36 (done):** connection writes (0054 widening,
  create/update/archive; catalog 285/373) + scan/publish
  discovery sized. 1431 workspace tests; scenarios
  still 10/10.
- **Phase 37 (done):** DL-A scan core (traits + pure scan
  over fakes) + entries schema (0055). 1476 workspace
  tests; scenarios still 10/10.
- **Phase 38 (done):** DL-B publish tx (one-tx publish op,
  caps, hash pinned byte-order V0–V11). 1502 workspace
  tests; scenarios still 10/10.
- **Phase 39 (done):** DL-C wiring (manual create +
  importFromUrl managed arm + detail entries; caps->422,
  wire-hash ban, actor-from-auth). 1527 workspace
  tests; scenarios still 10/10.
- **Phase 40 (done):** DL-D real adapters (HTTP GitHub
  reader + hardened git snapshot + limiter/audit wired;
  production readers installed from config). 1578
  workspace tests; scenarios still 10/10.
- **Phase 41 (done):** grant resolution (true limiter
  keys, lazy per-candidate credentials, connection
  fence; grants substrate still blocked fail-closed).
  1616 workspace tests; scenarios still 10/10.
- **Phase 42 (done):** source-sync worker publish
  swap-in (import budgets 0056, lease claim/link/stamp
  ops, checkCommit fast path; grants substrate deferred
  fail-closed to Phase 43). 1671 workspace tests;
  scenarios still 10/10.
- **Phase 43 (done):** connection grants (migration 0057,
  pinned-grant credentials, grant-pinned sources in the
  background sync). 1725 workspace
  tests; scenarios still 10/10.
- **Access release 0.1.46 (done):** keys follow their
  owner's membership, administrator-only plugin management
  and company creation (migration 0058). 1782 workspace
  tests; scenarios still 10/10.
- **Phase 44 (done):** pause, resume, cancel and restore
  for whole issue trees, and crash recovery in about a
  minute (migration 0059). 1884 workspace tests;
  scenarios still 10/10.
- **Live scenarios (done):** `scenarios/pc-scenarios.py` passes
  10/10 simple→complex end-to-end flows against the Rust server
  (see docs/reviews/2026-12-09-scenarios.md).
- **Later:** full UI parity and the deferred slices above.

## Credits and license

This project is a derivative work of
**[Paperclip by Paperclip AI](https://github.com/paperclipai/paperclip)**,
copyright © 2025 Paperclip AI, used under the MIT License. The upstream
project's design, semantics, and wire vocabulary originated with the
Paperclip AI team and its contributors — full credit belongs to them.
Security and correctness findings from upstream's own hardening informed
this port's controls.

Rust changes copyright © 2026 paperclip-rs contributors. The full license
text, including both copyright notices, is in [LICENSE](LICENSE).

The hero image at the top was generated for this repository (paperclip
becoming Rust gears) and is not upstream artwork.

*Paperclip* is a trademark of Paperclip AI; *Rust* and *Ferris* are
trademarks of the Rust Foundation. This migration is an independent
community port and is not sponsored by or affiliated with Paperclip AI or
the Rust Foundation. Names are used only to identify the origin project
and the target language, nominatively and in good faith.

## Docs for contributors

New here? Read [ARCHITECTURE.md](ARCHITECTURE.md), then
[PROGRESS.md](PROGRESS.md) and [BACKLOG.md](BACKLOG.md). Build and test:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo audit
```

Issues and pull requests welcome on
[GitHub](https://github.com/michelabboud/paperclip-rs). Please keep upstream
attribution intact in any derivative work, as this repo does.
