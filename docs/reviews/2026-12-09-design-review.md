# Design review — 2026-12-09

Input: commit `8fcdc615716a04cd0dea03d438fde4384f77ee8e` (design commit).
Reviewers: deep architecture review, mechanical/security review, schema
review (of the Phase-1 draft DDL/store written during review). Mode: mvp.
All live version claims re-verified against index.crates.io: every pin is
latest non-yanked stable. Verdicts and rulings:

## Blockers — ruled, fixes landed in the following commit

| # | Finding | Ruling |
| --- | --- | --- |
| B1 | Timestamps serialized as arrays, not RFC3339 strings | Fixed: `rfc3339`/`rfc3339_opt` serde modules on every timestamp field; fixture test with upstream-shaped JSON |
| B2/F12 | `spentMonthlyCents` carried 10⁻⁷ units under a cents name (10⁷× off) | Fixed: `spent_wire` conversion at the boundary; test pins 0.5¢ ↔ 5,000,000 units |
| B3 | CSRF/hostname guards deferred while Phase 1 ships implicit-board mutations | Fixed in Phase 1: Host allowlist + Origin check on mutations land with the server foundation (builder ruling sent mid-flight) |
| B4 | Example signing secret is a known placeholder | Fixed: `.env.example` ships empty; authenticated mode refuses placeholder/short secrets at startup; local mode generates per-instance |
| B5 | Webhook-lite had no auth spec | Ruled: public webhook fire leaves Phase 1 (manual/API run stays). HMAC-signed fire lands in 1.5 (BACKLOG) |
| B6 | ProcessAdapter env/shell/cwd unspecified | Specified: argv-only exec, never a shell, allowlisted env (ctx + PATH), bounded output; nix for process-group kill |
| F1 | `json_valid` CHECK is SQLite-only | Dropped: DDL carries no dialect-only CHECKs; JSON validated in app code. Portable single migration stands |
| F2 | tower-http `fs` feature missing for ServeDir | Added |
| H4/F7 | Checkout predicate too permissive | Fixed: backlog/todo/blocked/in_progress only; store also verifies a live run row (company+agent+status) |

## Majors — ruled, fixes landed or scheduled in-task

- F3/F4: runtime-only sqlx queries are the deliberate Phase-1 choice
  (hand-mapped rows); `AnyPool` is the unification, cost recorded here and
  in ADR 0001 amendment. `sqlite` feature kept (no compile-time macros).
- F5/C2: money columns are `BIGINT` in the shared DDL (PG int4 overflowed).
- F8/C1: SQLite pragmas per connection (`foreign_keys=ON`, `busy_timeout`,
  WAL) via `after_connect`.
- F9: cron crate needs seconds-first translation — dedicated translator
  module with DOW remap + tests (Phase-1 routines task).
- F10: `nix` 0.31 for process-group signalling (adapters task).
- F11/H1: HttpAdapter — redirects disabled, private/metadata refusal,
  `allowPrivate` explicit opt-in.
- H2: secret redaction — adapter log/tail redaction in Phase 1 (builder
  ruling); general egress redaction walker BACKLOG'd for 1.5.
- H3: implicit board requires loopback peer (ConnectInfo) and no
  forwarding headers; documented in `.env.example` + RUNBOOK.
- H5: `AdapterType` field private, validating deserialize, grammar
  `[a-z][a-z0-9_-]{0,63}`.
- SQL C3/H3/H4/H5/M4–M8: checkout run verification, enqueue compensation
  + unique-replay, `next_event_seq` atomic allocation, `CAST(? AS TEXT)`
  for PG, settle CAS + holder-scoped lock release, canonical fixed-width
  UTC timestamps, allocate-retry loop. All landed; store suite 10/10.

## Owner rules added during review

- Ports managed with `troll`: server `3100` claimed permanently
  (project `paperclip-rs`), UI dev `10000`; tests bind port 0.
- Never use an existing database (Postgres, Redis, or other) without the
  owner's consent. Dev default is embedded SQLite; Postgres only via an
  operator-set `DATABASE_URL`.

## Counts harmonized

~350 tables upstream (350 `pgTable` in `packages/db/src/schema`, 521
migrations); UI 89 top-level pages / 230 page files; live events are
WebSocket (`/api/companies/{id}/events/ws`), not SSE. Docs amended.
