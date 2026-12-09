# Handoff — paperclip-rs at Phase 7 close (2026-12-09)

Written at owner request ("full handoff, we will resume under
herdr"). A fresh session should be able to resume Phase 8 from
this file plus `BACKLOG.md` with no other context.

## 1. What this project is

Rust migration of Paperclip (TypeScript monorepo at
`~/projects/paperclip`, upstream
<https://github.com/paperclipai/paperclip>), built from scratch in
`/home/michel/projects/paperclip-rs` with the same functionality
but not the same functions. Upstream is MIT-licensed; all upstream
credits are preserved in `README.md` ("Credits and license").
Owner direction throughout: max fan-out sub-agents/workflows,
`troll` for ports, never existing databases without consent,
commit + `checkpoint/<VERSION>` tag + push per task.

Remote: `github.com/michelabboud/paperclip-rs` (public).
HEAD at handoff: `4b879a8` = `checkpoint/0.1.8` (the handoff
commit itself is docs-only on top of it). `VERSION` = `0.1.8`.

## 2. Verified state at handoff (coordinator-re-run, Phase 7)

- Working tree clean except untracked tooling dirs `.claude`,
  `.envrc`, `.gemini`, `.mcp.json` — NEVER commit these; stage
  explicit paths only, never `git add -A`.
- `CARGO_HOME=/tmp/pl-cargo-home cargo fmt --all --check` clean.
- `cargo test --workspace`: **576 passed, 0 failed**.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo audit`: 0 vulnerabilities / 371 crates; 1 allowed
  warning (unmaintained `chrono` via rmcp, RUSTSEC-2026-0543).
- Live smokes PASS: `python3 /tmp/pc-smoke.py` (core flow),
  `python3 /tmp/pc-smoke15.py` (auth flow), against
  `./target/debug/paperclip-server` (build first with
  `cargo build -p paperclip-server -p paperclip-cli`).
- Disk: 155G avail / 84% at handoff. It was 99-100% during
  Phases 5-6; if lld disk-full errors recur, delete ONLY
  `target/debug/incremental` (regenerable) and retry.

Environment quirks (Muse sandbox):
- Cargo home must be `/tmp/pl-cargo-home` (sandbox registry is
  read-only).
- `git` writes to `.git` are blocked in-sandbox: use escalated
  shell (`sandbox_permissions: require_escalated`) for
  add/commit/tag/push and for `troll` (registry under
  `~/.config/fleet/ports` is read-only in-sandbox; `troll env
  paperclip-rs` fails there with os error 30).

## 3. Hard constraints (owner-set, still in force)

- **Ports via `troll` only.** Server `PORT_SERVER=3100` claimed
  for project `paperclip-rs` tag `fde2316c02d436b5`; UI dev
  `PORT_UI=10000` tag `3d555c27d7f98ed2`. Tests bind
  `127.0.0.1:0` or temp/in-memory SQLite only and register
  nothing.
- **Never use existing databases** (Postgres, Redis, any)
  without explicit owner consent. Dev default is embedded
  SQLite; Postgres only via operator-set `DATABASE_URL`. No
  Redis anywhere. The Postgres path has NEVER been live-tested.
- **Tests never execute real vendor CLIs or call real
  model/cloud APIs.** Fake executable scripts + `127.0.0.1:0`
  stubs only. The sole exception so far: coordinator-run,
  capped, escalated-approval grok checks at Phase 7 close-out
  (see section 8).
- No fakes/stubs shipped as features; bypass/permission gates
  default OFF/DENY; zero new dependencies unless live-verified
  latest stable on crates.io (current stack pinned in
  `Cargo.toml` files).

## 4. Architecture map (where things live)

Workspace crates (all `version.workspace = true`, single source
`Cargo.toml` workspace version):

- `crates/paperclip-domain` — status vocabularies, core entity
  invariants (checkout claims, budget), secret redaction walker.
- `crates/paperclip-db` — sqlx AnyPool over ONE portable SQL
  subset (SQLite dev / Postgres prod), runtime queries applied
  in `lib.rs`; migrations `0001_phase1.sql` … `0013_plugin_configs.sql`:
  0001 core, 0002 auth, 0003 secrets, 0004 run_token,
  0005 auth_hardening, 0006 plugin_state, 0007 plugin_entities,
  0008 approval_links_comments, 0009 environments,
  0010 issue_documents, 0011 issue_thread_interactions,
  0012 user_workspace_preferences, 0013 plugin_configs.
  App-generated UUIDv7 TEXT ids; canonical RFC3339-ms
  timestamps; BIGINT 10^-7-cent money. Key ops: atomic checkout
  CAS, settle CAS, activity since-cursor (`list_activity_since`).
- `crates/paperclip-adapters` — `Adapter` trait; process/http
  engines (`cli_common.rs` shared runner: argv-only spawn,
  env allowlist/clear, process-group + descendant sweep incl.
  POSIX setsid grandchildren via `/proc` on Linux);
  `acp_engine.rs` (hand-rolled JSON-RPC stdio client, DENY-all
  permissions, `mcpServers=[]`); vendors in `src/vendor/`:
  claude, codex, gemini, kimi, grok, cursor (legacy),
  cursor_cloud (HTTP/SSE), hermes_local, openclaw_gateway
  (WS + Ed25519), acpx_local retired tombstone.
- `crates/paperclip-server` — axum REST/WS: companies, agents,
  issues, heartbeat, routines, secrets, activity, approvals
  (links/comments), documents, interactions, environments,
  workspace preferences, auth (hand-rolled HS256; actor
  extractor board/agent/none; cross-tenant 404 never 403;
  membership-enforced board; loopback-only implicit board
  fail-closed behind proxies), adapter catalog
  (`routes_adapters.rs`), plugin host (`plugin_host.rs`,
  `plugin_worker.rs`, `routes_plugins.rs`, `routes_plugins_ui.rs`
  serving), WS live events (activity since-cursor snapshot).
  Route files: `routes_core.rs`, `routes_issues.rs`,
  `routes_mcp3.rs` (approvals links/comments + environments
  handlers pre-swap), `routes_mcp4.rs` (documents +
  interactions), `routes_environments.rs`,
  `routes_workspace_preferences.rs`, `routes_plugins.rs`,
  `routes_heartbeat.rs`, `routes_routines.rs`,
  `routes_secrets.rs`, `routes_auth.rs`, `routes_adapters.rs`.
  UI: the React SPA is served static from an EXTERNAL
  `PAPERCLIP_UI_DIR`; there is deliberately no `ui/` in this
  repo yet (UI parity groups are Phase 8 backlog API slices).
- `crates/paperclip-cli` — `paperclipai` / `pc` CLI + MCP stdio
  server (`src/mcp.rs`, rmcp 3.12.1): **37 tools** (tranche 1:
  14, tranche 2: +7, tranche 3: +7 incl. guarded
  `paperclipApiRequest`, tranche 4: +9 documents/interactions)
  forwarding to REST as the configured actor.

Design docs: `ARCHITECTURE.md`, `docs/workflow-diagram.md`,
`docs/plans/2026-12-09-rust-migration.md`,
`docs/plans/2026-12-09-modular-phases-plan.md`, contracts
`docs/plans/2026-12-09-phase{2-vendor-adapter,3,4,5,6,7}-contract.md`,
reviews `docs/reviews/2026-12-09-{design,phase1,phase15,phase3,phase4,phase5,phase6,phase7}-review.md`.
`PROGRESS.md` = chronological log; `BACKLOG.md` = Phase 8 queue.

## 5. Phase history (all pushed, ls-remote verified each time)

| Version | Commit | Scope |
|---|---|---|
| 0.1.0 | `566acb2` | Design + Phase 1 core (domain/db/server skeleton) |
| — | `a650c0e` | README redesign + generated migration image, muse-ember-1.1 disclosure, full upstream credits |
| 0.1.1 | `9309ebe` | Phase 1.5 hardening |
| 0.1.2 | `f177e26` | Phase 1.5 review fixes |
| 0.1.3 | `e84d23d` | Phase 2 vendor adapters |
| 0.1.4 | `2091e5e` | Phase 3 security hardening (SSRF, redaction, auth) |
| 0.1.5 | `036b348` | Phase 4 MCP t1 (14 tools), plugin host slice, hermes/openclaw, acpx tombstone |
| 0.1.6 | `10e91d6` | Phase 5 MCP t2 (21), ACP engine claude/codex/gemini/kimi, cursor_cloud, plugin state/entities/UI |
| 0.1.7 | `c3a8d1b` | Phase 6 grok→Grok Build, MCP t3 (28), plugin events bus, environments core |
| 0.1.8 | `4b879a8` | Phase 7 grok ACP live-proven, MCP t4 core (37), store swap + link-gate tighten, plugin config.get, workspace prefs |

Deliberately never registered (NO-GO by contract, still open):
`paperclip_runner` (coordinator/PRP-only protocol in upstream;
mega-slice). ACP warm handles/skills/remote cuts were deferred
cuts in Phase 5 and remain out.

## 6. How each phase was executed (repeat this shape)

Max fan-out via `muse.workflow`, ≤16 child agents, shared
uncommitted tree, disjoint file ownership per lane:

1. Research (6 parallel): domain maps against upstream bodies in
   `~/projects/paperclip` + Rust bodies; every claim file:line.
2. Architect (1): writes `docs/plans/2026-12-09-phaseN-contract.md`
   ONLY; names bounded slices, ownership (exactly one lane edits
   `paperclip-db/src/lib.rs`; only integration edits
   `paperclip-server/src/lib.rs`, `paperclip-adapters/src/lib.rs`,
   `routes_adapters.rs`), hard gates, zero-new-deps default.
3. Implement (4 parallel lanes G/M/D/A by contract roles).
4. Integration (1): wiring + fmt + full tests + clippy.
5. Reviews (2 parallel): security (adversarial) + correctness
   (contract compliance, independent test count).
6. Gap-fix (1): fixes BLOCKERs in owning files with regression
   tests, mutation-counterfactual where feasible; contract-mandated
   findings are adjudicated, not silently "fixed".
7. Synthesis (1): compact close-out evidence for the coordinator.

Coordinator (parent session) then ALWAYS re-verifies personally:
disk, `cargo fmt --check`, `cargo test --workspace`, clippy
`-D warnings`, `cargo audit`, build + both smokes; fixes lane
lint leftovers; bumps VERSION + workspace version + lockfile
(`cargo generate-lockfile --offline` — verify diff is
version-only); updates README status, `PROGRESS.md`,
`BACKLOG.md`, `CHANGELOG.md`, writes
`docs/reviews/2026-12-09-phaseN-review.md`; commits explicit
paths (escalated), tags `checkpoint/0.1.X`, pushes main+tag,
verifies with `git ls-remote`.

Workflow results spill: on completion, read the final-report
index first (`final_summary_instruction` path), then every
required entry with its exact `muse.read_file` arguments
(limit 500 paging) before answering. Never trust lane-reported
counts without coordinator re-runs.

## 7. Grok section (owner-directed, Phase 6-7)

Owner fact: grok and cursor merged into ONE Grok Build binary
installed on this machine: `~/.local/bin/grok` →
`~/.grok/bin/agent-host` (grok 2.0.15 `[unified]`, public
1.0.106). `cursor`, `agent`, `cursor-agent` all forward to the
same host; `grok` is the canonical name.

- `grok_local` adapter (`crates/paperclip-adapters/src/vendor/grok.rs`)
  targets the unified binary: `--output-format stream-json`
  parser (Phase 6), equals-form `--single=`/`--resume=`, session
  split resume/new/fork/continue, `permissionMode` enum,
  bounded 2s `env_clear()` `--version` probe (unified→ProbeOk,
  legacy→Probe error), `grok models` finding applied narrow
  (`grok-build` is NOT a model id; default `gemini-4-neon`;
  `--model` passed verbatim when configured).
- **CLI parser live-proven (Phase 7 §4.4A)**: consented minimal
  real run (`--max-turns 1`, prompt "Reply with exactly: ok",
  exit 0). Real wire: `session_id` snake, `message.content[].text`,
  nested `usage{inputTokens,outputTokens,cacheReadTokens,...}`,
  `request_id` snake, NO `stopReason`, NO cost on login auth.
  Coordinator widened the parser additively (`cacheReadTokens`
  nested key, `request_id` fallback) with sanitized-fixture test
  `parse_live_captured_shape_cache_read_tokens_and_request_id`
  — a recorded deviation from contract §4.4 "do not patch from
  one capture" (additive-only, no semantics change). Capture
  artifact (may not persist): `/tmp/grok-live.foeIhO/stream.jsonl`;
  ID values were never committed.
- **ACP live-proven (Phase 7 §4.4B)**: `engine:"acp"` with
  `acpCommand:"grok agent stdio"` through the wired adapter:
  initialize protocolVersion 1, session established, end_turn
  exit 0, deny-all held, zero fabricated Usage (real grok emits
  no ACP usage). Catalog `supportsAcp=true` for `grok_local`
  (`routes_adapters.rs` + `adapters_catalog.rs` matrix, 5
  vendors). Throwaway driver test was deleted post-run.
- **Caveat**: the 4.4B driver put `HOME` in `ctx.env` so grok
  finds `~/.grok/auth.json`. Production heartbeat env must carry
  `HOME` (or grok auth) for either grok lane; failure is a loud
  settle error (fail-closed), not silent wrong-auth.
- `cursor` adapter kept BYTE-IDENTICAL as legacy (Phase 6 §4.6,
  comment-only marking): same `agent` command, argv, parser,
  probe (existence-only). Existing stored `cursor` configs keep
  executing; new configs should use `grok_local`. Do not delete
  or "modernize" it without a contract.
- Future real-grok runs: ONLY via coordinator close-out with
  escalated-shell owner approval as the consent gate, capped
  (`--max-turns 1`, temp cwd, timeout 120), per Phase 7 contract
  §4.4 protocol. Lanes never run prompts.

## 8. Phase 8 queue (from BACKLOG.md — read it fresh on resume)

- MCP tranche 5: heartbeat-context E1 (bounded read-model; needs
  domain projections + a `routes_issues.rs` handler — the
  ownership bound that deferred it in Phase 7), skills F1
  catalog subsystem, workspace-runtime G3, connection-intents H2.
- Interaction resolve/wake slice — gated on tightening
  `sourceRunId` first (Phase 7 security MEDIUM: body-supplied,
  company-checked only; agent-match only for ask_user_questions).
- Document follow-ups: annotations, reference sync, sourceTrust
  resolver, agent locked-redirect, DELETE.
- Plugin: `http.fetch` (**owner decision pending**: proposed
  design = injectable `PluginHttpFetcher` seam, None→-32004
  behind `http.outbound`; production = http/https only,
  resolve-all + reject zero-public-IPs incl. `::ffff:` unwrap,
  pin first public IP (no DNS TOCTOU), 30s timeout, no redirects,
  owner-picked body cap, tested via loopback stub only);
  spawn-per-company worker binding (today worker ctx is `None`
  in production → company enforcement inert; entities/state/
  events scopes await it); `db.*`, `secrets.resolve`,
  tools/jobs/webhooks, lifecycle inbox; `set_plugin_config`
  race; npm install + manifest.js import (**supply-chain
  decision pending** — currently discovery-only, no npm exec).
- Environments hardening: restricted-view redaction
  (board-only verbatim reads shipped Phase 6 by contract),
  instance-admin writes, enums, rename, blast-radius DELETE
  gating, single-local TOCTOU (name-UNIQUE backstop exists).
- Remaining UI parity API groups: teams/skills catalogs,
  company import/export, decisions, responsibilities, cases,
  connections, artifacts, chat, workspaces, search.
- `paperclip_runner` PRP coordinator + runnerd mega-slice.
- Postgres live proof for migrations 0006–0013 (needs
  owner-authorized instance — never touch an existing one
  without consent; concurrent-first-boot migration advisory
  lock also still deferred).

Known smaller residuals: ACP for claude/codex/gemini/kimi is
fake-harness proven only (grok ACP is the live-proven one);
cursor_cloud proven against loopback stub only; WS pre-connect
activity snapshot window is newest-200 and `activity.logged`
`runId` is null; grok ACP emits no usage (correctly absent);
`cargo audit` unmaintained-`chrono` warning via rmcp tree.

## 9. Owner decisions outstanding (ask, do not assume)

1. Plugin `http.fetch` SSRF seam: policy (deny-private vs
   allowlist), redirects, body cap, proxy-env handling.
2. Plugin npm install + `manifest.js` dynamic import:
   supply-chain go/no-go (upstream executes package code at
   load; Rust currently never does).
3. Any live Postgres instance for migration proof (consent +
   connection details) — otherwise it stays deferred.
4. Any future real vendor-CLI/API runs beyond the capped grok
   close-out protocol (each needs explicit consent).

## 10. Resume checklist (first actions in the herdr session)

1. Read this file, `BACKLOG.md`, and
   `docs/reviews/2026-12-09-phase7-review.md`; skim
   `docs/plans/2026-12-09-phase7-contract.md` section 11 gates.
2. `git log --oneline -3 && git status --porcelain` (expect
   only the 4 untracked tooling dirs), `cat VERSION` (0.1.8),
   `df -h /`.
3. Re-run gates before trusting them:
   `CARGO_HOME=/tmp/pl-cargo-home cargo test --workspace`
   (expect 576 + any handoff-doc-only delta = 576),
   `cargo clippy --workspace --all-targets -- -D warnings`,
   `cargo fmt --all --check`.
4. On "proceed phase 8": run the section-6 workflow shape with
   Phase 8 slices from BACKLOG; ask the section-9 decisions only
   where a slice blocks on them (proceed with the bounded
   slices that do not).
5. Standing owner rules live in `~/.claude/rules/` (playbook
   v0.1.32) and `README.md` credits — upstream Paperclip
   (MIT, © 2025 Paperclip AI) must stay credited in any README
   or docs change. This migration was built with
   Muse/ember models; keep that disclosure accurate.

End of handoff.
