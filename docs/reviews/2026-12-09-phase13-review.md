# Phase 13 review — secrets providers, issues wave, access Tier B (checkpoint/0.1.15)

Date: 2026-12-09. Base: `checkpoint/0.1.14` (894 tests enumerated).
Result: **948 tests enumerated** (coordinator-verified count);
fmt clean (coordinator `--check` exit 0 at gate start); clippy,
audit, smokes and scenarios verified at close-out below.
Zero new dependencies. Migrations 0038–0041.

Workflow: 13 agents (2 verify lanes, architect, DB lane first
alone, 4 server lanes, INT, security + correctness reviews,
gap-fix, synthesis). The DB-barrier ordering fixed Phase 12's
BLOCKED-BY-LDB failure: no lane reported blocked.

## Slice verdicts (post-gap-fix)

- T1 SECRETS-B providers — PASS clean. 12 routes: descriptors
  (local configured=true; aws/gcp/vault honest false), global +
  per-config health, config CRUD with locks and default
  exclusivity, discovery-preview and remote-import registered
  loud 422 with zero rows (no AWS SDK under zero-dep rule).
- T2 SECRETS-C user secrets — PASS clean. Definitions CRUD +
  coverage (admin gate via membership role), me/user-secrets
  local-managed only, owner isolation uniform 404, identity-
  less board 401.
- T3 issues wave — PASS with loud divergences. Diagnostics
  (blockers/wakes/subtree), activity reads incl. run-issues
  200-`[]` oracle closure, recent-comments (conversation branch
  always-false, no substrate), presence (0040; board-only,
  throughCommentId loud 422, agent archive loud 403), verdicts
  submission. Resolve-from-comment stays absent 404 loud
  (needs run-binding + conversation columns).
- T4 access Tier B cheap — PASS with divergences. Onboarding
  manifest/.txt (accepted-check fork parity, path-only),
  cli-auth challenges x5 + `/cli-auth/me` (0041; CAS approve
  mints key in-tx, replay same-user idempotent / other 409,
  agent_key loud 422). LocalImplicit approve/me fail-closed
  403/401 vs upstream success (recorded).
- T5 chat hardening + resolve_blocker — PASS post-gap-fix.
  Lane C brief-overrode contract ADJ-3/ADJ-4 (settable bot
  ids, verify-first paused); correctness BLOCKED on that,
  gap-fix reverted both to contract pins (fail-closed mention
  gate, pre-verification paused 200 parity) and kept limiter
  eviction. `resolve_blocker` executes via dedicated store
  op. Two identity holes closed with mutation-counterfactual
  tests: nil-user board actor could decide decisions (401
  guard at `board_user_id`) and could mutate presence state
  (401 guard at presence writers).

## Residuals (loud, coordinator-owned)

- D13-8/D12-4 carry: decide is board-only for real-user board
  actors (no audience/origin policy substrate); nil-identity
  hole closed, policy lane still owed.
- Verdict reachability: `request_item_verdicts` rows are not
  creatable via POST /interactions (kind excluded), so the
  verdicts route currently serves store-seeded rows only.
- Pre-existing `board_user_id` local-board fallback sites in
  activity attribution unchanged (local-implicit flows depend
  on them; presence was the flagged Phase-13 writer).
- Postgres live proof 0006–0041 deferred loud (D13-7); 0038
  backstop unique may fail pre-existing DBs that already hold
  duplicate live user-scope values.

## Deferred loud (never fake success)

AWS discovery/remote-import 422, secrets proposals/agent-me/
access-events/declarations mediation, resolve-from-comment
404, audit agent-actions pair 404, invite logo/test-resolution
(SRF oracle)/invite skills 404, cli-auth agent_key 422, chat
publications + other providers 422 + 48 mgmt routes, decisions
create_issue/cancel_issue_tree deferred rows, skills
DELETE/rename/import + policy gate, import goals/issues/skills
waves + export projects, OAuth-AS 107 (owner AS decision).

## Counts

894 → 948 enumerated (+54). Catalog 224 → 257 entries
(+33 Phase-13 rows; secrets +15 paths, issues +11, access +7;
python `.route(` cross-check missing=0 extra=0 by INT).
Inventory addendum appended from contract §10.

Known flakes unchanged (isolated-green, files untouched):
adapters hermes/gemini parallel-load; server
`call_api_strips_credential_headers` ETXTBSY spawn race.
