# Phase 24 review — declaration writers + skills legacy (checkpoint/0.1.26)

Date: 2026-12-09. Base: `checkpoint/0.1.25` (1213 tests enumerated).
Result: **1236 tests enumerated** (coordinator `--list` verified;
full workspace run 1236 passed / 0 failed). Migration 0048
added (through 0048), +1 route (catalog 277 paths / 362 ops),
zero new dependencies.

Workflow: 11 agents (2 verify, architect, DB, SRV-W1, SRV-S1,
INT, security + correctness reviews, gap-fix, synthesis).
Reviews ran as independent session-model lanes (muse-wonder
ids still not in this session's catalog — Phase-21/22/23
precedent). INT landed 1233 green pre-gap-fix; gap-fix added
3 tests for the 1236 final.

## Slice verdicts

- W1 declaration sync writers — PASS. Agent create/update
  collect `user_secret_ref` bindings from adapterConfig
  (env-record + top-level sites, upstream
  `collectUserSecretRefs` parity), resolve definitionKey
  company-scoped pre-commit (unknown ⇒ composed upstream 404
  verbatim, zero writes; inactive syncs ungated, E24-8), then
  sync replace-all via the Phase-21 store op. B21-7 discharged
  for the agent arm. Ordering: S7 credential reject still
  fires first. Divergences (E24-2 amended, RATIFIED): no
  shared-tx atomicity — create sync-failure terminates the
  new agent; update sync-failure fails the request but keeps
  the new adapterConfig with declarations unchanged.
  Connection-credential arm ABSENT-FEASIBLE deferred loud
  (no `tool_connections` substrate, E24-8); plain
  `secret_ref` twin sync ABSENT-FEASIBLE (no store op, E24-1).
- S1 skills legacy substrate — PASS, local arm only.
  Migration `0048_skill_sources.sql` (`source_type`,
  `source_locator`, `source_metadata_json`; `source_ref`
  omitted loud, E24-7) + `import_legacy_company_skill` upsert
  on (company, key) + projection widen (all feeding SELECTs).
  `POST /api/companies/{companyId}/skills/import`, board-only
  (E24-4 stands in for `skills.import` policy): strict
  `{source}` body (E24-10), local arm derives slug/key from
  SKILL.md frontmatter with upstream derivation, verbatim
  422s (missing path, no SKILL.md, reserved key), success
  201 `{imported, warnings}`. Remote arms (URL/GitHub/
  skills.sh) loud 422 `Remote skill import is deferred
  pending the owner SSRF decision` — never fetches.
  install-catalog/browse/scan/install-update ABSENT-FEASIBLE
  deferred loud unchanged.

## Process note

The DB lane correctly fired BLOCKED pre-implementation: 0048
necessarily flips three through-0047 ledger asserts §12 had
not named. SRV-S1 landed the fully pinned §12-S DB spec in
the shared workspace; E24-11 ratified the three flips
(`phase13_store.rs`, `store.rs`, `phase19_store.rs`).
Coordinator ratifies: the block was the protocol working as
designed, and the ratified flips are recorded loud.

## Reviews and gap-fix

- Correctness: 1 process BLOCKER (ledger flips — ratified
  E24-11, above) + 3 MEDIUMs. Security: no BLOCKER, 1 MEDIUM.
- Gap-fix fixed all 3 correctness MEDIUMs at root,
  mutation-proved: fork summaries copy real
  `sourceType`/`sourceLocator`; import paths dot-segment
  normalized (`path.resolve` parity); reserved
  `paperclipai/paperclip/` import keys 422 verbatim.
- Security MEDIUM-1 = E24-9: local import has no
  boundary gate (`assertLocalImportSourceAllowed`). DEFERRED
  LOUD as a named §13 hardening item — not accepted-risk by
  silence. Mitigants: board-only gate before any FS touch;
  dir walk skips symlinks. The gate needs a
  managed-root/workspace-roots substrate verify lane.

## Carried LOWs (loud, deferred)

Unbounded walk/read sizes (LOW-1); empty-env-key collision
(LOW-2); collector alphabetical order vs insertion (composed
404 envKey naming only); resolve-before-validation on
doubly-invalid bodies; HTTPS-credentials/query/fragment
deferred-string message (same status); explicit-key
precedence corner; scalar frontmatter parser vs YAML deltas;
version-selector ≥2^53 skipped; no activity-log rows
(`secret.binding.created`, `company.skills_imported`);
`deleted_at IS NULL` vs upstream `status != "deleted"`
micro-divergence.

## Coordinator gates (0.1.26)

fmt `--check` clean; enumeration exactly 1236; full workspace
1236 passed / 0 failed; clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only); both smokes
PASS; scenarios 10/10.

Dispositions: contract §13. Inventory: §21 addendum. Next:
Phase 25 — smaller chunk per BACKLOG (chat management
remainder / issues families / import-boundary-gate substrate
verify); skills URL arm still behind owner SSRF decision.
