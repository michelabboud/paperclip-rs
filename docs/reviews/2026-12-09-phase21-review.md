# Phase 21 review — secrets declarations mediation (checkpoint/0.1.23)

Date: 2026-12-09. Base: `checkpoint/0.1.22` (1139 tests enumerated).
Result: **1158 tests enumerated** (coordinator `--list` verified;
full workspace run 1158 passed / 0 failed). Migration 0045
added (through 0045), zero new routes, catalog unchanged
266 paths / 350 ops, zero new dependencies.

Workflow: 11 agents (3 verify, architect, DB, server, INT;
review lanes routed to muse-wonder per owner instruction —
see Process below) + coordinator amendment (§12) + resume
relaunch (DB/SRV/INT/reviews/gap-fix/synthesis).

## Slice verdicts

- C1 declarations mediation — PASS post-gap-fix. Migration
  `0045_user_secret_declarations.sql` (upstream TEXT mirror,
  unique target-path index, FK cascades) + store
  `sync_user_secret_declarations_for_target`,
  `get_user_secret_declaration`,
  `find_user_secret_declaration_source_secret_id` + widened
  `apply_secret_binding_approval` user-scope branch
  (definition-active Conflict 409 verbatim, verbatim
  `user_secret_ref` adapter value, in-tx declaration upsert,
  NO `company_secret_bindings` row; serialized begins).
  Routes: proposer-keyed declaration fallback at binding
  create (undeclared/wrong-owner/NULL-link → uniform 404
  `"Source secret binding not found"`, no oracle);
  `DEFER_USER_SCOPE_BINDINGS` const retired at both sites;
  direct-`secretId` user-scope arm unchanged 404. Heartbeat
  runtime guard stays deferred loud (declared secrets do
  not resolve at runtime yet).
- DB-lane BLOCKED trigger fired correctly at build time
  (third unlisted migration pin in `phase19_store.rs`);
  coordinator §12 authorized the flip + V-diff rulings
  before relaunch. Lanes re-ran clean under the amendment.
- Gap-fix (bounded self-review, see Process): no
  BLOCKER/HIGH; 1 MEDIUM fixed at root cause — prefix-mode
  sync DELETE used SQLite case-insensitive `LIKE`, deleting
  case-variant rows (`ENV.*` for prefix `env`) on SQLite
  only; replaced with portable case-sensitive `substr`
  predicate (`lib.rs:9420`); regression test
  `sync_prefix_delete_is_case_sensitive` mutation-proved
  both directions.
- INT: zero-edit verified (catalog 266/350 unchanged,
  server lib.rs diff 0); workspace 1157 green pre-gap-fix
  test, 1158 at coordinator gates. C2=NONE stands.

## Coordinator rulings recorded

- B21-1 widen `apply_secret_binding_approval` (V1 shape)
  RATIFIED; pinned NEW `apply_secret_declaration_approval`
  op rejected.
- B21-2 proposer keys (run agent + responsible user) at
  create fallback RATIFIED (upstream :413-31; contract's
  proposal-target default corrected by V-diff).
- B21-3 undeclared = 404 `"Source secret binding not
  found"` RATIFIED; `DEFER_USER_SCOPE_BINDINGS` retirement
  RATIFIED incl. the entailed `routes_secrets_phase17.rs`
  422→404 assertion flip (provider-vault half untouched).
- B21-4 NULL/inactive definition: store Conflict verbatim
  409 + create-side NULL-link 404 reading RATIFIED
  (fail-closed, no oracle).
- B21-5 direct-`secretId` arm unwidened 404 RATIFIED.
- B21-6 C2=NONE RATIFIED: V2 chat staging ledger
  (migration 0046 + 4 routes, dispatch deferred) and V3
  skills legacy import (source-columns migration + policy
  wiring) are real bounded slices queued Phase 22+ loud.
- B21-7 store-only sync seeding RATIFIED; third
  migration-pin flip + serialized begins RATIFIED.
- Route tests in NEW `routes_secrets_phase17.rs`-sibling
  file (`routes_secrets_phase21.rs`) vs pin-5 inline
  placement: RATIFIED deviation (phase17 precedent).

## Gaps carried (loud, from gap-fix self-review)

- Store apply treats any non-`user` scope as company arm
  (unreachable via validated inserts; raw-SQL seed only).
- Create via company-binding hit checks definition-link
  parseability only, not existence/active (approve gate
  catches; upstream createBinding also skips) — fail-closed.
- Find-op picks oldest active value deterministically
  (upstream unordered rows[0]).
- Get-op returns rows whose definition is soft-deleted
  (no route consumer today).
- Declaration upsert overwrites at path without a
  bindings-conflict check (B21-1 design; adapter-slot
  gate still applies).
- PG advisory-lock branches SQLite-unproven (house pattern).

## Process: muse-wonder routing

Owner instruction (2026-12-09): route code-review and
gap-fix lanes to muse-wonder. Attempted ids
`muse-wonder` and `muse-wonder-1.1` were BOTH rejected at
admission — neither is in this session's model catalog
(provider meta, profile tbh; session model muse-ember-1.1).
The review lanes never started (zero-attempt failures, no
work lost silently: admission errors are recorded above
and in contract §12/§13). Gap-fix ran on the session model
and performed a bounded self-review (findings above) —
independence loss recorded, not hidden. If the session
model is switched to a catalogued muse-wonder id via
`/model`, routing resumes automatically next phase;
until then review/gap-fix lanes inherit the session model.

## Deferred loud (never fake success)

heartbeat/agent runtime declaration guard; route
declaration-sync writers (store sync seeds only); chat
publications staging+dispatch+other providers+48 mgmt
(Phase 22 candidate, 0046); skills import-install family
(legacy slice candidate); issues deferred families;
import labels/documents/workProducts/attachments/monitor/
recurring/skills waves; OAuth-AS (owner decision);
Postgres live proof 0006–0045; resolve-from-comment
Blockers A–D. Carried: X16-9, W15-1/4/5, Y17-7, D1.

## Counts

1139 → 1158 enumerated (+19: phase21_store 11 incl.
gap-fix regression, routes_secrets_phase21 8; zero net
from flips). Coordinator gates: fmt clean; full workspace
1158 passed / 0 failed (67 suites); clippy clean; audit
0 vulnerabilities (1 allowed chrono); both smokes PASS;
scenarios 10/10 at 0.1.23. Catalog unchanged 266/350
(INT census delta 0). Inventory §18 appended at EOF
(B21-corrected wording vs contract §7 block).

Known flakes unchanged (isolated-green): adapters
gemini probe load flake observed once by INT
(isolated-green 0.07s); ETXTBSY spawn class.
