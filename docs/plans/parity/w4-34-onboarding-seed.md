# W4-34 — Apply the onboarding seed

Wave-4 plan. Research: workflow 6 angles + synthesis (TS
`routes/onboarding-seed.ts`, `services/onboarding-seed.ts`,
builder-verified against source at build time). First = none.
Next migration: **0104**.

## Scope

Build: migration 0104 (`company_onboarding_seeds`), store
two-phase apply (Phase A agent prep commits independently;
Phase B goal + seed row + activity in one tx), and
`POST /api/companies/{cid}/onboarding-seed`.

**Deferred loudly:** cloud-tenant envelope actor (W4-34b —
instance-admin + cloud-managed substitutes), adapter/trial +
skill-sync resolution (W4-34c; substrate pins `claude_local` +
`{}`), post-commit lifecycle scheduling + `publishActivity` +
telemetry (W4-34d), `requestHire` side rows (W4-34e).

## Frozen decisions

- **D1** Migration 0104: surrogate PK + inline `UNIQUE(company_id)`;
  revision/mission/agent_name/agent_role/first_task_title/
  first_task_details snapshot; goal/agent/issue FKs SET NULL;
  applied/created/updated app-stamped, no defaults/CHECKs.
- **D2** Validation (app layer): revision required 1–128 chars
  verbatim; mission ≤2000; agent{name 1–80, role ≤120};
  firstTask{title 1–200, details ≤2000}; lengths in chars on raw
  strings; unknown keys ignored (no `.strict()` in TS). Trimming
  to null happens service-side (store ops).
- **D3** Gate order (D-GATEORDER divergence): malformed JSON 400 →
  `require_instance_admin` (401/403s) → cloud-managed else 404
  `not_cloud_managed` → company exists else masked 404 → semantic
  400 `Validation error`.
- **D4** Revision exact-match replay = zero-write no-op,
  `applied:true, changed:false`, stored ids verbatim, no activity.
  Different revision re-applies in place, ids carried forward.
  No monotonicity, no 409.
- **D5** Two-phase transactionality preserved: Phase A (agent)
  commits before Phase B; Phase-B failure rolls back
  goal+seed+activity (500) but Phase-A agent remains and retry
  adopts it. Phase A resolves recorded agent → first ceo
  non-terminated without built-in marker (`paperclipBuiltInAgent`
  metadata predicate ported). Create = ceo/claude_local/{},
  `created_by="system"`. Phase B goal: recorded → default company
  goal → create company/active; mission split first-line/rest.
  `issueId` preserved verbatim; firstTask creates nothing.
- **D6** One `company.onboarding_seed_applied` activity row inside
  Phase B tx; details `{revision, goalId, agentId, issueId}`.
- **D7** Deferrals named in module header (above).
- **D8** Success always 200 `{companyId, revision, applied:true,
  changed, goalId, agentId, issueId}`.

## Steps

- **S1** Migration 0104 + registry + phase13 ledger (allowed file)
  + store ops (`get_company_onboarding_seed`,
  `prepare_onboarding_seed_agent`, `apply_onboarding_seed`) +
  `onboarding_seed_store` tests (5). Check green.
- **S2** Route module + wiring + catalog + in-module tests
  (gate order, bounds, happy/replay/revision-change,
  revision-only). Check: `--lib routes_onboarding_seed`.
- **S3** CI lanes (`onboarding_seed_store`, `routes_onboarding_seed`),
  fmt/clippy, commit/push/dispatch.

## Build record

(fill at close-out)
S1: migration 0104 + registry/phase13 (104) + store ops + 5 store
tests green. S2: routes_onboarding_seed + wiring/catalog + 4
in-module tests green (gate order, bounds, happy/replay/change,
revision-only). S3: CI lanes wired; fmt clean; clippy clean.
TS re-reads at build time confirmed: parseSeedMission, two-phase
apply, built-in marker predicate (metadata.paperclipBuiltInAgent).
