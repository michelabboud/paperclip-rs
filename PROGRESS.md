# Progress

- 2026-12-09 — Research complete: 8 parallel lanes over upstream
  (`d3d3628`, v0.3.1) covering API (~1,222 routes), schema (354 tables),
  adapters/heartbeat, UI (89 pages), CLI, security/governance, plugins/MCP,
  config/deployment. Workflow diagram written (docs/workflow-diagram.md).
- 2026-12-09 — Design chosen: axum/tokio/sqlx stack at latest stable
  (live-verified), Postgres prod + embedded SQLite dev, React SPA kept,
  process/http adapters first. Vetting report + ADR 0001 written.
- 2026-12-09 — `paperclip-domain` crate real: upstream status vocabularies,
  entities, checkout/budget invariants.
- 2026-12-09 — Design review (2 reviewers + schema): blockers fixed
  (RFC3339 wire format, spent-cents conversion, checkout predicate,
  CSRF/host/shutdown rulings). See docs/reviews/2026-12-09-design-review.md.
- 2026-12-09 — Phase 1 built: paperclip-db (24-table portable schema,
  atomic checkout), paperclip-adapters (process/http), paperclip-server
  (core /api routes, heartbeat dispatcher, routines ticker, static UI),
  paperclip-cli (run/onboard/doctor/env + core verbs). 105 workspace
  tests green, clippy clean, cargo audit 1 allowed warning (transitive
  chrono via cron crate), live TCP smoke PASS (company→issue PAP-1→wake→
  succeeded run). Final security+correctness reviews ran; all Highs fixed
  (see docs/reviews/2026-12-09-phase1-review.md). 130 tests green.
- Ports: troll claims PORT_SERVER=3100, PORT_UI=10000. Databases: never
  an existing PG/Redis without owner consent (embedded SQLite default).
- 2026-12-09 — Phase 1.5 built: migrations 0002–0004 (users/sessions/
  board claims, secrets, run tokens) + store ops; browser-session and
  board-key auth in the actor extractor with run-JWT branch (run-row
  binding, constant-time hash compare, `X-Paperclip-Run-Id` check);
  auth routes (sign-up/sign-in/sign-out/get-session/profile/board-claim)
  with per-IP rate limiting and first-admin claim; hand-rolled HS256
  run tokens minted in heartbeat, injected as `PAPERCLIP_RUN_TOKEN`
  after config env, hash stored per run; `local_encrypted` secret
  provider (HKDF-SHA256 + AES-256-GCM) and secrets routes
  (CRUD/resolve, reveal board-only, audited); domain redaction walker
  applied to audit/activity writes. 173 workspace tests green, clippy
  `-D warnings` clean, `cargo audit` clean (319 deps), live TCP smokes
  PASS (anonymous Phase 1 flow + authenticated sign-up → secret →
  wake → run-token API access → tamper rejected). Review pending at
  commit time; see docs/reviews/ for the Phase 1.5 review file.
- 2026-12-09 — Phase 1.5 reviews (security + correctness) against
  `9309ebe`: crypto paths sound; authorization defects found (open
  sign-up = board for every registrant, strict mode not gating
  resolve, board-claim redemption race, email/first-admin Postgres
  races, migration atomicity). All Critical/High fixed same day
  (membership-enforced board actors, claim CAS + attempt caps,
  unique indexes, strict resolve + audit, AAD-bound secrets,
  read-only board-key enforcement, config validation), residuals
  documented in docs/reviews/2026-12-09-phase15-review.md. 197
  workspace tests green, clippy/audit clean, both live smokes PASS.
- 2026-12-09 — Phase 2 built via Workflow fan-out (4 research lanes,
  architect contract, shared core, Claude/Codex and Gemini/OpenCode
  lanes, integration tests, security+correctness reviews): typed
  vendor CLI adapters for claude_local/codex_local/gemini_local/
  opencode_local on a shared argv-only runner (env_clear, redaction
  hold-back, process-group timeout/cancel, descendant sweep incl.
  setsid grandchildren), streamed-output parsers with session/usage/
  cost mapping, bypass gates default OFF. Coordinator fixed the
  security review's remaining blockers before commit: Gemini
  cross-list --approval-mode yolo denylist evasion, Codex
  danger-full-access sandbox requiring the gate, OpenCode runtime
  config symlink refusal, --prompt value redaction. Contract:
  docs/plans/2026-12-09-phase2-vendor-adapter-contract.md. 298
  workspace tests green, clippy/audit clean, both live smokes PASS.
  No real vendor CLIs were invoked (fake executables only); no
  existing database touched.
- 2026-12-09 — Phase 3 built via Workflow max fan-out (15 agents):
  typed adapters cursor/grok_local/kimi_local/pi_local on the Phase 2
  cli_common substrate, hermes_gateway REST+SSE adapter (SSRF-guarded,
  poll-authoritative, stub-tested), adapter catalog routes with
  scalar-only config descriptors, and WebSocket live events with
  pre-upgrade auth plus per-tick revalidation. Security review fixes
  landed in-workflow (revalidation, mapped-IPv6 SSRF) and by the
  coordinator (unconditional metadata refusal for DNS-resolved hosts,
  ?token= URI log redaction, list_activity_since cursor, dead vendor
  catalog copies removed). MCP deferred (rmcp unverified, upstream
  stdio-only); deferred protocols stay unregistered by design. 393
  workspace tests green, clippy/audit clean, both live smokes PASS.
  See docs/reviews/2026-12-09-phase3-review.md.
- 2026-12-09 — Phase 4 built via Workflow max fan-out (15 agents):
  MCP stdio server in the CLI (rmcp 3.12.1, 14 tranche-1 tools),
  bounded plugin host in the server (argv-only NDJSON workers,
  capability gate, crash caps), hermes_local CLI adapter,
  openclaw_gateway WS adapter (Ed25519 device auth, stub-verified),
  acpx_local tombstone parity. ACP/cursor_cloud/paperclip_runner
  remain contract NO-GOs (no Rust-callable wire). Security blockers
  fixed in-workflow with mutation-proven tests (plugin proxy
  credential stripping, hermes -q prompt redaction); coordinator
  fixed one clippy lint. 459 workspace tests green, clippy clean,
  audit exit 0 over 371 deps (1 unmaintained warning: chrono via
  rmcp; zero vulnerabilities), both live smokes PASS. See
  docs/reviews/2026-12-09-phase4-review.md.
- 2026-12-09 — Phase 5 built via Workflow max fan-out (15 agents):
  MCP tranche 2 (7 tools → 21 total, additive patch_json; no server
  edits needed), hand-rolled ACP engine (claude/codex/gemini/kimi,
  DENY-all permissions, mcpServers=[], fake-agent proven),
  cursor_cloud via runner-driver HTTP/SSE API (loopback-stub proven),
  plugin completion (migrations 0006/0007 state+entities with
  capability gates, board-gated canonical-contained UI serving,
  node_modules discovery-only). paperclip_runner stays NO-GO
  (coordinator/PRP-only). Two security-review BLOCKERs fixed
  in-workflow with mutation-proven tests (gemini --version probe
  env_clear; plugin worker path canonical containment). Zero new
  dependencies. 503 workspace tests green, clippy `-D warnings`
  clean, cargo audit 0 vulnerabilities (1 unmaintained warning:
  chrono via rmcp), both live smokes PASS. See
  docs/reviews/2026-12-09-phase5-review.md.
- 2026-12-09 — Phase 6 built via Workflow max fan-out (16 agents):
  grok_local retargeted to the merged Grok Build 2.0.15 unified
  binary (forensics on the installed binary: ~/.local/bin/grok →
  agent-host; stream-json parser rewrite, equals-form
  --single=/--resume= argv, retired grok-build omit-sentinel,
  permissionMode enum + closed-gate bypassPermissions Config
  error, session split resume/new/fork/continue, bounded 2s
  --version probe rejecting legacy grok); cursor kept
  byte-identical as legacy (comment-only marking, contract
  §4.6). MCP tranche 3: 7 tools → 28 total (guarded
  paperclipApiRequest + approval links/comments; migration 0008;
  fetch-then-require_company). Plugin events bus
  (events.emit/subscribe, caps checked first, try_send delivery,
  clear on EOF/stop; http.fetch stays -32004 pending owner SSRF
  seam decision). Environments core registry CRUD (migration
  0009, board-only). Lane D store ops never landed — handlers
  keep documented pool-SQL helpers as the swap point. Security
  review: no blockers. Correctness review's 4 blockers
  adjudicated contract-mandated (dissent recorded); gap-fix
  fixed 3 real defects with mutation-proven tests (grok probe
  UTF-8 truncate panic, whitespace emit name, cross-company
  link-row leak). Coordinator verified first-hand: grok
  --version = 2.0.15 [unified]; live stream-json wire shape
  remains fake-pinned only (contract §4.1 spike is fake-harness
  by design). Zero new deps. 537 workspace tests green, clippy
  `-D warnings` clean, cargo audit 0 vulnerabilities (1
  unmaintained warning: chrono via rmcp), both live smokes PASS.
  See docs/reviews/2026-12-09-phase6-review.md.
- 2026-12-09 — Phase 7 built via Workflow max fan-out (16 agents):
  grok `models` forensics (grok-build not a listed model id;
  APPLY-NARROW verbatim-pass), grok ACP fake spike PASS then
  wiring (`grok agent stdio` spawn arm, deny-all), catalog claim
  reverted by gap-fix pending the real-handshake gate. MCP
  tranche 4: 9 tools → 37 (documents core + board locks,
  interactions create/list core; migrations 0010/0011).
  Lane D store swap landed: 11 pinned db ops + handler swaps +
  DB-half tests; approval-link gate tightened to upstream
  parity (board/CEO/canCreateAgents). Plugin per-company
  `config.get` on minimal invocation context (migration 0013,
  board PUT route). Workspace-preferences API slice (0012).
  Security review: no blockers. Correctness: supportsAcp
  two-gate violation fixed by revert; document write races now
  409 with regression tests. Coordinator ran both consented
  grok checks at close-out: 4.4A stream-json live run exit 0
  (parser widened additively for `cacheReadTokens` +
  `request_id`, recorded deviation); 4.4B real ACP handshake
  through the wired adapter PASS (protocolVersion 1, session,
  end_turn, no usage fabricated) → `supportsAcp` re-flipped
  true for grok_local. Zero new deps. 576 workspace tests
  green, clippy `-D warnings` clean, cargo audit 0
  vulnerabilities (1 unmaintained warning: chrono via rmcp),
  both live smokes PASS. See
  docs/reviews/2026-12-09-phase7-review.md.
- 2026-12-09 — Phase 8 built via Workflow max fan-out (16 agents):
  MCP tranche 5 (7 tools \u2192 44 total: heartbeat-context tier-1
  read-model, skills list 0014, execution-workspace read 0015,
  connections loud-only), interaction resolve/wake slice
  (sourceRunId tightening, resolver evaluator, terminal-once
  CAS, post-commit wake; 0016 claim+delivery tx), document
  DELETE + agent locked-redirect, plugin http.fetch strict
  SSRF seam + spawn-per-company binding (no production trigger
  yet) + lifecycle inbox (0018) + set_plugin_config atomic
  upsert, environments hardening (restricted-view redaction,
  instance-admin writes, blast-radius DELETE; 0017),
  grok HOME env fix in heartbeat, residuals: routine webhook
  HMAC fire bounded slice, egress read redaction,
  credential-shaped adapter_config reject, WS runId, OpenClaw
  Debug redaction, CGNAT/reserved SSRF ranges. Security: no
  blockers; correctness S7 FAIL fixed in gap-fix with
  mutation-proven tests. Zero new deps. 624 workspace tests
  green, clippy `-D warnings` clean, cargo audit 0
  vulnerabilities (1 unmaintained warning: chrono via rmcp),
  both live smokes PASS. See
  docs/reviews/2026-12-09-phase8-review.md.
- 2026-12-09 — Phase 9 built via Workflow max fan-out (16 agents):
  plugin per-company explicit spawn trigger (boot seed +
  start/stop/restart routes; secrets.resolve DEFER-LOUD, audit
  proved no bindings substrate), evaluator E1 pure-fn widening
  (producers deferred, fail-closed), document annotations AV1
  (0019, anchor verify/remap) + reference sync RS1 (0020,
  related-work read), sourceTrust FIRM-DEFER with re-entry
  terms, env instance setters + webhook bearer/github/app
  modes with receipts (none mode deliberately not shipped),
  skills detail/categories + skills/teams catalog reads,
  CLI service core (byte-pinned unit renderers, dry-run,
  run --instance) + JSON config compat (TOML premise corrected)
  + Budget B1 breakdowns, paperclip_runner NO-GO reaffirmed
  with loud coordinator-required fallback fix. Security: no
  blockers; correctness HEAD-archive partials superseded by WT
  bodies; env-setter IN defect cured by gap-fix. Zero new deps.
  691 workspace tests green, clippy `-D warnings` clean, cargo
  audit 0 vulnerabilities (1 unmaintained warning: chrono via
  rmcp), both live smokes PASS. See
  docs/reviews/2026-12-09-phase9-review.md.
- 2026-12-09 — Phase 10 built via Workflow max fan-out (16 agents):
  responsibilities core (0023, flag-gated), decisions bounded
  core (0024, HMAC-signed spec, effectsDeferred honest),
  cases bounded core (0025), portability export+preview
  (scrub hardened by gap-fix), plugin secrets.resolve
  bindings (0026) + declaredTools/Jobs, finance B2 (0021),
  skills subset (0028), webhook dedup (0027; none mode
  reverted to 422 — D1 unrecorded), runner SPIKE PASS
  fake-only (production coordinator still NO-GO), sourceTrust
  S10 DEFER-LOUD coordinator adjudication (0022 inert, fused
  slice to Phase 11; renumber would violate no-destructive).
  Security/correctness BLOCKERs fixed in gap-fix with
  mutation proofs. Zero new crates. 774 workspace tests green,
  clippy `-D warnings` clean, cargo audit 0 vulnerabilities
  (1 unmaintained warning: chrono via rmcp), both live smokes
  PASS. See docs/reviews/2026-12-09-phase10-review.md.
- 2026-12-09 — Phase 11 built via Workflow max fan-out (16 agents):
  S10 sourceTrust FUSED (resolver, snapshot retain-writer with
  enqueue forge-strip, board-only policy writers, stamping,
  reader-relative redaction; 0029), cases documents+labels
  (0030/0031), decisions effects bounded core (comment +
  status types execute; rest loud), import apply bounded
  single-tx company+agents (; secret rebind gap-fixed),
  teams install agents-only over vendored bodies (31 dirs,
  sha256-pinned), skills files read, static CIMD route,
  final inventory audit artifact (1282 upstream routes:
  187 present + 28 divergent-bounded, 752 absent-feasible
  in 102 slices, 252 substrate-deferred). Runner production
  NO-GO (Phase-12 gate checklist). Security BLOCKERs
  (workspace-policy self-escalation, effects flag, secret
  rebind) fixed in gap-fix with mutation proofs. 850 tests
  enumerated; two known parallel-load flakes isolated-green
  (adapters 222-suite; ETXTBSY plugin spawn). Clippy clean,
  audit 0 vulnerabilities, both smokes PASS. See
  docs/reviews/2026-12-09-phase11-review.md.
- 2026-12-09 — Live scenarios: 10/10 PASS against checkpoint/0.1.12
  binary on troll-claimed port 3100 (temp PAPERCLIP_HOME, fake
  process adapters, authenticated board session): health/session,
  company isolation, secret hygiene + credential-config reject,
  comment/reference-sync/document/annotation, wake+run+locks+costs,
  run-token auth + heartbeat-context + MCP stdio 44 tools,
  interaction accept+wake+409 replay, sourceTrust quarantine
  lifecycle (stamp/raw/redact-after-clear), decision decide+effect
  executed, webhook HMAC bad-401/good-202. TS comparison at
  source-shape level (no pnpm/node_modules upstream; live TS boot
  not attempted). Script committed at scenarios/pc-scenarios.py,
  record at docs/reviews/2026-12-09-scenarios.md.
- 2026-12-09 — Phase 12 built (16-agent workflow + gap-fix):
  chat ingress bounded core (0034; Slack/GitHub HMAC ingress,
  publications/other providers loud 422, 48 mgmt routes 404),
  access Tier A (0035; 26 methods, multi-admin parity D12-1,
  invite-grant clamp gap-fix), secrets SECRETS-A (0036; rotate,
  metadata PATCH split, usage, catalog, owner-only user-scope
  cure), case annotations (0037 rebuild exactly-one; 7 routes),
  import wave-2 projects (single-tx apply, export deferred),
  skills writes subset + decisions assign_issue (D12-4).
  Security BLOCKERs (access smuggling, chat null trust,
  secrets owner) all fixed in gap-fix with mutation proofs;
  revoke-current functional. 894 tests enumerated, 0 failed;
  clippy/fmt clean, audit 1 allowed; both smokes PASS;
  scenarios 10/10 at 0.1.14. See
  docs/reviews/2026-12-09-phase12-review.md.
- 2026-12-09 — Phase 13 built (13-agent workflow, DB lane
  first alone): secrets providers+configs (0038; discovery/
  remote-import loud 422), user-secret definitions+me values
  (0039), issues diagnostics/activity/recent/presence/
  verdicts (0040; resolve-from-comment deferred loud),
  access onboarding + cli-auth (0041), chat fail-closed
  mention gate + limiter eviction (ADJ-3/ADJ-4 reverted to
  contract pins by gap-fix after Lane C brief-override),
  decisions resolve_blocker. Identity guards (nil-user board
  actor 401 on decide + presence) fixed in gap-fix with
  mutation counterfactuals. 948 tests enumerated, 0 failed
  (one flake, clean reruns); fmt/clippy clean, audit 1
  allowed; both smokes PASS; scenarios 10/10 at 0.1.15.
  Per-phase cleanup adopted (cargo clean + /tmp sweep after
  commit). See docs/reviews/2026-12-09-phase13-review.md.
- 2026-12-09 — Phase 14 built (13-agent workflow, smaller
  chunk): verdict-create reachability (CORE_KINDS+validator;
  qualityReview loud 422), decisions create_issue
  (NewIssue.blockedByIssueIds + in-tx helper + executor;
  gap-fix added origin-intersection + decider tasks:assign
  guards beyond the contract pin, mutation-verified),
  skills DELETE deferred loud (store ops landed unused;
  coordinator U14-2 accepts bounded guard conditional on
  in-tx recheck — Phase 15 wiring). Zero routes/migrations/
  deps delta. 974 tests enumerated, 0 failed; fmt/clippy
  clean, audit 1 allowed; smokes PASS; scenarios 10/10 at
  0.1.16. See docs/reviews/2026-12-09-phase14-review.md.
- 2026-12-09 — Phase 15 built (11-agent workflow): skills
  DELETE wired under U14-2 (guarded tx delete; gap-fix
  slug-normalized usage matcher) and decisions
  cancel_issue_tree (BFS signed descendant scope; gap-fix
  fail-closed origin halves at create 403 + executor deny,
  fixing security HIGH with mutation proofs). Zero routes/
  migrations/deps delta. 1006 tests enumerated, 0 failed;
  fmt/clippy clean, audit 1 allowed; smokes PASS; scenarios
  10/10 at 0.1.17. See docs/reviews/2026-12-09-phase15-review.md.
- 2026-12-09 — Phase 16 built (11 agents + journal resume
  after a script-bug failure post-INT): origin halves for
  comment/status/resolve_blocker/assign (X1 CLEAN both
  reviews; all six effect types guarded), secrets
  access-events 0042 + funnel at five decrypt sites and
  agent-me reduced core (X2; correctness BLOCKER on INT
  sites fixed by gap-fix with counterfactuals, manifest
  forge strip). Coordinator rulings: X16-1 accepted,
  twin-pin ratified, naming accepted, X16-8/X16-9 carried.
  1031 tests enumerated, 0 failed; fmt/clippy clean, audit
  1 allowed; smokes PASS; scenarios 10/10 at 0.1.18. See
  docs/reviews/2026-12-09-phase16-review.md.
- 2026-12-09 — Phase 17 built (11-agent workflow): Y1
  create_issue alignment PASS clean in both reviews (X16-8
  closed), Y2 secrets proposals reduced core (0043; six
  routes, single-tx approvals). Gap-fix relocated Y1 tests
  per contract (stub deleted by coordinator), tightened
  binding resolver to definition-admin (HIGH, mutation-
  proven; supersedes board-only pin, coordinator-ratified),
  closed orphan-secret race, fixed strict stamp-less
  execute. Coordinator ratified merged catalog row.
  1061 tests enumerated, 0 failed; fmt/clippy clean, audit
  1 allowed; smokes PASS; scenarios 10/10 at 0.1.19. See
  docs/reviews/2026-12-09-phase17-review.md.
- 2026-12-09 — Phase 18 built (11-agent workflow, INT
  zero-edit): issues substrate 0044 PASS substrate-only
  (create stamps server-derived, comment attribution,
  conversation branch; resolve-from-comment deferred with
  Blockers A-D), import goals wave PASS post-gap-fix
  (participant gate + parent-cycle guards fixed with
  mutation proofs). Coordinator ratified Z18-1..9 and
  test-placement deviations; catalog wording left as-is.
  One new flake (SELECT* vs 0044 ALTERs) carried to Phase
  19. 1096 tests enumerated, 0 failed; fmt/clippy clean,
  audit 1 allowed; smokes PASS; scenarios 10/10 at 0.1.20.
  See docs/reviews/2026-12-09-phase18-review.md.
- 2026-12-09 — Phase 19 built (10-agent workflow, INT
  zero-edit): A1 SELECT* hardening PASS (full 164-site
  sweep to explicit final-schema lists; deterministic
  0043→0044 harness + 50/50 flake protocol — the phase8
  race root cause is fixed), A2 import issues wave PASS
  post-gap-fix (preview issuePlans, single-tx apply with
  comments/timestamps, recurring aborts loud 422; manifest
  authorUserId attribution forgery MEDIUM fixed at store,
  mutation-proven). Coordinator ratified A19-1..9 defaults,
  the 9-vs-5 mechanical flips, and Store::from_pool kept;
  one server SELECT* (`routes_cases.rs:350`) deferred loud.
  1118 tests enumerated; coordinator full run 1117 passed
  + 1 ETXTBSY flake (isolated-green); fmt/clippy clean,
  audit 1 allowed; smokes PASS; scenarios 10/10 at 0.1.21.
  See docs/reviews/2026-12-09-phase19-review.md.
- 2026-12-09 — Phase 20 built (11-agent workflow + follow-up
  review workflow after a quota kill): B1 SELECT* closure
  PASS (routes_cases.rs:350 explicit list discharging A19-2,
  plus 8 dotted-star `SELECT x.*` sites expanded under
  ruling B20-D — workspace star grep now zero in all forms),
  B2 skills rename PASS post-gap-fix (+1 route: board-only
  POST rename, single-tx store with upstream append-version
  semantics per amendment B20-A, collision/OCC byte-exact).
  Security MEDIUM (deferred-tx guard race in rename) fixed
  with serialized begin + mutation-proved S10 test;
  correctness COMPLIANT; census PASS (266/350 recounted).
  Coordinator ratified B20-A..D as corrected by review
  (§12). 1139 tests enumerated, 0 failed; fmt/clippy clean,
  audit 1 allowed; smokes PASS; scenarios 10/10 at 0.1.22.
  See docs/reviews/2026-12-09-phase20-review.md.
- 2026-12-09 — Phase 21 built (11-agent workflow + §12
  amendment + resume after BLOCKED/muse-wonder routing
  failure): C1 secrets declarations mediation PASS
  post-gap-fix (migration 0045; sync/get/find ops +
  widened apply with verbatim user_secret_ref, serialized
  begins; proposer-keyed create fallback with uniform
  404 surface, DEFER const retired). DB lane correctly
  BLOCKED on a third unlisted migration pin; coordinator
  authorized the flip + V-diff rulings (B21-1..7) before
  relaunch. C2=NONE ratified (chat staging ledger 0046 +
  skills legacy import queued Phase 22+). Gap-fix
  self-review fixed 1 MEDIUM (LIKE case-sensitivity),
  mutation-proved. muse-wonder + muse-wonder-1.1 both
  absent from session catalog — reviews fell back to
  labeled self-review. 1158 tests enumerated, 0 failed;
  fmt/clippy clean, audit 1 allowed; smokes PASS;
  scenarios 10/10 at 0.1.23.
  See docs/reviews/2026-12-09-phase21-review.md.
- 2026-12-09 — Phase 22 built (11-agent workflow): D1 chat
  publications staging ledger PASS post-gap-fix (migration
  0046; create widened + status/replay/resolve new, catalog
  269/353; dispatch deferred loud via redacted_error preset,
  rows never worker-claimed). Reviews: security 2 MEDIUM +
  correctness COMPLIANT; gap-fix fixed both MEDIUMs at root
  (atomic board-arm staging op + staging payload projection,
  both mutation-proved). D2 heartbeat guard deferred by
  sequencing (V2 pinned feasible; pairs with sync writers
  next phase). Coordinator ratified D22-1..7 + projected
  payload + local-board fallback (§13). 1183 tests
  enumerated, 0 failed; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.24.
  See docs/reviews/2026-12-09-phase22-review.md.
- 2026-12-09 — Phase 23 built (workflow): E1 chat foundation
  PASS post-gap-fix (migration 0047, 12 store ops, 8 routes on
  7 paths, catalog 276/361; principals upserted at ingress,
  links not consulted deferred loud) + E2 heartbeat guard-only
  (user_secret_ref resolution verbatim, optional-omits /
  required-fails-run; sync writers deferred Phase 24). Reviews:
  security 1 MEDIUM (preview token in request logs) +
  correctness 1 MEDIUM (confirm different-user unreachable);
  gap-fix fixed both at root, mutation-proved. Coordinator
  ratified E23-1..10 + review ratifications (§13). 1213 tests
  enumerated, 0 failed; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.25.
  See docs/reviews/2026-12-09-phase23-review.md.
- 2026-12-09 — Phase 24 built (11-agent workflow): W1
  declaration sync writers PASS (agent create/update collect
  + resolve + replace-all sync via Phase-21 op; unknown-key
  404 verbatim pre-commit; E24-2 no-shared-tx divergence;
  B21-7 discharged agent arm) + S1 skills legacy PASS local
  arm (0048 source columns + upsert + POST import; remote
  arms loud 422 SSRF-deferred; catalog 277/362). DB lane
  BLOCKED correctly on unlisted ledger flips → SRV-S1 landed
  pinned spec → E24-11 ratified. Reviews: correctness 3
  MEDIUMs gap-fixed mutation-proved; security MEDIUM-1
  (E24-9 boundary gate) deferred loud as named hardening.
  1236 tests enumerated, 0 failed; fmt/clippy clean, audit
  1 allowed; smokes PASS; scenarios 10/10 at 0.1.26.
  See docs/reviews/2026-12-09-phase24-review.md.
- 2026-12-09 — Phase 25 built (11-agent workflow): G1
  boundary gate PASS shipped halves (realpath + cache
  exclusion + approved roots verbatim; provenance half
  deferred loud E25-2; E24-9 MEDIUM discharged in part) +
  G2 plain secret_ref twin PASS (sync op on 0026, collector
  + validation parity; E24-1 discharged). INT compile-RED
  (missing E25-6 read op) → gap-fix landed op + S7 GUID
  gate, both mutation-proved; coordinator ratified E25-10/
  E25-11. Coordinator clippy fix (.rfind). 1262 tests
  enumerated, 1261 passed + 1 isolated-green gemini flake;
  fmt/clippy clean, audit 1 allowed; smokes PASS; scenarios
  10/10 at 0.1.27.
  See docs/reviews/2026-12-09-phase25-review.md.
- 2026-12-09 — Phase 26 built (11-agent workflow): L1
  log-redaction sweep PASS exact ({token,code} dropped on
  all paths, decoded-key match; Phase-23 carry discharged)
  + C1 chat lifecycle PASS subset {finish, test-status}
  (narrow 0049 test_started_at + 1 read op; E26-6 dropped
  divergences recorded; catalog 279/364). Reviews both
  COMPLIANT; gap-fix no-op. 1287 tests enumerated, 0 failed
  (flake absent); fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.28.
  See docs/reviews/2026-12-09-phase26-review.md.
- 2026-12-09 — Phase 27 built (11-agent workflow): L2
  path-segment log redaction PASS exact (6 templates,
  E27-1) + P1 provenance substrate/gate PASS (0050 +
  2 read ops + 3-root scan, E27-2 surface order; producers
  + decideReads deferred loud; E25-2 discharged for
  gate+substrate). Reviews both COMPLIANT; gap-fix zero
  edits (LOWs only, §12-bound STOPs respected). 1298 tests
  enumerated, 0 failed; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.29.
  See docs/reviews/2026-12-09-phase27-review.md.
- 2026-12-09 — Phase 28 built (11-agent workflow): P2
  provenance consumers PASS (fork verbatim inherit, 2
  public_link guards, import carry; E28-5/6/7) + T1
  compensation PASS via gap-fix (T1 lane BLOCKED on
  ordering → reviews caught → gap-fix landed on E28-9 op;
  create purge-both, patch snapshot-restore; E28-10 parity
  record). 1305 tests enumerated, 1304 passed + 1
  isolated-green timing flake; fmt/clippy clean, audit 1
  allowed; smokes PASS; scenarios 10/10 at 0.1.30.
  See docs/reviews/2026-12-09-phase28-review.md.
- 2026-12-11 — Phase 29 built (workflow; INT/reviews died on
  provider quota, coordinator substituted inline + bounded
  self-review, recorded loud): H1 hire compensation PASS
  (create-pending + portability sibling chains, trigger
  tests) + X1 create shared-tx PASS (composed op, both PG
  keys, 4 tests flipped to rollback; patch stays
  compensated). 1311 tests enumerated, 0 failed;
  fmt/clippy clean, audit 1 allowed; smokes PASS; scenarios
  10/10 at 0.1.31.
  See docs/reviews/2026-12-09-phase29-review.md.
- 2026-12-11 — Phase 30 built (11-agent workflow, DB-first
  ordering): U1 patch shared-tx PASS (composed update op,
  snapshot/restore deleted; E24-2 discharged for patch) +
  H2 approval-in-tx PASS create path (approval + org fold
  into composed tx; portability excluded E30-8). Reviews
  both COMPLIANT; gap-fix zero edits. 1315 tests enumerated,
  0 failed (flakes passed in-run); fmt/clippy clean, audit
  1 allowed; smokes PASS; scenarios 10/10 at 0.1.32.
  See docs/reviews/2026-12-09-phase30-review.md.
- 2026-12-11 — Phase 31 built (11-agent workflow, DB-first):
  S2 skill-sources DB subset PASS as bounded (0051 both
  tables; adopt binding-only no-stamp per E31-5; 4 routes,
  catalog 283/368) + H3 portability approval-in-batch PASS
  (in-tx approvals, whole-batch rollback, compensation
  deleted; E30-8 discharged). Reviews both COMPLIANT;
  gap-fix zero edits (11 LOWs deferred). 1329 tests
  enumerated, 0 failed at coordinator gates; fmt/clippy
  clean, audit 1 allowed; smokes PASS; scenarios 10/10 at
  0.1.33.
  See docs/reviews/2026-12-09-phase31-review.md.
- 2026-12-11 — Phase 32 built (11-agent workflow, DB-first):
  K1 connections substrate PASS store-only (0052 exact DDL,
  no application_id; apply op with in-tx row read,
  normalization, manual company arm, both PG keys) + S3
  sync-worker op PASS store-only (GitHub-only corrected
  reading; admit caps → selection → reuse-or-create →
  guarded link → exact-match stamp as recorded divergence).
  Zero routes. Reviews: security LOW-only; correctness one
  process MEDIUM (fifth ledger file) ratified E32-9;
  gap-fix zero edits. 1344 tests enumerated, 0 failed at
  coordinator gates; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.34 (S8 500s on first
  runs traced to disk pressure — 12G free — not a regression;
  three clean reruns).
  See docs/reviews/2026-12-09-phase32-review.md.
- 2026-12-11 — Phase 33 built (13-agent workflow, DB-first):
  W worker trigger PASS as bounded (5s ticker, global-10
  budget, authorize callback, projects-only stamp guard,
  per-binding tx isolation; LOW-1/2/3 discharged) + C
  connection reads PASS as bounded (board-only list/get,
  6-key projection, catalog 285/370). Reviews: security
  MEDIUM = BLOCKED platform re-decide arm (no decide()
  substrate; carried loud), correctness COMPLIANT; gap-fix
  skipped by script data-read miss, coordinator
  dispositioned inline. 1363 tests enumerated, 0 failed at
  coordinator gates; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.35.
  See docs/reviews/2026-12-09-phase33-review.md.
- 2026-12-11 — Phase 34 built (14-agent workflow, DB-first):
  A authorization substrate PASS as bounded (pure decide()
  for project:read + skill_config:update over preloaded
  inputs; 0053 project_access_members) + W worker platform
  arm PASS with D-W2 carve-out (E33-6 MEDIUM discharged for
  ordinary revocation) + AD adopt project:read gate PASS
  (masked 404 pre-tx + in-tx callback). Correctness 2
  BLOCKERs on E34-5 scope reduction — gap-fix flipped to
  upstream :500-501 deny, amendment ratified; security
  agent-privacy MEDIUM fixed test-only; D-W2 accepted loud.
  1395 tests enumerated, 0 failed at coordinator gates;
  fmt/clippy clean, audit 1 allowed; smokes PASS; scenarios
  10/10 at 0.1.36.
  See docs/reviews/2026-12-09-phase34-review.md.
- 2026-12-11 — Phase 35 built (13-agent workflow, DB-first):
  V decideReads consumers PASS as bounded (batch loader +
  decide_reads + skill_access wired into list/resolve/
  detail/categories/provenance/sources/repositories/
  activity) + P fork retain clone landed (manual create +
  importFromUrl BLOCKED on scan/publish substrate) + L
  loader existence PASS (E34-14 stricter divergence
  ratified). Both reviewers shared one MEDIUM (UUID-ref
  absent-vs-invisible body oracle) — gap-fix skipped again
  by script notes blind spot; coordinator fixed inline
  (NotFound remap at both UUID arms + test) plus a
  clippy type-alias fix. 1418 tests enumerated, 0 failed
  at coordinator gates; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.37.
  See docs/reviews/2026-12-09-phase35-review.md.
- 2026-12-11 — Phase 36 built (12-agent workflow, DB-first):
  CW connection writes PASS as bounded (0054 minimal
  tool_applications parent + widened connections; create/
  update/archive ops; POST/PATCH/DELETE board-only with
  400/422/409/404 split; catalog 285/373) + DL scan/publish
  DISCOVERY discharged (§10 sizing M/L, DL-A..DL-D chunking).
  Correctness COMPLIANT; security MEDIUM body oracle +
  correctness MEDIUM test gap both FIXED inline by
  coordinator (gap-fix skipped third time via script notes
  blind spot). 1431 tests enumerated, 0 failed at
  coordinator gates; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.38 (after building
  the CLI binary the selective rebuild missed).
  See docs/reviews/2026-12-09-phase36-review.md.
- 2026-12-11 — Phase 37 built (13-agent workflow, DB-first):
  SCAN PASS after gap-fix (GitHubRead/Snapshot traits + pure
  scan core + inspect + classify + limiter pure port,
  fake-tested zero-network) + SCHEMA PASS after gap-fix
  (0055 entries + versions widening option-A no-FK + partial
  uniques; entries ops; parser full_name). Security 2
  MEDIUMs fixed by gap-fix; correctness 2 MEDIUMs reached
  only the coordinator (script fed gap-fix security-only)
  and were fixed inline + 9 clippy errors coordinator-fixed.
  1476 tests enumerated, 0 failed at coordinator gates;
  fmt/clippy clean, audit 1 allowed; smokes PASS; scenarios
  10/10 at 0.1.39.
  See docs/reviews/2026-12-09-phase37-review.md.
- 2026-12-11 — Phase 38 built (12-agent workflow, DB-first):
  PUB publish tx PASS as bounded (one-tx publish op exact
  upstream step order, storage-disabled inline; server
  selection/hash/key service) + HASH pinned byte-order
  (E37-10 CLOSED, V0-V11 golden vectors). Reviews 0
  BLOCKER; all 3 MEDIUMs gap-fixed with mutation proofs
  (pre-write caps, dangling skill_id retain, trust-arm
  test). 1502 tests enumerated, 0 failed at coordinator
  gates; fmt/clippy clean, audit 1 allowed; smokes PASS;
  scenarios 10/10 at 0.1.40.
  See docs/reviews/2026-12-09-phase38-review.md.
- 2026-12-11 — Phase 39 built (workflow; CORE inside SRV-MC
  lane): DL-C wiring PASS as bounded (MC manual create 201
  with strict allowlist, wire-hash ban, caps->422 mapping,
  actor-from-auth; IU importFromUrl managed GitHub arm with
  ref probe, visible dedup + HEAD-match, union-prev publish,
  legacy forms stay DEFERRED loud; ER detail entries widening
  + GET detail 404 pair). Security MEDIUM probe path
  injection fixed inline by coordinator (+ traversal test);
  catalog omission caught by recount gate, fixed inline
  (286/375). 1527 tests enumerated, 0 failed at coordinator
  gates; fmt/clippy clean, audit 1 allowed; smokes PASS;
  scenarios 10/10 at 0.1.41.
  See docs/reviews/2026-12-09-phase39-review.md.
- 2026-12-11 — Phase 40 built (workflow + parallel hexe
  subscription lanes): DL-D real adapters PASS as bounded
  (HTTP GitHub reader w/ decode-then-encode + status/retry
  mapping, hardened bare-fetch git snapshot uncached v1,
  limiter wired w/ sentinel keys E40-13 BLOCKED true keys,
  in-memory audit port, production install from
  PAPERCLIP_GITHUB_* config). Workflow reviews: security
  0/0/4LOW, correctness F1 MEDIUM; gap-fix mutation-proven
  fixes. Hexe ari-sol (subscription only; API dispatch
  stopped on owner instruction): security lane 4 fixes
  harvested (probe validation, commit integrity, diagnostic
  disclosure, probe bounds); correctness lane exit-9
  finalization — worktree identified, coordinator-harvested
  (null strictness, slug normalization, entrypoint
  re-inspection; E39-17/18/19 + MC-optional LOWs discharged).
  1578 tests enumerated (1564 + 1 load flake isolated-green);
  fmt/targeted clippy clean, audit 1 allowed; smokes PASS;
  scenarios 10/10 at 0.1.42 (2 pressure 8/10 runs first).
  Hygiene #4 mid-phase (cargo clean 32.1GiB, bridge replies).
  See docs/reviews/2026-12-09-phase40-review.md.
- 2026-12-11 — Phase 41 built (workflow DB->SVC->GLUE +
  parallel hexe ari-sol DL-D audit): per-connection grant
  resolution PASS as bounded (construction-bound true
  limiter keys, lazy per-candidate credential resolution,
  probe fallthrough + chosen-first rescan via gap-fix
  superseding interim pins, wire connectionId company
  fence 422; B1/B2/B3 + faithful status fallthrough
  BLOCKED fail-closed, worker deferred Phase 42). Reviews
  sec 0B/1M + correctness F1/F2 MEDIUM, gap-fix x10
  mutations. Hexe DL-D audit (exit20 sandbox-bind ESCALATE)
  harvested: validated base URL, task-local permit scoping,
  git runner ownership, one-pass audit scanners; blocked
  HTTP suites green here. 1616 tests enumerated, full
  suite 1616/0; fmt/clippy clean, audit 1 allowed; smokes
  PASS; scenarios 10/10 at 0.1.43.
  See docs/reviews/2026-12-09-phase41-review.md.
- 2026-12-12 — Phase 42 built (workflow DB->SVC->WIRE +
  reviews + gap-fix, parallel hexe ari-sol auth audit):
  worker publish swap-in PASS as bounded (budgets 0056,
  lease claims/link/stamps, checkCommit + oversized
  guard + per-skill authorize; B1 grants deferred
  fail-closed to Phase 43). Reviews sec F1 MEDIUM + F2-F4
  LOW, correctness F1 MEDIUM + F2/F3 MEDIUM-LOW + F4-F8
  LOW — all 12 gap-fixed mutation-proven. Hexe auth
  harvest coordinator-merged (limiter-before-decrypt,
  permit company+caller scoping, chosen-only stamps,
  Debug redaction; pairing-preserving stamp divergence
  recorded). 1671 tests enumerated, full suite 1670 + 1
  flake isolated-green; fmt/targeted clippy clean, audit
  1 allowed; smokes PASS; scenarios 10/10 at 0.1.44.
  See docs/reviews/2026-12-09-phase42-review.md.
- 2026-12-13 — Phase 43 built and released: connection grants
  (migration 0057), pinned-grant credential resolution,
  grant-pinned worker rows. Two review rounds blocked it: 12
  findings, then 9 on the fixes. Every one was checked against
  source; those not fixed are listed with their reason.
  PostgreSQL bind markers moved to BACKLOG.
  1725 workspace tests; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.45.
  See docs/reviews/2026-12-09-phase43-review.md.
- 2026-12-13 — Access release built (0.1.46, migration 0058):
  agent and board keys follow their owner's membership,
  plugin management and company creation need an instance
  administrator, joins issue only keys that work. Two review
  rounds blocked it: 12 findings, then 12 on the fixes. The
  second round found that upgrading would have disabled
  working keys; the migration now prevents that.
  1782 workspace tests; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.46.
  See docs/reviews/2026-12-13-access-release-review.md.
- 2026-12-13 — Phase 44 built (0.1.47, migration 0059): pause,
  resume, cancel and restore for issue trees. Two review rounds
  showed that proving every process had exited does not work;
  a 60-second lease replaced it (ADR 0002). The lease review
  found 11 points, and the review of its fixes blocked the
  release on Ctrl-C handling; all were confirmed and fixed.
  The release checks then exposed an older SQLite locking bug,
  also fixed.
  1884 workspace tests; fmt/clippy clean, audit 1 allowed;
  smokes PASS; scenarios 10/10 at 0.1.47.
  See docs/reviews/2026-12-13-phase44-review.md.
- 2026-12-13 — 0.1.49: cancelling an issue, or a tree through a
  signed decision, stops its running work. Stopping on a signed
  decision goes beyond upstream, which changes only statuses
  there. Developed by `gpt-6.2-sol` via hexe, reviewed by the
  coordinator against source and upstream; no separate review
  session. 1890 workspace tests; scenarios 10/10.
- 2026-12-13 — 0.1.50: test that a refused request never reaches
  a running instance plugin. The lane also examined recording the
  responsible person on runs and stopped: it needs new tables and
  changes who can do what. Draft plan written instead.
- 2026-12-14 — 0.1.51: both draft plans approved by the owner;
  contract written for GitHub sign-in, checked against GitHub's
  documentation and the existing grant code.
- 2026-12-14 — 0.1.52: measured the gap to the original (344 of
  1,172 routes served). Program in five waves, a guide for small
  models and plan P01. The format is tested on one plan before
  the others are written.
- 2026-12-17 — 0.1.54: clippy is clean on the database library
  and on every server target. The twenty library warnings and
  five server-test warnings from the parity batch are gone.
- 2026-12-17 — 0.1.53: the small-model lanes built every startable
  parity plan, migrations 0060–0074. The coordinator pointed the
  seven stale migration-count tests at 74. Sixteen plans remain
  blocked on prerequisite tables. Rust scenarios 10/10. See
  docs/handoffs/2026-12-17-handoff-parity-lanes-2.md.
- 2026-12-25 — the settings of agents have a history and can go back
  to earlier versions (P15). Reviewed; all tests but the seven stale
  migration pins pass.
- 2026-12-25 — agents have instruction files with a history, runs are
  told them and keep files of their own between tasks (P16). Three
  rounds of review; all tests but the seven stale pins pass.
- 2026-12-25 — a company can set up the agents that Paperclip brings
  along (W4-19). Reviewed; all tests but the seven stale pins pass.
- 2026-12-25 — short texts on how projects and workspaces stand (W4-28),
  and status cards that follow what somebody described (W4-16). Reviewed;
  all tests but the seven stale pins pass.
- 2026-12-25 — templates for work on cases, inbox rules for agents and
  managed agent profiles (W4-36, W4-37, W4-31). Reviewed; all tests but the
  seven stale pins pass.
- 2026-12-25 — one list of what waits for a person (W4-17, W4-13), and queues,
  urgency and a shelf for it (W4-14, W4-15). Reviewed; all tests but the
  seven stale pins pass.
- 2026-12-25 — claim, close and transfer what waits for a person (W4-18), and
  what was decided before. Reviewed; all tests but the seven stale pins pass.
- 2026-12-25 — decisions kept as training examples (W4-20). Reviewed twice;
  all tests but the seven stale pins pass.
- 2026-12-25 — W4-30, W4-08 and W4-35 landed (710a4c3; migrations 0141,
  0142): work under a responsibility, what ran for it, and its metrics with
  their readings. Three deep reviews of W4-30 and one of W4-35, all findings
  fixed or in BACKLOG.md. The rule of the activity feed names 40 % fewer tables,
  which repairs the feed for agents of a named person.
- 2026-12-25 — first part of W4-22 landed (43065e8; migration 0143): versions of
  a dashboard, and changes that agents make for a person. Reviewed; the two
  findings that could file work wrongly or delete twice are fixed with tests.
- 2026-12-25 — second part of W4-22 landed (9252c94; migration 0144): changing a
  dashboard by talking to an agent. Reviewed twice; an answer now wakes the
  agent of every task, and a proposal that is out of date does nothing.
- 2026-12-25 — W4-27 and W4-09 landed (e958a2e; migration 0145): how a
  responsibility stands, in words. Reviewed and accepted.
- 2026-12-25 — W4-26 landed: a person and an agent agree in a conversation on
  how a responsibility is measured (b137055).
- 2026-12-25 — W4-29 and W4-21 landed (462ea01): offers to repeat a task,
  agents that wake at their own interval, checks at each wake-up, and how much
  of the work runs by itself. Reviewed and accepted.
- 2026-12-25 — W4-25 landed (33a46be; migration 0146): a model of the company
  answers small questions of the server, and each call is booked.
- 2026-12-25 — W4-23 short acknowledgements by a quick model landed
  (fcd6408), after a second review. All tests pass but the 7 old ledger pins.
- 2026-12-25 — W4-32 landed (fc6d219; migration 0149): how a responsibility
  stands with the work under it, and its two summaries. Accepted after a
  second review. All tests pass but the 7 old ledger pins.
- 2026-12-25 — P05 and P06 landed (5034e0c): the counts in the sidebar, the runs
  that work now, how it stands with a task. Accepted in review. All tests pass
  but the 7 old ledger pins.
- 2026-12-25 — P29 and P32 landed (1c906ab): the audit of actions and its export,
  the documents of many tasks. Accepted in review. All tests pass but the 7 old
  ledger pins.
- 2026-12-25 — P17, P18, P19, W2-06, W2-07, W2-09 and W2-10 landed (f4317a3;
  migrations 0150 to 0154): logs and sessions of runs, silent runs, files of
  tasks, cases and workspaces, logos. Each accepted in review. All tests pass
  but the 7 old ledger pins.
- 2026-12-25 — P31, P24, P30 and P28 landed (b42bf85; migrations 0155 to 0157):
  pictures of agents and of the org chart, link previews, announcements. Each
  accepted in review. All tests pass but the 7 old ledger pins.
- 2026-12-25 — P17b, P17c and P37 to P52 landed (867f8a2; migrations 0158 to
  0163): what tasks and agents do together. Each accepted in review. All tests
  pass but the 7 old ledger pins.
- 2026-12-25 — P53 landed (d5f0f6a; migration 0164): programs from outside say who
  they are, and keys can be limited to some actions and channels. Accepted in
  review. All tests pass but the 7 old ledger pins.
- 2026-12-25 — P54 to P57 landed (3509859; migrations 0165 to 0167): channels with
  their members, posts and the log of events, following it, answers and labels.
  Each accepted in review. All tests pass but the 7 old ledger pins.
- 2026-12-25 — P58 and P59 landed (27012d0; migration 0168): programs take tasks for a
  while, complete, fail or release them, hand them on, assign, cancel and reopen
  them, and have them wait for others. Accepted in review. All tests pass but the
  7 old ledger pins.
- 2026-12-25 — P60 to P62 landed (2d7c828; migrations 0169 and 0170): programs ask on
  tasks and wait for the answer, have something posted later, and send data that
  is as a schema says. Each accepted in review. All tests pass but the 7 old
  ledger pins; one test of P62 expected too much and is corrected.
- 2026-12-25 — P63 to P73 landed (70e308b; migrations 0171 to 0176): programs make,
  read and change many tasks and keep data on the board, the server hands tasks of
  a channel out, copies its database by itself and holds work back before an
  update, and costs are booked once, corrected with a reason, read from providers
  and told apart by subscription. Each accepted in review. All tests pass but the 7
  old ledger pins.
- 2026-12-25 — P74 landed (75c387d): agents work with the AI accounts of the
  company, each run with the one of whoever it works for or a shared one.
- 2026-12-25 — P75 and P76 landed (eee758e; migration 0177): people sign in to a
  plan of Claude, ChatGPT or Grok in the browser and agents work with it, and an
  account that the provider does not take any more is marked until somebody signs
  in again. Accepted in review. All tests pass but the 7 old ledger pins.
- 2026-12-25 — P77 and P78 landed (8e1e1f2): work waits while an AI account is
  used up and goes on when it is free again, a new agent may use the account it
  is made with, and a renewed sign-in survives a crash. Accepted in review. All
  tests pass but the 7 old ledger pins.
- 2026-12-25 — P79 landed (398ad90): an import takes a package of files as the
  original writes it, with limits on how much is in one. Accepted in review. All
  tests pass but the 7 old ledger pins.
- 2026-12-25 — P80 to P84 landed (67570a2, 812b734, 8ee600e): an administrator
  makes a new company from a package, also from a zip file or in parts, with
  tasks and all they have, attachments, pictures and skills. Accepted in review.
  All tests pass but the 7 old ledger pins.
- 2026-12-26 — P85 to P92 landed (bbeb665; migration 0179): companies are exported
  as packages with their projects, tasks and routines, packages come from GitHub,
  sign-ins to ChatGPT are renewed, shared AI accounts work in the setup test,
  costs are reported and priced as in the original, and monthly budgets hold for
  all runs. Accepted in review. All tests pass but the 7 old ledger pins.
- 2026-12-26 — P93 to P99 landed (729c5a5; migrations 0180 to 0182): a used-up
  budget stops work, cases are handed over, agents say what hinders them, messages
  interrupt a run, invited agents get their skills, and tasks that stand still are
  taken up again or asked about. Accepted in review. All tests pass but the 7 old
  ledger pins.
- 2026-12-26 — P100 landed (fea060a): a person who checked what an agent without
  trust wrote lets other agents read it. Accepted in review. All tests pass but the 7
  old ledger pins.
- 2026-12-26 — P101 to P106 landed (ed8c2a9; migrations 0183 to 0185): Claude Code and
  Codex tell a service of the company what they do, each agent has a key pair, agents'
  programs are not taken for the person at the computer, sign-ins are for those who
  manage them, agents propose to archive decisions, and workspaces that were left
  behind can be dealt with. Accepted in review. All tests pass but the 7 old ledger
  pins and an old test of Grok, whose fix comes with P111.
- 2026-12-26 — P107 to P118 landed (88008b5): chats begun by people and agents, adapters
  switched off, labels of tasks, who unblocks a task, new tasks with their plan and made
  once, tools for projects and tasks, onboarding events, session goals, and Slack both
  ways with its activity and its test. Accepted in review. All tests pass but the 7 old
  ledger pins; about 1,480 server tests that GitHub had skipped since P101 ran again.
- 2026-12-26 — P119 to P121 landed (c63cd09): Paperclip makes the Slack app of an agent, a
  message to oneself finishes its setup, and agents read Slack, each only what the person
  may see whom their run works for. Accepted in review. All tests pass but the 7 old
  ledger pins.
- 2026-12-26 — P123 landed (85082b3): an agent whose last two runs changed nothing on a task
  waits 2 to 30 minutes before the next one there, unless somebody wrote or something
  happened. Accepted in review. Before the merge all tests passed but the 7 old pins; the
  merged lane is tested again on GitHub.
- 2026-12-26 — P122 and P124 landed (7e07922; migration 0196): agents write in Slack within the
  rules that the company has for tools, and what a person approved is really done, after
  which the agent hears what came of it. Accepted in review. Before the merge all tests
  passed but the 7 old pins; the merged lane is tested again on GitHub.
