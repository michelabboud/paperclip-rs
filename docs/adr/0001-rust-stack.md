# ADR 0001 — Rust stack, database, and UI strategy

Date: 2026-12-09 · Status: accepted for Phase 1 (user-directed migration,
steps 3–5) · Supersedes: none

## Context

Paperclip upstream is a TypeScript monorepo (Express + Drizzle/Postgres +
React) with 354 tables, ~1,222 API route registrations, 15 adapter types,
and a native runner that is already Rust upstream. The task: same
functionality in Rust, functions need not match, workflow optimized for
Rust, latest stable crates, choices reviewed before building.

## Decisions

1. **axum + tokio + tower-http** for HTTP. One middleware-generated actor
   (`board/agent/none`) replaces upstream `actorMiddleware`; handlers stay
   thin. Actix rejected (separate conventions, no gain for this shape).
2. **sqlx with Postgres in production and embedded SQLite for zero-config
   dev**, one portable 23-table Phase-1 migration subset. App-generated
   UUID v7 TEXT ids, RFC3339 TEXT timestamps, INTEGER 10⁻⁷-cent money,
   conditional-UPDATE atomic checkout. Postgres-first alternatives
   (embedded Postgres child process) rejected for Phase 1: no mature
   embedded-Postgres Rust crate, and dialect discipline is bounded to the
   portable subset. Sea-orm/diesel rejected (see vetting report).
3. **Keep the React SPA**, Vite-built and served static by axum with
   upstream cache/fallback rules. Leptos/Yew/Dioxus and SSR templates
   rejected: rebuilding 230 page files cannot reach parity in Phase 1 and
   backend API parity is the binding constraint either way.
4. **Adapter trait mirroring `ServerAdapterModule`** (`probe` mandatory,
   execute/cancel), with pure-config `process` and `http` adapters first;
   vendor CLIs become configs over the same substrate in Phase 2; ACP,
   gateways, cloud SDKs, native runner in Phase 3+. Upstream's Rust native
   runner proves this substrate is the right long-term shape.
5. **Hand-rolled HS256** (hmac+sha2+base64+subtle) instead of a JWT crate:
   one fixed algorithm, per-instance+per-company derived keys, run-bound
   claims — no algorithm-negotiation surface. `jsonwebtoken` removed.
6. **Plugins/MCP deferred honestly**: Phase 1 takes no plugin code-loading;
   Phase 3 ports upstream's subprocess JSON-RPC model (itself a subprocess
   boundary — the trust shape is right) and uses `rmcp` for MCP serving.

## Consequences

- One binary (plus CLI), no Node runtime for the server, no pnpm.
- Two SQL dialects until Phase 1.5 review decides whether SQLite dev mode
  stays or Postgres becomes mandatory-with-docker. Recorded in BACKLOG.
- UI still needs Node/Vite to build; CI runs both toolchains (unchanged
  from upstream).
- Wire vocabulary (statuses, paths, camelCase fields, `PAP-12` ids) is a
  compatibility contract, pinned by domain tests.

## Review

Independent review of these choices is step 4 of the task and runs against
the design commit before migration code builds on it (see
`docs/reviews/`). Findings amend this ADR; they do not silently rewrite it.


## Amendment 2026-12-09 (design review)

Review record: docs/reviews/2026-12-09-design-review.md. Runtime-only sqlx
queries (AnyPool) confirmed deliberate; tower-http gains `fs`; utoipa gains
`uuid`/`time`; hand-rolled HS256 kept with hmac/subtle deferred to 1.5;
cron inputs are translated (5-field upstream → 6-field crate), never fed
through directly; public webhook fire moves to 1.5 with HMAC. Owner rules:
ports via troll (3100 claimed, 10000 UI dev), never use an existing
database without owner consent.
