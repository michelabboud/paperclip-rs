# W3-33 — Skill test inputs + test run templates (6 mutations, migration 0080)

Builder plan. Follow `docs/guides/small-model-lanes.md`. TS source of truth:
`/home/michel/projects/paperclip` HEAD `d3d3628`. Research: workflow W3-33
(A–F reports + synthesis). Coordinator anchor (`wave-3-split.md:403-411`)
line-correct but omits: two-migration origin (0139 run columns = W3-34, NOT
here), platform `skill_config:update` layer, virtual built-in template,
service 422s, soft-delete/duplicate-name semantics. GET list siblings are
W3-35 (built after W3-34); this slice is mutations only — module header must
state the interim dead-end (writes without list reads until W3-35).

## Scope decision (frozen)

**Endpoint parity, inert substitution documented.** Migration `0080` creates
`company_skill_test_inputs` + `company_skill_test_run_templates` in final TS
shape (TEXT house style, exact TS index names, NO uniques, NO CHECKs, app-
generated ids/timestamps). Store CRUD (live-only reads, soft deletes) +
service semantics (trims, placeholder 422s, built-in synth + read-only
guard, split/overload actor stamps). Six mutation routes with TS-exact
validation, gate order, activity. Runs table/snapshot columns are W3-34 —
add nothing here (avoid the 0137/0139 double-add trap).

## TS facts (exact, from synthesis §1)

Routes (prefix `/api`, bare objects):
- POST `/companies/{cid}/skills/{skillId}/test-inputs` → 201
- PATCH `/companies/{cid}/skills/{skillId}/test-inputs/{inputId}` → 200; missing → `404 {"error":"Test input not found"}`
- DELETE same → 200 soft-deleted row; same 404
- POST `/companies/{cid}/skill-test-run-templates` → 201
- PATCH `/companies/{cid}/skill-test-run-templates/{templateId}` → 200; missing → `404 {"error":"Test run template not found"}`
- DELETE same → 200 soft-deleted row; same 404

Storage:
- Inputs (skill-scoped): `id, company_id FK CASCADE, skill_id FK→company_skills CASCADE, name (no unique), content verbatim, created_by TEXT NULL (overloaded agent|user id), deleted_at NULL, created_at/updated_at`. Idx `(company_id,skill_id,name)`, `(company_id,skill_id,deleted_at)`.
- Templates (company-scoped, NO skill_id): `id, company_id FK CASCADE, name, description NULL, body, created_by_agent_id FK→agents SET NULL, created_by_user_id TEXT NULL, updated_by_agent_id FK SET NULL, updated_by_user_id TEXT NULL, deleted_at NULL, timestamps`. Idx `(company_id,deleted_at,name)`.
- Wire: input row 1:1 `{id,companyId,skillId,name,content,createdBy,deletedAt,createdAt,updatedAt}`; template adds computed `builtIn` (stored rows false).
- Built-in (synthetic, never stored): id `built-in:default-test-template`, name `Default test template`, description `Paperclip's read-only default harness instructions for Skills Studio runs.`, timestamps `2026-01-01T00:00:00.000Z`, actors null, `builtIn:true`. Body 8 lines (no trailing NL):
  `You are running a Skills Studio test for {{skillName}} ({{skillKey}}), skill version v{{skillVersion}}.` / blank / `Invoke and use the selected skill under test: {{skillInvocation}}. Use the pinned skill revision supplied by Paperclip as the source of truth, regardless of any other runtime skills.` / blank / `This is a test run. Do not make durable changes outside this test task. Do not mutate unrelated issues, push, publish, send external messages, or affect real work.` / blank / `If the skill would create documents, images, videos, files, or other assets, create test versions in an obviously test-scoped location when applicable, then post the results back to this task as issue documents, attachments, or work products.` / blank / `Write the final result to issue document {{outputDocumentKey}}, then mark this test task done.`
  Update/delete on it → 422 `"Built-in test run templates are read-only."`.
- Placeholders: regex `{{\s*([A-Za-z][A-Za-z0-9]*)\s*}}`, allowed `{skillName,skillKey,skillInvocation,skillVersion,runId,issueId,outputDocumentKey}`. Leftover `{{`/`}}` → 422 `"Malformed template placeholder. Use explicit placeholders like {{skillName}}."` (checked FIRST); unknown → 422 `"Unknown template placeholder: X"` / `"Unknown template placeholders: X, Y"` (sorted, `", "`).
- Validation (unknown keys STRIPPED; `400 {"error":"Validation error","details":[...]}`):
  input create `name` trim min1 no-max, `content` min1 no-trim/no-max (whitespace-only passes);
  input update optional + refine `"At least one field is required"` (explicit null fails type);
  template create `name` trim 1..120, `description` trim ≤500 nullable-opt, `body` 1..20000 no-trim;
  template update same optional (`null` desc clears) + refine. Service re-trims name; `description?.trim() || null`.
- Lifecycle: create input `name.trim()`, content verbatim, `created_by` = agentId|userId|null by actor; update/delete scoped `(company,skill,id,live)`, soft stamp `deleted_at=updated_at=now` returns row; template create placeholders first, description blank→null, split stamps (created_by_* = updated_by_* = actor); update rejects built-in, validates body only if present, ALWAYS overwrites `updated_by_*` (or null); delete built-in guard + soft, no updated_by touch. No purge anywhere.
- Activity (post-commit, `?` propagate): `company.skill_test_input_created{skillId,name}`, `_updated{skillId,changedKeys[]sorted}`, `_deleted{skillId,name}` entity `company_skill_test_input`; `company.skill_test_run_template_created{name}`, `_updated{changedKeys}`, `_deleted{name}` entity `company_skill_test_run_template`. Template update activity has NO template id in details (asymmetry preserved).
- Gate order TS: inputs — param gate (`:skillId` none→401 `"Authentication required"`; company 403s; resolve UUID→unique-slug→key visibility-filtered else 404 `"Skill not found"`; rewrite canonical) BEFORE validate; templates validate BEFORE auth. Then `assertCanMutateCompanySkills("skills.edit")`: none→401; agent other-company→403 code `skill_company_boundary_denied`; company access; platform `skill_config:update` decide (deny ignored only for `deny_no_grant|deny_missing_consent|deny_missing_grant`); company skill policy eval (inputs resource `{skillId,skillKey,sourceType?,sourceLocator?}`, templates `{}`); deny → 403 `"Skill action denied by company policy"` + `{code:"skill_policy_denied",reason,remediation?:"Contact a company administrator to change the skill policy."}`.

## Frozen divergence decisions

1. Gate (Q1): house board-only masked fence (`require_company` 404 +
   `require_board`) PLUS wired `assert_skill_import_authorized("skills.edit",
   resource)` for board actors (inputs resource from skill row: skillId,
   skillKey, normalized sourceType/sourceLocator when present; templates
   `{}`). Agent actors denied by board fence (TS allows under policy —
   recorded). Platform `skill_config:update` decide precursors inside the
   helper are reused as-is (fatal-except-grant-reasons). Never
   `assert_company_permission("skills.edit")` (wrong namespace).
2. Order (Q2): inputs — param gate (401 → company fence → skill resolve)
   BEFORE validation (TS parity); templates — validation BEFORE gates
   (TS parity). Board/policy after validation in both.
3. Company fence (Q3): `404 "resource not found"` for bad/absent company
   (house; TS 403 oracle divergence recorded).
4. `:skillId` (Q4): replicate via existing `resolve_skill`
   (UUID→slug→key) ported in-module; unresolved/invisible → 404
   `"Skill not found"`. Non-UUID garbage that resolves nothing → same 404.
5. Validation (Q5): TS 400 envelope; unknown keys stripped; caps as above;
   whitespace-only content passes; no global body cap added.
6. Malformed `inputId`/`templateId` (Q6): masked route 404 strings.
7. Stamps (Q8): board actor → user_id string (nil → `"local-board"`);
   agent mapping implemented in helper but unreachable behind board fence
   (recorded). Template update overwrites `updated_by_*` from actor.
8. Activity (Q9): post-commit `log_activity` with `?` (500-after-commit
   parity); `changedKeys` = sorted known-field keys present in stripped body.
9. "Failed to persist" 404 quirks (Q10): NOT reproduced (Rust insert returns
   row directly; recorded). Duplicate names allowed; soft-delete-forever.
10. Lists (Q12): store list fns built now (W3-35 seam, built-in prepend is
    W3-35's); GET routes NOT in this slice.

## Steps

### Step 1 — Migration 0080 + registry + ledger
`0080_skill_test_fixtures.sql`: both tables (TEXT, FKs as above, exact TS
index names, no uniques/CHECKs). Register after 0079; phase13 ledger → 80.
Check: `cargo test -p paperclip-db --test phase13_store` green.

### Step 2 — Store layer (`crates/paperclip-db/src/lib.rs`)
Rows `SkillTestInputRow`, `SkillTestRunTemplateRow` + from_row helpers.
Methods (all live-only where stated):
- `list_skill_test_inputs(cid, skill_id)` order name,created_at,id
- `create_skill_test_input(cid, skill_id, name, content, created_by) -> Row`
- `update_skill_test_input(cid, skill_id, id, name: Option<String>, content: Option<String>) -> Option<Row>`
- `soft_delete_skill_test_input(cid, skill_id, id) -> Option<Row>`
- `list_skill_test_run_templates(cid)` order name,created_at,id
- `find_skill_test_run_template(cid, id) -> Option<Row>` (live)
- `create_skill_test_run_template(cid, NewSkillTestRunTemplate{...}) -> Row`
- `update_skill_test_run_template(cid, id, SkillTestRunTemplatePatch{ name: Option<String>, description: Option<Option<String>>, body: Option<String>, updated_by_agent_id: Option<Option<Uuid>>, updated_by_user_id: Option<Option<String>> }) -> Option<Row>`
- `soft_delete_skill_test_run_template(cid, id) -> Option<Row>`
Check: `cargo test -p paperclip-db --test skill_test_fixtures_store` (Step 5).

### Step 3 — Service helpers (server module)
In `routes_skill_test_fixtures.rs`: `BUILT_IN_TEMPLATE_ID`, `built_in_template(company_id) -> Value`,
`validate_placeholders(body) -> Result<(), ApiError>` (422 exact strings,
malformed checked first; regex-free manual scan: find `{{...}}` spans with
`[A-Za-z][A-Za-z0-9]*` optional spaces; leftover `{{`/`}}` outside spans →
malformed; unknown names sorted → singular/plural message).

### Step 4 — Routes (`crates/paperclip-server/src/routes_skill_test_fixtures.rs`, new)
Header: dead-end notice (lists are W3-35) + gate divergences.
- Skill resolve helper ported from `resolve_skill` (check its exact Rust
  behavior while writing; reuse store getters by id/slug/key if present).
- Validators per schema above (strip unknown; refine message exact).
- Handlers in TS order per decision 2; audit after success with `?`.
- Wire: mod + merge + 6 catalog rows; CI add store test + route filter.
Check: `cargo test -p paperclip-server --lib routes_skill_test_fixtures` (Step 5).

### Step 5 — Tests
Store (`tests/skill_test_fixtures_store.rs`): create/list order (name,
created_at, id), duplicate names OK, update scope (wrong skill/company →
None), soft delete returns row w/ deletedAt + excluded from list/find,
template update overwrite stamps + desc clear, FK cascades (skill delete →
inputs gone; agent delete → template agent stamps NULL).
Routes (in-module): TS CRUD mirror (201/200/200 + soft-delete body);
validation caps (120/500/20000 boundaries, empty PATCH refine, whitespace
content passes, null name 400); placeholder 422s (malformed first, unknown
singular/plural sorted); built-in PATCH/DELETE → 422 read-only exact;
unknown ids → masked 404 strings (identical cross-company); gates: anon
input POST → 401 before validation (bad body + anon on input route = 401),
anon template POST bad body → 400 (validate-first pin), viewer member →
403, agent actor → 403 (board fence divergence pin), owner member → 201;
skill by slug resolves (seed skill with slug if store supports, else UUID
only + record); activity rows per success, none on 404/422; cross-skill
input PATCH → 404 Test input not found.

Checks: both suites; clippy `-D warnings`; scoped rustfmt; `cargo fmt
--check`; phase13 green. Full db suite fails only in coordinator ledger
files beyond phase13 — ESCALATE names.

## Out of scope (named follow-ups)
W3-34 runs (table, snapshots `input_snapshot`/`template_*`, execution),
W3-35 GET lists + built-in prepend, agent-actor policy path, purge/reaper.

## Verification record (2026-12-09, at bd0f879)

Research found W3-33/34/35 already landed (386dab1/50f9a1b/4c008d8,
ancestors of HEAD) over migration 0080 — no 0103. Decisions: Q1
verify-only at HEAD (reconstruction at bffd012 would duplicate
modules); Q2 board fence kept as the recorded decision-1 divergence
(agents denied where TS admits under policy; pin exists in
gate_ordering_anon_and_actor_matrix). Re-ran lanes: db phase13 (12) +
skill_test_fixtures_store (4) + skill_test_runs_store (5) pass;
server lib routes_skill_test_fixtures/reads/runs 21 pass; fmt clean.
Remaining named residuals unchanged: completion bridge unwired
(runs stay queued), agent-actor policy path, purge/reaper.
