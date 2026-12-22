# W4-24 — Setup checklist handoff and token-authenticated updates

Wave-4 plan. Research: workflow 6 angles + synthesis (TS
`routes/agent-setup-progress.ts`, `services/agent-setup-progress.ts`,
`packages/shared/src/agent-setup-progress.ts`). Deps W3-06 + W3-11
landed. Next migration: **0105**.

## Scope

Build: migration 0105 (`agent_setup_progress`), store ops
(create w/ per-create cleanup, CAS set/update/finish, sweep),
token mint/verify, auth-exempt agent routes (PUT checklist,
POST items/:key, POST finish), board create route (201 handoff),
startup sweep wiring.

**Deferred loudly:** typed WS live publish
`agent_setup_progress.updated` (F3, no Rust broadcast bus);
faithful `connections:configure` scoped-grant guard on create
(F2, board-only divergence); OpenAPI `AgentSetupTokenAuth` doc
(F4). Board read GET is W4-06 (F1).

## Frozen decisions

- **D1** Migration 0105 per TS schema/DDL 0504: 13 cols;
  `token_hash` non-unique no index (parity); `status` CHECK
  waiting/in_progress/done/failed, no DB default (app stamps
  waiting); `items` JSON TEXT default '[]'; `update_count`
  default 0; expires_at app-stamped now+6h; company/expires idx.
- **D2** Token `pcsp_` + base64url(32B) getrandom; store only
  `sha256_hex`; constant-time compare (`token_hashes_match`);
  Bearer regex parse; lookup by id only when token parses.
- **D3** Mechanism A: three shape-exact `is_auth_exempt` arms,
  handlers take no Actor. Agent gate order (TS parity, frozen):
  validate 400 → key-pattern 404 (item route) → malformed-id 404
  `Setup progress not found` → token 401 → expired 410 →
  finished 409 → limit 429 → existence 404/422 → CAS 409.
  Create: validate → board 403 → malformed companyId 400 →
  company access 403 variants → subject guard (missing 422,
  non-UUID/foreign/unknown 404 `Tool connection not found`) →
  board-only divergence at configure step → cleanup+insert →
  201 `{progress, token, urls}` + no-store/no-cache headers.
- **D4** Schemas all strict; `text(max)` trim+min1+max; create
  purpose enum `[aws_connection]`, subjectId optional trim1..200;
  set items 1..20 strict {key pattern, title 1..120, status?,
  detail? non-nullable}, unique keys `"Each item needs its own
  key"`; update status required enum4, detail nullable trim1..500;
  finish status done|failed, summary optional trim1..500.
- **D5** Semantics: set = full replace (status??pending,
  detail??null, summary→null, derived in_progress); update =
  single-key merge (detail omit keep / null clear / string set;
  unknown key 404 `The checklist has no item "<key>". Set the
  checklist first, then update its items by key.`); finish =
  one-shot (done ticks all, failed keeps; empty+done 422
  `Set the checklist before finishing.`; second finish 409).
  CAS on update_count; every write increments. Projection hides
  tokenHash/createdByUserId/updateCount. URLs literal `{key}`.
- **D6** Exact error envelope via `ApiError::detailed` codes:
  agent_setup_progress_unauthorized (401), _expired (410),
  _finished (409), _conflict (409), _update_limit (429),
  _subject_required (422), _empty (422).
- **D7** Activity built in-tx: created (user) / started /
  checklist_replaced / item_updated / finished (system
  agent-setup), details merge `{purpose,...}`; token never
  logged. WS publish deferred (header).
- **D8** Per-create cleanup (same-company, expires<now-24h,
  max100) + startup sweep (batches 1000×50) built.

## Steps

- **S1** Migration 0105 + registry/phase13 + store ops + tests (5).
- **S2** Exemption arms + tests.
- **S3** Agent routes module + tests.
- **S4** Board create in same module + tests.
- **S5** Mount routes + catalog, startup sweep in main.rs, CI
  lanes, fmt/clippy, commit/push/dispatch.

## Build record

(fill at close-out)
S1: migration 0105 + registry/phase13 (105) + store ops + 5 store
tests green. S2: shape-exact exemption arms + 3 exemption tests
green. S3/S4: routes_agent_setup_progress (token mint/verify,
3 agent writes, board create, in-tx activity) + 5 in-module
tests green. S5: mounted + catalog, startup sweep in main.rs,
CI lanes wired; fmt clean; clippy clean.
