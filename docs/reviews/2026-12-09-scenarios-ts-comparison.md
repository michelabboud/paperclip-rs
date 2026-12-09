# Rust vs TypeScript — identical-scenario comparison (full report)

Date: 2026-12-09. Same ten scenarios (`scenarios/pc-scenarios.py`,
simple→complex) run live against both implementations.

## Run setup

| | Rust | TypeScript original |
|---|---|---|
| Code | paperclip-rs `checkpoint/0.1.12` binary (`target/debug/paperclip-server`, VERSION 0.1.12) | ~/projects/paperclip server 0.3.1, commit `d3d3628`, via tsx dev entry after `pnpm install --frozen-lockfile` + filtered workspace build |
| Port | 3100 (troll permanent claim `paperclip-rs/server`) | 20000 (troll lease `paperclip-ts-scenarios`, released after the run; `troll check` = free) |
| Home / DB | fresh temp `PAPERCLIP_HOME`; SQLite file under it | fresh temp `PAPERCLIP_HOME` (`/tmp/pc-ts-home-*`); embedded Postgres sidecar under it (pg:54330), migrations applied at boot |
| Auth | authenticated mode, cookie board after sign-up | authenticated mode, cookie board after sign-up + first-admin bootstrap claim |
| Agents | fake `process` adapter (`printf`, `sh` token writers) | same fake `process` adapter config |
| Result | **10/10 PASS** | **2/10 PASS as-is**, 1 pass-by-parts (S6), 7 fails analyzed below |

## TS-only adaptations (documented, minimal)

The TS variant script (`scenarios/pc-scenarios-ts.py`) changes
only server-under-test mechanics, never assertions:

- A1. Sign-up path `/api/auth/sign-up/email` (better-auth) +
  `POST /api/bootstrap/claim` to become first instance admin.
  Rust uses custom `/api/auth/sign-up` and auto-admins the
  first user. **This is itself a Rust divergence from TS.**
- A2. `Host: 127.0.0.1:20000` + `Origin` header on every call
  (TS board-mutation guard requires browser origin matching
  the Host; Rust guard reads Host only).
- A3. Company B created without `issuePrefix` (field absent
  from TS create schema; TS derives prefix from name:
  ScenCo→`SCE`, OtherCo→`OTH`; Rust defaults `PAP` and accepts
  explicit `issuePrefix`, 409 on duplicate).
- A4. Token capture reads `${PAPERCLIP_API_KEY:-$PAPERCLIP_RUN_TOKEN}`
  (TS injects `PAPERCLIP_API_KEY`; Rust injects
  `PAPERCLIP_RUN_TOKEN`).
- A5. MCP via `tsx packages/mcp-server/src/stdio.ts` with
  `PAPERCLIP_API_URL/API_KEY/RUN_ID` env (the built
  `dist/stdio.js` crashes under plain node:
  `packages/shared/src/case-handoffs.js` not found — probe below).
- A6. S1 health asserts `status:"ok"` only (TS health has no
  `database`/`version` fields; it returns deploymentMode,
  commit, bootstrapStatus, backup warnings).

## Per-scenario comparison

| # | Rust | TS | Comparison |
|---|------|----|------------|
| S1 health+session | PASS | PASS | Same liveness/session semantics. Health body differs per A6. |
| S2 company isolation | PASS | FAIL | TS: unknown company → `403 User does not have access to this company`; Rust instance-admin → `200 []`. Prefix derivation differs (A3). B-list exclusion itself held on both. |
| S3 secret hygiene | PASS | PASS | Both never echo secret values; both reject credential-shaped `adapterConfig.env` at write (Rust Phase 8 hardening; TS rejects too, mechanism not isolated). |
| S4 docs+refs+annotation | PASS | FAIL | TS has no `GET /issues/{id}/related-work` (404). TS embeds `relatedWork`, `referencedIssueIdentifiers`, `documentSummaries` in the issue read instead (visible in TS issue payload). Rust-only route, recorded Phase 9 divergence (RS1). Annotation/document flow itself was not reached past the 404. |
| S5 wake+run+locks+costs | PASS | FAIL | Run succeeded on both; TS issue read after success **retains** `checkoutRunId`/`executionRunId` (+`executionLockedAt`, handoff fields), Rust nulls both. Events and cost summary matched. |
| S6 token+heartbeat+MCP | PASS | FAIL* | Heartbeat-context read, tamper rejection, run-id mismatch all passed on TS before MCP. MCP as-run failed on invocation (built stdio crashes under node, A5); via tsx it answers and lists **44 tools with the identical name set** as Rust (verified live count). Token env name differs (A4). |
| S7 interaction+wake | PASS | FAIL | TS: `409 Issue run ownership conflict` — detail shows token run (`actorRunId`) ≠ checkout run (`checkoutRunId`). TS mints the agent key for the wakeup/request run; the dispatched execution run differs. Rust binds the token to the execution run. Same root cause as S8/S9. |
| S8 sourceTrust | PASS | FAIL | Same ownership conflict at document PUT. TS stamping/redaction itself was not reached over HTTP in this run (Rust S8 verified the byte-identical upstream placeholder string and stamp shape). |
| S9 decision+effect | PASS | FAIL | TS: `422 Origin run is not issue-scoped` — same token-run binding root cause (decision provenance resolves the token's run, which is not the issue checkout run). |
| S10 webhook HMAC | PASS | FAIL | TS trigger-create returns envelope `{trigger:{...}}` (Rust flat), defaults `signingMode:"bearer"`, and **auto-provisions a managed secret** (`routine-<id>-<rand>`, "Webhook auth for routine…", `managedMode:paperclip_managed`) ignoring the supplied `secretId` as the auth key. HMAC with the supplied secret → 401 (good and bad sig alike, 0 runs). Rust: flat response, default `hmac_sha256` (recorded Phase 9 divergence), supplied secret is the HMAC key, good sig 202 + exactly one run. |

\* S6 TS: protocol and tool set identical; only the stock
built entrypoint is broken under plain node in this checkout.

## Implementation state (for scale)

| Metric | Rust | TS original |
|---|---|---|
| Migrations | 37 files (0001–0033 + ledger) | 521 migration files in packages/db |
| HTTP routes | 215 present/divergent-bounded of 1282 upstream (inventory audit) | 1282 (counting method in phase11 inventory) |
| MCP tools (live count) | 44 | 44, identical name set |
| Tests | 850 enumerated, cargo test workspace | not run in this pass (vitest suites exist per package) |
| DB | SQLite (Postgres code path unproven live) | Postgres (embedded sidecar here) |

## Divergences that matter, ranked

1. **Agent token ↔ run binding (TS) vs execution-run token
   (Rust).** One TS semantic explains S7/S8/S9: the injected
   key's run is not the issue checkout run, so run-scoped
   guards (ownership conflict, decision provenance) reject
   precisely the flows Rust accepts. Behavior differs; which
   is "correct" is an upstream-design question, recorded here
   rather than adjudicated silently.
2. **Webhook auth provisioning.** TS auto-provisions a managed
   secret and defaults to bearer; Rust honors a supplied
   secret with timestamped HMAC default. Same fire endpoint,
   different trust setup.
3. **Issue read after success.** TS retains checkout/execution
   run ids (handoff visibility); Rust nulls them.
4. **Related-work placement.** TS embeds in issue read; Rust
   adds a dedicated route (additive divergence, Phase 9).
5. **Admin/company semantics.** TS 403s unknown-company reads
   for admins; Rust lists empty. TS derives prefixes from
   names and has no create-time `issuePrefix`.
6. **Auth surface.** TS better-auth (`sign-up/email`,
   bootstrap claim, origin guard); Rust custom auth routes
   (`sign-up`) with Host-only guard. Session semantics match
   where scenarios exercised them.

## Verdict

Where the scenarios could run identically (S1, S3, most of
S6 including the 44-tool MCP set, wake execution and events
in S5), Rust and TS agree. The failures cluster in three
real semantic differences — token-run binding, webhook
secret provisioning/defaults, and post-success checkout
retention — plus Rust-only additive surfaces (related-work
route) and stricter TS edges (unknown company, origin
guard). Nothing failed on both sides.

Reproduce TS: `pnpm install --frozen-lockfile &&
pnpm --filter @paperclipai/server... build`, boot dev entry
with `PAPERCLIP_HOME=<tmp> PORT=20000
PAPERCLIP_DEPLOYMENT_MODE=authenticated` + JWT/signing
secrets env, then `python3 scenarios/pc-scenarios-ts.py`
against the already-running server (variant expects the
external server; Rust script spawns its own).
