# Phase 25 review — boundary gate + secret_ref twin (checkpoint/0.1.27)

Date: 2026-12-09. Base: `checkpoint/0.1.26` (1236 tests enumerated).
Result: **1262 tests enumerated** (coordinator `--list` verified;
full workspace run 1261 passed + 1 known isolated-green gemini
flake, 0 regressions). Zero new routes (catalog unchanged
277/362), zero new migrations (through 0048), zero new
dependencies.

Workflow: 11 agents (2 verify, architect, DB, SRV-G1, SRV-G2,
INT, security + correctness reviews, gap-fix, synthesis).
Reviews ran as independent session-model lanes (muse-wonder
ids still not in this session's catalog — Phase-21…24
precedent). INT's pre-gap-fix run was compile-RED: the
DB lane had not landed the E25-6 read op the G1 gate calls;
gap-fix landed it (mutation-proved), so coordinator gates
are the first full green run — recorded loud.

## Slice verdicts

- G1 skills-import boundary gate — PASS shipped halves.
  `assertLocalImportSourceAllowed` parity inside the import
  local arm, order board → classify → gate → reads: realpath
  availability 422 (`skill_source_validation_failed`),
  `__packages__` cache exclusion 422 incl. ancestor denial,
  approved roots (managed skills root + every non-blank
  workspace cwd + per-project managed folder incl.
  zero-workspace `_default`) with canonicalize-failures-
  dropped and component-wise containment, outside ⇒ 403
  boundary verbatim incl. remediation. Bespoke bodies; the
  one authorized pin flip (missing-path echo → availability
  body, E25-1) landed. Provenance half ABSENT-FEASIBLE
  deferred loud (E25-2): no `access_source_id` substrate —
  recorded in-code with upstream refs, not partially
  scanned. E24-9 security MEDIUM discharged for shipped
  halves.
- G2 plain secret_ref twin — PASS; E24-1 discharged.
  `sync_secret_refs_for_target` on the 0026 table (no
  migration): in-tx sorted-dedup secret asserts first
  (missing/deleted/cross-company/scope verbatim surfaces;
  non-deleted inactive passes), 3-branch delete
  (replace-all / first-segment prefix / empty⇒all), upstream
  defaults, whole-tx rollback on UNIQUE conflict,
  `Value::Array` return. Collector parity (env + top-level
  sites, GUID-strict, silent skips for GUID-shaped invalids)
  + pre-write validation on create/patch (access-alias
  shape, credential-shaped alias verbatim, exact 6-entry
  class-3 allowlist, existence 404/422s). Sync order
  plain→user. Divergences bounded: `details.code` dropped
  on the G2 wire (E25-9), `systemPurpose` 403 omitted-vacuous
  (no column), E24-2 post-commit atomicity extended to the
  two-sync sequence (E25-11 — second-sync failure leaves
  mixed-generation bindings; root fix needs shared-tx
  substrate).

## Reviews and gap-fix

- Security: 1 BLOCKER (missing E25-6 read op) + 1 MEDIUM
  (S7 `secretId` exemption accepted non-GUID credential
  stashes). Correctness: 1 BLOCKER (same op) + 1 MEDIUM
  (two-sync partial writes).
- Gap-fix landed the read op (`list_project_workspace_roots`,
  primary-first ordering, mutation-proved) and the S7 GUID
  gate (both exemptions require GUID-shaped `secretId`;
  non-GUID rejects 422 pre-collect; mutation-proved).
  Coordinator ratified both as E25-10 (S7 exception narrows
  E25-9 collector-skip) and E25-11 (MEDIUM-2 dispositioned
  under E24-2, carried loud).
- Coordinator gate fix (post-workflow): clippy
  `double-ended-iterator-last`/`filter-next` at
  `routes_skills.rs:2610` → `.rfind(...)`; import tests
  re-verified 12/12, clippy clean.

## Carried LOWs (loud, deferred)

Dot-segment repo-name derivation vs WHATWG; TOCTOU
gate-canonicalize→lexical re-read (upstream-parity shape);
blank class-3 key collector-skip (upstream-identical);
cross-company existence oracle (byte-parity, accepted);
bearer-pattern single-whitespace edge (still 422, different
message); root `/` cwd allows-all (E25-7 pin-accepted);
collector numeric edges (>2^53, chars vs UTF-16 units) and
existence-error precedence. Standing: G1 provenance half,
systemPurpose, shared-tx atomicity, PG branches of both new
ops (owned-instance proof 0006–0048 deferred), connection
arm (E24-8).

## Coordinator gates (0.1.27)

fmt `--check` clean; enumeration exactly 1262; full workspace
1261 passed (sole failure `gemini_version_rewrite_rows` —
known load-dependent flake, isolated rerun green, adapters
untouched this phase); clippy `-D warnings` clean (after the
`.rfind` fix above); audit 0 vulnerabilities (1 allowed
chrono RUSTSEC-2026-0543); zero dependency changes
(Cargo.lock version-only); both smokes PASS; scenarios 10/10.

Dispositions: contract §12 (E25-10/E25-11) + §13. Inventory:
§22 addendum. Next: Phase 26 — smaller chunk per BACKLOG
(chat management remainder first candidate).
