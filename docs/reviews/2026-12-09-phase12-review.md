# Phase 12 review — inventory long tail (checkpoint/0.1.14)

Date: 2026-12-09. Base: `checkpoint/0.1.13` (850 tests enumerated).
Result: **894 tests, 0 failed**; fmt clean; clippy `-D warnings`
clean; `cargo audit` 1 allowed warning (chrono unmaintained,
pre-existing); both `/tmp` smokes PASS; live scenarios
`scenarios/pc-scenarios.py` **10/10** on the close-out binary.
Zero new dependencies (Cargo diff empty). Migrations 0034–0037.

Workflow: 16 agents (6 research/pin lanes, architect, 4 impl
lanes, INT, security + correctness reviews, gap-fix, synthesis).
Max fan-out per owner rule. No lane committed; coordinator
closed out.

## Slice verdicts

- S1 chat ingress core — PASS. 10 routes (management subset +
  Slack/GitHub webhook ingress, HMAC v0/sha256=, 300s skew,
  1MiB cap, durable dedupe). Publications and non-Slack/GitHub
  providers loud 422; 48 management routes absent 404.
- S2 access Tier A — PASS. 26 methods, 0035 (invites, join
  requests, principal grants, `locked_profile`, multi-admin
  index drop per D12-1). Invite-grant smuggling via
  `defaultsPayload.agent.grants` was a review BLOCKER; gap-fix
  clamps at create and re-filters at mint, with mutation-
  counterfactual regressions.
- S3 secrets SECRETS-A — PASS post-gap-fix (was correctness
  BLOCKER store-only). 0036 widening + versions; HTTP lane:
  rotate, metadata-only PATCH split (value in PATCH = loud
  422 directing to rotate), usage, catalog `{id,name,key,
  status}`, owner-only user-scope reveal/resolve (non-owner
  board = indistinguishable 404; legacy create bypass closed
  in store). SECRETS-B/C stay deferred loud.
- S4 case annotations — PASS. 0037 child-first rebuild with
  exactly-one-owner CHECK; 7 routes triple-scoped
  (company, case, document); PUT/restore remap wired.
- S5 import wave 2 (projects) — PASS. `include.projects`
  legal in preview/apply, single-tx `import_apply_atomic`
  (agents → projects → reportsTo, in-tx recheck, rollback
  covers secrets/bindings/workspaces). Export projects stays
  deferred loud.
- S6 skills writes + decisions `assign_issue` — PASS bounded.
  Managed create, subset PATCH, files PATCH/DELETE over
  version inventory (SKILL.md utf8-only, canonical base64,
  executable refused, OCC). Skill DELETE/rename/import stay
  deferred. `assign_issue` executes under recorded D12-4
  board-only divergence; other 3 effect types deferred rows.

## Security review outcome

Initial verdict NOT CLEAN with 2 BLOCKERs + 1 HIGH (access
smuggling; chat null sourceTrust treated trusted-equivalent;
secrets owner cure unwired). Gap-fix cured all three plus the
revoke-current MAJOR (one-line id-by-hash lookup; handler now
functional, flip recorded as contract §11.1 amendment). Chat
ingress now stamps quarantined low-trust on every comment —
this supersedes the D12-2 null pin (contract amended loud).

Residual MEDIUMs, unchanged and loud (not faked, not hidden):
chat mention/workspace fences inert via HTTP (bot ids not
settable), paused-endpoint pre-verification status oracle,
rate-limiter bucket non-eviction; decisions assign authority
D12-4; import setup/cleanup commands carried without preview
warning; issue description has no source_trust substrate.

## Deferred loud (never fake success)

Chat publications + Discord/Teams/Telegram/Photon ingress,
48 chat management routes, OAuth-AS 107 routes, access Tier
B/C, SECRETS-B/C + proposals + agent-me + access-events, full
issues-tail, import export-projects/goals waves, skills
DELETE/rename/import-install + policy gate, decisions
resolve_blocker/create_issue/cancel_issue_tree, email ingress,
Postgres live proof 0006–0037 (D12-6, owned instance only).

## Counts

850 → 894 enumerated (+44 net: chat/access/annotations/
secrets-core/import/skills/assign matrices, minus §11.1 flips).
Catalog: 221 paths / 295 methods cross-checked by INT.
Inventory addendum appended to
`docs/plans/2026-12-09-phase11-inventory.md` §10 (mechanical,
verbatim from contract §10).

Known flakes unchanged (isolated-green, files untouched):
adapters hermes/gemini parallel-load; server
`call_api_strips_credential_headers` ETXTBSY spawn race.
