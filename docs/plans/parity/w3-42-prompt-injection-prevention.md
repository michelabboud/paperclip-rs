# W3-42 — Prompt injection prevention (settings substrate)

Wave-3 plan. Research: workflow 6 angles + synthesis (TS
`prompt-injection-prevention.ts` routes+service, Rust post-W3-32
`@bd0f879`). Depends on W3-01 (satisfied). Next migration: **0103**.

## Scope (substrate-first, live transport deferred loudly)

Build: migration 0103 (`company_prompt_injection_prevention`),
store get/upsert, all 4 routes — GET settings (masked/default),
PUT settings (strict schema, full-replace, activity), GET models
(inert loud 503), POST test (inert 200 first-sample unavailable).

**Deferred loudly (W3-42b):** OpenRouter catalog fetch, classifier
probe + provider, credential resolution, invocation ledger
(`prompt_injection_invocations`), budget admission/settle,
`recoverInterrupted`, gateway screening (W3-38 D-INJ).
`choices()`/selector fidelity await W5-20 AI connections.

## Frozen decisions

- **D1** Migration 0103, one table, TS name verbatim
  (`company_prompt_injection_prevention`); `company_id` PK cascade;
  `connection_id`/`grant_id` TEXT nullable NO FK (deliberate);
  `enabled` INTEGER default 0 CHECK 0/1; `model` default
  `openai/gpt-oss-safeguard-20b`; `updated_at` TEXT NOT NULL no
  default (app-stamped); CHECK `company_prompt_injection_configured`
  (pair rule + enabled⇒connection). No backfill; no invocations
  table (no writer; `budget_reservations` column is plain TEXT).
- **D2** GET → `{canManage, settings, choices}`; absent row →
  default view, read MUST NOT insert. PUT → 200 bare settings;
  full-row replacement (not patch); strict schema (unknown keys
  rejected, uuid-or-null ids, model trimmed 1..=256 no
  `openrouter/` prefix); activity
  `prompt_injection_prevention.configured` with parsed input.
- **D3** Auth-first gate order (pinned divergence vs TS
  validate-first): anon 401 → company fence (house 404 mask) →
  board 403 → `canManage` → semantic 400. `canManage` ≈ board +
  active membership + role ≠ viewer (no W5-20 evaluator). GET
  `!canManage` → 200 `{canManage:false, settings:null,
  choices:[]}`; PUT/models/test `!canManage` → 403 `Forbidden`.
- **D4** Selector skip preserved: persist iff both ids null, or
  disabled with ids unchanged from stored row. Else fail closed
  422 `connection_unavailable` "Shared AI connection unavailable",
  no row, no activity.
- **D5** Models inert: after gates, loud 503
  `openrouter_catalog_unavailable` "Could not load OpenRouter
  models. Retry or enter a model ID manually." Zero fetches/writes.
- **D6** Test inert: strict `{}` body → 200 `{passed:false,
  samples:[{Benign source code, expectedViolation:false,
  actualViolation:null, passed:false, durationMs, reason:
  "connection_unavailable"}]}` (TS break-after-first semantics).
- **D7** Exact strings: refines "Use an OpenRouter API model ID
  without the openrouter/ prefix" and "Choose a shared OpenRouter
  connection before enabling model checks"; bare 403 "Forbidden".
- **D8** Boundary: settings substrate only. Module header names
  everything unwired.

## Steps

- **S1** Migration 0103 + store get/upsert + db store tests.
  Check: `cargo test -j 8 -p paperclip-db --test
  prompt_injection_prevention_store --test phase13_store`.
- **S2** GET+PUT routes + gate/schema/422 tests. Check:
  `cargo test -j 8 -p paperclip-server --lib
  routes_prompt_injection_prevention`.
- **S3** Models 503 + test 200-unavailable inert handlers + tests.
  Same check as S2.
- **S4** CI lane wiring (db store lane + server `--lib` line),
  fmt/clippy gates, commit/push/dispatch.

## Open questions (stay open into W3-42b/W5-20)

Exact OpenRouter chat URL pinning; SSRF guard applicability to the
fixed catalog host; `config.ai` selector metadata pre-W5-20; PG
lock/fence concurrency pins have no 1:1 SQLite form.

## Build record

(fill at close-out)
S1: migration 0103 + store get/upsert (PromptInjectionPreventionRow)
+ prompt_injection_prevention_store 2/2; phase13 ledger 103 (allowed
file only). S2/S3: routes_prompt_injection_prevention 4 routes,
5/5 in-module tests (gate matrix auth-first, defaults-no-insert,
trim+persist, schema rejects exact strings, fail-closed 422,
models 503, test 200-unavailable inert). S4: CI lanes wired;
fmt clean; clippy -D warnings clean (db+server all-targets).
