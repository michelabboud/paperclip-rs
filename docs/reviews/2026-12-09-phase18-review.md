# Phase 18 review — issues substrate, import goals (checkpoint/0.1.20)

Date: 2026-12-09. Base: `checkpoint/0.1.19` (1061 tests enumerated).
Result: **1096 tests enumerated** (coordinator `--list` verified;
full gates at close-out). Migration 0044. Zero new routes,
zero new dependencies.

Workflow: 11 agents (2 verify, architect, DB, 2 server lanes,
INT zero-edit, security + correctness, gap-fix, synthesis).

## Slice verdicts

- Z1 issues substrate — PASS substrate-only post-gap-fix
  (contract scope). Migration 0044: issue source_trust +
  conversation columns (FK-less boundary/on-behalf per
  precedent), governance '{}', author_type backfill;
  server-derived create stamp (deny 403 pre-insert), comment
  attribution, widened projections, conversation recent-
  comments branch. Resolve-from-comment NOT shipped: stays
  loud 404 with Blockers A–D named (conversation writers,
  review_policy producer, run-write revocation substrate,
  claim atomicity). Security MEDIUM (participant gate missing
  on the conversation branch) fixed by gap-fix with
  mutation-counterfactual test before any writer exists.
- Z2 import goals — PASS post-gap-fix. Rust-invented manifest
  (upstream has no goals portability; correctly never claimed
  as parity): include.goals legalized for import, export loud
  422; preview goalPlans; single-tx apply with both
  projects.goal_id (first link, set-if-NULL) and project_goals
  join rows, manifest-slug-first resolution. Security
  MEDIUMs (parent cycles, duplicate-slug first/last mismatch)
  fixed defense-in-depth (route 422 + store tx abort).

## Coordinator rulings recorded

- Z18-1..Z18-9 RATIFIED as implemented per pinned
  recommendations (explicit-null sourceTrust; FK-less
  on_behalf deviation; NULL internal creators upstream
  parity; additive stamped/attributed ops Z18-8;
  warn-and-continue Z18-5; set-if-NULL Z18-6; derived slug
  Z18-7; goal->projectSlugs direction Z18-4; PATCH
  no-re-stamp Z18-9 re-confirmed at build time).
- Test-placement deviations ACCEPTED on record
  (routes_phase18_substrate.rs name, new goals test file,
  additive assert location) — coverage green, renaming
  cosmetic deferred.
- HTTP UnverifiedRun pinned at resolver level: ACCEPTED
  (401-at-extraction is the reachable HTTP behavior).
- Catalog preview/apply summaries unchanged: ACCEPTED
  (accurate as-is; no goals wording amend).

## Residuals (loud, unchanged)

- Resolve-from-comment Blockers A–D (conversation writers,
  review_policy, run-write revocation, claim tx).
- Latent: prealloc resolver reads execution policy as None
  until an executionPolicy create field lands.
- Flaky `plugin_config_concurrent_first_writes_both_succeed`
  (sqlx SELECT * column-metadata race vs 0044 ALTERs) —
  triage carried to Phase 19 (explicit column lists).
- Carried: X16-9, W15-1/4/5, Y17-7, D1.

## Deferred loud (never fake success)

resolve-from-comment, goals export, conversation writers,
secrets declarations mediation, chat publications + other
providers + 48 mgmt, import issues/skills waves + export
projects, skills rename/import/policy gate, OAuth-AS (owner
decision), Postgres proof 0006–0044.

## Counts

1061 → 1096 enumerated (+35). Catalog unchanged (265 paths /
349 ops; INT diff 0). Inventory addendum appended from
contract §15.

Known flakes unchanged (isolated-green): adapters
hermes/gemini parallel-load; server ETXTBSY spawn race;
NEW phase8 concurrent-first-writes SELECT* race (above).
