# Phase 7 review — workflow run and coordinator close-out

Workflow (16 agents): 6 research lanes (grok models/wire prep,
ACP spike design, documents+interactions spec, heartbeat-context
scope, plugin+store design, API pick + risk scan), architect
contract (`docs/plans/2026-12-09-phase7-contract.md`), parallel
grok/MCP/DB/API+plugin lanes, integration, security + correctness
reviews, gap-fix, synthesis. Zero new dependencies.

## Delivered

- **S1 Grok**: `grok models` forensics found `grok-build` is not
  a listed model id (only `grok-4.7/4.6/4.5`; default
  `gemini-4-neon`) — APPLY-NARROW kept verbatim `--model` pass
  with corrected comments. ACP fake spike PASS (6 cases) →
  wiring landed: bare `grok [agent, stdio]` spawn arm,
  `engine=acp` config/probe/execute branch through the Phase 5
  deny-all engine. Cursor diff empty.
- **S2 MCP tranche 4** (9 tools → 37): documents core (CRUD-ish
  list/get/revisions/PUT with baseRevisionId 409 semantics,
  restore-creates-revision, board-only lock/unlock; migration
  0010) and interactions create/list core (4 kinds, resolver
  canonicalization, tx idempotency, synthetic-expired reads;
  migration 0011). Wake and resolve endpoints explicitly out.
- **S3 Store swap**: 11 pinned `paperclip-db` ops replaced the
  pool-SQL helpers in `routes_mcp3`/`routes_environments`
  (behavior-compatible), DB-half tests landed (`store_swap.rs`),
  and the approval-link gate was tightened to upstream parity
  (board OR CEO OR `canCreateAgents`, 403 otherwise).
- **S4 Plugin per-company `config.get`**: minimal
  `WorkerHostCallContext` (session-bound plugin id, host-sourced
  company), migration 0013, board-gated
  `PUT /api/plugins/{id}/config`; `http.fetch` still -32004.
- **S5 Workspace preferences**: `GET /api/workspace-preferences/me`
  + `PUT /api/companies/{cid}/workspace-preferences/me`
  (migration 0012, strict body, audit best-effort).
- Heartbeat-context E deferred by contract (one-lane ownership
  bound: needs domain projections + `routes_issues.rs` handler).

## Security review — no blockers

No BLOCKERS on any surface: grok ACP approvals impossible
(cancelled outcome hardcoded, skip-gate never reaches ACP),
document/interaction handlers fetch-then-`require_company` with
server-derived authorship and body caps, no wake on interaction
create, store-swap equivalence verified, plugin caps checked
before company rules, workspace-prefs gate matrix correct.
MEDIUMs recorded as accepted residuals: `sourceRunId` is
body-supplied (company-checked; agent-match only for
ask_user_questions — tighten before resolve/wake ships), plugin
worker company binding is inert in production (worker ctx is
always `None`; spawn-per-company is future work), and concurrent
document writes could 500 instead of 409 (fixed, below).

## Correctness review + gap-fixes

Headline: `supportsAcp=true` had shipped on the fake spike alone,
violating the contract §0/§11 two-gate token. Gap-fix reverted
the catalog claim to the four Phase-5 vendors (wiring kept,
since §4.4(B) runs through the wired adapter). Same lane fixed,
each with regression tests:

- Document PUT/restore races (unchecked `rows_affected`) could
  commit an orphan revision and 500 → unique-violation maps to
  409, guarded UPDATEs, restore re-reads latest inside the tx.
- `list_document_revisions` on a missing document: 404 → 200 `[]`
  (upstream parity).
- Interaction terminal check moved inside the transaction
  (after idempotent replay, contract order preserved).

## Coordinator close-out — consented grok checks

Both §4.4 checks ran at close-out with explicit owner approval
(escalated shell), capped, temp cwd, default model:

- **4.4A stream-json**: exit 0. Real wire confirmed most parser
  assumptions (`session_id`, `message.content[].text`, nested
  `usage{inputTokens,outputTokens}`, `is_error`/`subtype`) and
  falsified three: cached tokens arrive as `cacheReadTokens`
  (parser missed them), request id arrives as snake_case
  `request_id` (parser read only `requestId`), and no
  `stopReason`/cost fields are emitted on this login-auth run
  (parser omits gracefully). Recorded deviation from the
  contract's "do not patch from one capture" guidance: the
  coordinator applied an additive-only widening (two key
  spellings, no semantics change) with a sanitized-fixture
  regression test (`parse_live_captured_shape_cache_read_tokens_and_request_id`).
  Session/request id values from the capture were not committed.
- **4.4B ACP real handshake**: PASS through the wired adapter
  (`engine=acp`, `acpCommand="grok agent stdio"`, 60s cap):
  protocolVersion 1 accepted, session established
  (`acpSessionId` UUID), turn settled exit 0, no approval ever
  sent, zero fabricated Usage events (real grok emits no usage
  in ACP mode). The throwaway driver test was deleted after the
  run. Consequence: `supportsAcp` re-flipped `true` for
  `grok_local` in `routes_adapters.rs` + catalog test.

Caveat recorded: the 4.4B driver placed `HOME` in `ctx.env` so
grok could find `~/.grok/auth.json`; production heartbeat env
must likewise carry `HOME` (or grok auth config) for either
grok lane to authenticate — fail-closed error otherwise.

Verification: disk healthy (157G avail); `cargo fmt --all
--check` clean; 576 workspace tests pass; clippy `-D warnings`
clean; `cargo audit` 0 vulnerabilities over 371 crates (1
allowed unmaintained-`chrono` warning); both live smokes PASS.

## Residuals (BACKLOG Phase 8)

Heartbeat-context/skills/workspace-runtime/connection-intents;
interaction resolve/wake (+ `sourceRunId` tightening first);
document annotations/reference-sync/sourceTrust; plugin
`http.fetch` (owner SSRF seam), spawn-per-company binding,
`db.*`/`secrets.resolve`/tools/jobs/webhooks, `set_plugin_config`
race; environments hardening; remaining UI parity groups;
paperclip_runner PRP; Postgres live proof for 0006–0013.
