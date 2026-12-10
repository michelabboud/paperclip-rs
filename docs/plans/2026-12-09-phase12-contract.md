# Phase 12 contract — inventory feasible long tail, lane-sized bounded slices

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.13` (`68ea110`, VERSION 0.1.13, 850 tests
enumerated per `docs/reviews/2026-12-09-phase11-review.md:77`).

Sources for every pin below: `BACKLOG.md:32` (Phase 12+ line),
`docs/plans/2026-12-09-phase11-inventory.md` (slice ids cited per
slice), `docs/reviews/2026-12-09-phase11-review.md:87-92`
(residuals), six Phase-12 research lanes (chat implemented lane
`docs/plans/2026-12-09-phase12-chat-lane.md:1`; access pin; secrets
+ issues-tail pin; cases-annotations + import pin; skills +
decisions pin; adversarial scan). Evidence strings are `file:line`
against bodies opened in those lanes; this contract re-verified
the load-bearing citations against the current tree (section 1).

Hard rules (owner, all lanes, no exceptions): never destructive
commands; tests bind `127.0.0.1:0` only (never 3100/10000, never
lease ports); DB is in-memory/temp SQLite created by the test
itself only (never existing instances, never `DATABASE_URL`);
tests never run real vendor CLIs, cloud/model APIs, or real
chat/provider/webhook deliveries — fake executables plus loopback
stubs on port 0 with task-owned stub servers or oneshot; zero new
dependencies; `CARGO_HOME=/tmp/pl-cargo-home`; lanes do NOT
commit/`git add` (coordinator commits); deferred work is loud
envelopes recorded in section 9, never fake success (no fake chat
delivery, no fake OAuth).

## 1. Baseline verification (this contract, current tree)

- Committed HEAD is `68ea110` (`checkpoint/0.1.13`); committed
  migrations end at `0033_decision_effect_executions.sql`.
  Verified by listing `crates/paperclip-db/migrations/`.
- WORKING TREE IS DIRTY with the uncommitted Phase-12 chat lane
  (prior research result 6): `0034_chat_channels.sql`,
  `crates/paperclip-server/src/routes_chat.rs` (1893 lines),
  `crates/paperclip-db/tests/chat_store.rs`,
  `crates/paperclip-server/tests/routes_chat.rs`, edits to
  `crates/paperclip-db/src/lib.rs`, `crates/paperclip-db/tests/store.rs`
  (migration-head pin already advanced 0033 → 0034, `store.rs:963`
  area asserts count 34), `crates/paperclip-server/src/lib.rs`.
  The task premise "migrations end at 0033" is therefore true
  only of the committed tree. Consequence pinned in section 3:
  **0034 is claimed by S1**; every other slice starts at 0035.
  Research lanes that proposed their own `0034` (access, secrets,
  cases) are renumbered by this contract — superseded proposals,
  recorded so no lane re-derives them.
- S1 chat is therefore a LAND+VERIFY slice, not a build-from-
  scratch slice: the coordinator verifies and commits it FIRST
  (section 2). If verification fails irreparably, S1 reports
  DEFER-LOUD, 0034 is not created, and 0035–0037 renumber by
  coordinator amendment BEFORE any other lane starts (Phase 11
  rule, `2026-12-09-phase11-contract.md:1553-1555`).
- Present substrates re-verified: secrets routes/store
  (`routes_secrets.rs:33-44` routes, `lib.rs:4497` `create_secret`,
  `lib.rs:4092` `SecretRow`); decisions execute match
  (`routes_decisions.rs:1415,1437` execute two types,
  `:1467` deferred recorder); skills routes
  (`routes_skills.rs:32` `routes()`, files read-only);
  case-document routes (`routes_case_documents.rs:33` `routes()`,
  annotations absent note at `:8`); portability apply
  (`routes_portability.rs:1872` `post_import_apply`,
  `:1959` `import_agents_atomic` call, store op
  `lib.rs:770`); chat wiring (`lib.rs:20` `pub mod routes_chat`,
  `routes_chat.rs:76` `pub fn routes()`).
- Scenarios and smokes exist: `scenarios/pc-scenarios.py`,
  `/tmp/pc-smoke.py`, `/tmp/pc-smoke15.py` (gate 5/6, section 11).

## 2. Slice map (one bounded slice per lane; rest deferred loud)

| Slice | Lane | Inventory slice id | Disposition |
|---|---|---|---|
| S1 | CHAT (verify+land) | `chat-channels-management-core` (58) | GO bounded core (already built uncommitted) |
| S2 | ACCESS | `access` (40) | GO Tier A subset (26 routes) |
| S3 | SECRETS (primary) | `secrets-widening` (34) | GO SECRETS-A core only; issues-tail DEFERRED loud (section 5) |
| S4 | CASES | `cases-documents-labels-handoffs` annotations (7) | GO a3 rebuild |
| S5 | IMPORT | `import-apply-core` (wave 2 projects) | GO projects inside existing preview/apply |
| S6 | SKILLS+DECISIONS | `skills-crud-widening` subset + decisions effects | GO skills write subset (4) + `assign_issue` only |

Merge order at INT: S1 → L-DB ops (0035, 0036, 0037) → S2 → S3 →
S4 → S5 → S6 → INT catalog. S4 depends on S3 only through the
shared `create_comment` signature (unchanged this phase; S4
widens annotation ops, not issue comments). S6 decisions
`assign_issue` depends on no other slice. A lane whose store ops
have not landed reports BLOCKED-BY-LDB, never invents a local
stub store (Phase 11 rule).

## 3. Migration ledger (pinned once; lanes never renumber)

Applied in order on fresh in-memory SQLite; registration in
`crates/paperclip-db/src/lib.rs` by L-DB only. Postgres live
proof for `0006`–`0037` stays DEFERRED loud (owned instance
only; `BACKLOG.md:32`, review `:92`).

| # | File | Slice | Content |
|---|---|---|---|
| 0034 | `0034_chat_channels.sql` | S1 | chat endpoints/conversations/deliveries/message-links (already written, uncommitted) |
| 0035 | `0035_access_invites.sql` | S2 | `invites`, `join_requests`, `principal_permission_grants`; `ALTER board_api_keys ADD locked_profile`; `DROP INDEX user_one_admin_idx` (D12-1) |
| 0036 | `0036_secrets_widening.sql` | S3 | `ALTER company_secrets` widening columns + `company_secret_versions` |
| 0037 | `0037_case_annotations.sql` | S4 | rebuild of 0019 annotation tables (exactly-one owner) |

No gaps: every number ships a file + registration row, or the
coordinator renumbers by amendment BEFORE lanes start. S5 and
S6 create NO migration (projects/workspaces tables exist since
`0001_phase1.sql:109,139`; skills subset uses existing
`file_inventory_json`, decisions reuse `0033` execution rows).
House style: TEXT ids/timestamps, `*_json` TEXT payloads, FK
cascades mirroring upstream schemas cited per slice.

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only** (all store
  ops for S1–S6, migration registration, `store.rs` head pin in
  `crates/paperclip-db/tests/store.rs`). No server lane edits it.
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only** (`pub mod` lines, merges, `ROUTE_CATALOG` rows,
  `is_auth_exempt` entries). Adapters untouched. New-route lanes
  deliver `pub fn routes() -> Router<AppState>` in their own file
  and stop; INT merges.
- Named files per lane: S1 `routes_chat.rs` (exists) + tests
  `tests/routes_chat.rs`, `chat_store.rs` (exist); S2 NEW
  `src/routes_access.rs` + NEW `tests/routes_access.rs`; S3 edits
  `src/routes_secrets.rs` + `src/services/secrets.rs`, NEW
  `tests/routes_secrets_core.rs`; S4 NEW
  `src/routes_case_annotations.rs` + NEW
  `tests/routes_case_annotations.rs` (lifts from `routes_mcp4.rs`
  become `pub(crate)` by S4 lane, INT-confirmed at merge); S5
  edits `src/routes_portability.rs` only; S6 edits
  `src/routes_skills.rs` + `src/routes_decisions.rs` only.
- Upstream tree: read-only for every lane (no `cp` writes, no
  server/DB runs).

## S1. Chat ingress core — LAND+VERIFY (0034 already written)

Slice `chat-channels-management-core` (58 routes,
inventory `:162`; ingress bounded-core rule `:184-188`).
BACKLOG `:32`; review `:87`. Full pin:
`docs/plans/2026-12-09-phase12-chat-lane.md:1` (route table,
signature pins, admission mapping, deferred register, tests).
This contract adopts that lane doc wholesale; pins below are
the acceptance checklist the coordinator verifies before commit.

GO routes (10): `POST /api/chat-webhooks/{publicId}/{provider}`
(Slack + GitHub signed only), `GET|POST
/api/companies/{cid}/chat-endpoints`, `GET|PATCH
/api/chat-endpoints/{id}`, `POST .../setup`,
`POST .../setup-secret`, `GET .../conversations`,
`POST .../conversations/{conversationId}/publications`
(**registered, answers deferred-loud 422, sends nothing**),
`GET /api/issues/{id}/chat-binding`. Wiring already present:
`lib.rs:20` mod, merge, auth exemption for ingress, catalog row
(prior result 6 evidence). Store ops already present:
`create_chat_endpoint` (`lib.rs:12726` area),
`insert_chat_delivery` dedupe (`lib.rs:13048` area).

Security pins (verify, do not weaken): exact raw-body HMAC
(Slack `v0` + 300 s skew; GitHub `sha256=`), 1 MiB cap → 413,
600/min per publicId+peer → 429, endpoint fences
(archived/revoked/unknown → 404, paused → 200 ignored),
dedupe on `(endpoint, provider_event_id)`, fixture secrets in
tests only, oneshot/in-memory only, no live provider call.
**sourceTrust on ingress comments stays null in bounded core**
(D12-2, coordinator/security decision point — recorded
divergence, never silently stamped; stamping is a one-line
follow-on only if the security lane rules so).

DEFERRED loud (section 9): outbound publications 422;
Discord/Teams/Telegram/Photon verification 422; 48 management
routes (Slack/GitHub registration+OAuth, resources,
principals/identity-links, activity, replay/resolve, test
flows) stay absent 404. Postgres proof of 0034 owed.

## S2. Access management bounded subset — Tier A (0035)

Slice `access` (40 routes, inventory `:163`, rows `:357-398`).
Pin source: access research lane (Tier A/B/C). Substrate today:
`company_memberships` mirrors upstream 1:1
(`0001_phase1.sql:48-61`); Rust authz ignores `membership_role`
(`auth.rs:164` presence-only) — Tier A gates are scoped to
access routes ONLY (recorded DIVERGENT-BOUNDED, inventory D3
precedent); the rest of the server keeps presence semantics.

GO routes (26), exact paths (axum `{param}` form):
invites (5) `POST /api/companies/{cid}/invites`,
`GET /api/companies/{cid}/invites`,
`POST /api/invites/{inviteId}/revoke`, `GET /api/invites/{token}`,
`POST /api/invites/{token}/accept`; join requests (4)
`GET /api/companies/{cid}/join-requests`,
`POST .../join-requests/{requestId}/approve`, `POST .../reject`,
`POST /api/join-requests/{requestId}/claim-api-key`; members (6)
`GET /api/companies/{cid}/members`, `GET .../user-directory`,
`PATCH .../members/{memberId}`,
`PATCH .../members/{memberId}/role-and-grants`,
`PATCH .../members/{memberId}/permissions`,
`POST .../members/{memberId}/archive`; admin (5)
`GET /api/admin/users`, `POST .../{userId}/promote-instance-admin`,
`POST .../demote-instance-admin`,
`GET|PUT .../{userId}/company-access`; bootstrap (1)
`POST /api/bootstrap/claim`; board keys (4)
`GET|POST /api/board-api-keys`, `DELETE /api/board-api-keys/{keyId}`,
`POST /api/cli-auth/revoke-current`; OpenClaw prompt (1)
`POST /api/companies/{cid}/openclaw/invite-prompt` (shares invite
create). All other 14 `access` routes are Tier B/C (section 9).

Migration 0035 (upstream shapes verbatim): `invites`
(`token_hash` unique, `invite_type`, `defaults_payload`,
expiry/revoked/accepted), `join_requests` (claim hash+expiry,
partial pending-human uniques), `principal_permission_grants`;
`ALTER board_api_keys ADD locked_profile TEXT`; **DROP
`user_one_admin_idx`** for upstream multi-admin parity
(`claim_first_admin` count-guard CAS survives; D12-1 attributes
the decision, lane does not re-decide). Board-key `scopes`
stay the Rust flat string list (`auth.rs:257-275`); upstream
`{channels,actions}` jsonb NOT adopted (D12-5).

Store ops (L-DB, exact): `create_invite(...)` (route retries
token collision ×5), `get_invite_by_token_hash`,
`list_company_invites(cid, state, limit, offset)`,
`revoke_invite`, `accept_invite_cas`, `create_join_request`,
`list_join_requests`, `update_join_request_status_cas`,
`claim_join_request_cas`, `ensure_membership`,
`list_company_members`, `get_membership`,
`set_principal_grants` (tx replace), `update_member_tx`,
`archive_member_tx`, `set_user_company_access_tx`,
`list_users_search(query, 50)`, `set_user_instance_admin(bool)`,
`create_board_key`, `list_board_keys`, `revoke_board_key`.
Reuse existing `insert_agent_key` (`lib.rs:3128` area) for claim.

Security pins (adversarial lane, binding): hashed token at
rest (32-byte random, sha256, 72 h TTL), expiry+revoked
rechecked on EVERY token sub-route, single-consume CAS,
per-IP limiter keyed on socket peer (never XFF), **explicit
projection — never spread raw row/`tokenHash`** (upstream
residual not copied), no client-host `inviteUrl` building,
**role clamp added where upstream omits it: new role rank <
actor rank AND granted keys ⊆ actor's own** (recorded
hardening divergence), human accept requires board session,
agent claim-secret CAS + timing-safe compare. No mailer exists
upstream or Rust: token returns in 201 body; tests oneshot +
`connect_memory`, zero sockets. Omit-loud: chat/muse membership
notifications + connection sweep (no substrate). Gate =
LocalImplicit | instance-admin | role-default grants (port
`grantsForHumanRole` verbatim) | explicit grant row, null scope
only; non-null scope denies loud. Full `authorization.decide()`
and TOOLACCESS-OAUTH-AS (107) firm-deferred (section 9).

## S3. Secrets-A core — PRIMARY (0036); issues-tail deferred loud

Slice `secrets-widening` (34 routes, inventory `:165`). Pin
source: secrets/issues research lane (SECRETS-A/B/C + ISSUES-A/B/C).
**Primary pick (exactly one): SECRETS-A.** Rationale: the
adversarial lane found present-day exfiltration (no
`owner_user_id`; board reveals any user-scope secret; any agent
resolves any company secret by name — `routes_secrets.rs:393-420`,
`lib.rs:4493` area) that must be cured before widening. Issues
diagnostics has no blocker and is deferred whole (below).

GO = SECRETS-A only (5 surface changes, no new route paths
beyond rotate/catalog/usage which fold into existing files):
(1) `POST /api/secrets/{id}/rotate` (upstream
`secrets.ts:1005`; company-scope only in bounded core);
(2) PATCH split — upstream PATCH never rotates value
(`validators/secret.ts:165-175`); Rust PATCH today requires
value+rotates (`routes_secrets.rs:341-351`) — BREAKING flip
(section 11.1): metadata-only PATCH (upstream fields), value
rotation moves to rotate; (3) usage read over existing 0026
bindings (`secrets.ts:1089`); (4) catalog after the `key`
column lands, company-gate adaptation of `secrets:read`
(recorded divergence); (5) hardening in the same migration:
`owner_user_id` + owner-only reveal/resolve for user scope,
agent resolve stays company-scope-by-name only (existing
`:413-417` guard kept) — binding/run-bound agent resolve is
NOT claimed (access-events/agent-me gated on resolve-funnel
consolidation, deferred).

Migration 0036: `ALTER company_secrets ADD` `key, provider,
status, managed_mode, external_ref, provider_config_id,
description, owner_user_id, user_secret_definition_id,
owner_agent_id, owner_project_id, owner_plugin_id,
last_resolved_at, last_rotated_at, deleted_at` (shape CHECK
reserved: company = owners null; instance enum reserved, no
HTTP surface) + `company_secret_versions` table. `SecretRow`
(`lib.rs:4092`) gains the columns; `create_secret` signature
extends with a struct/bounded params — L-DB pins exact param
list at implementation, contract fixes names/order above.
Providers stay `local_encrypted` only; `aws/gcp/vault` remain
loud `UnsupportedProvider` (AWS SDK = new deps, forbidden).

DEFERRED loud (section 9): SECRETS-B (provider-configs CRUD,
health, discovery-preview, remote-import), SECRETS-C
(user-secret definitions + me/user-secrets CRUD beyond the
hardening above), proposals (6), agent-me (2), instance scope
(no routes), access-events (1). **Issues-tail subset
(ISSUES-A diagnostics/activity-reads = 8, ISSUES-B presence,
ISSUES-C verdicts) is NOT funded this phase**: all stay absent
404; re-entry requires per-row SQL visibility incl task-bridge
exclusion (adversarial pin) and its own slice study. Inventory
stale note carried: `issues-labels` already DONE Phase 11
(`0031_labels.sql`) — do not re-count.

## S4. Case annotations — a3 rebuild (0037)

Slice `cases-documents-labels-handoffs` annotation rows
(inventory `:712-718`, 7 routes; review `:37-38` deferred loud
own sub-slice). Pin source: cases/import research lane (R3
re-verified vs current bodies; one stale Phase-11 citation
corrected: execution-trust gate is NOT wired on annotation
routes — pin = existing case gates `load_case` +
`assert_case_read_trusted_for_loaded` /
`assert_case_write_trusted`, `routes_cases.rs:309,328`).

Migration 0037 REBUILD (SQLite cannot drop NOT NULL / add
CHECK; runner single-tx FK ON, `lib.rs:281,312`): threads
rebuild — `issue_id` nullable FK cascade, NEW `case_id` FK
cascade, `CHECK ((issue_id IS NOT NULL)+(case_id IS NOT NULL)=1)`
(the `<>` form is the PG-portable spelling; EXACTLY-ONE check
covers issue+case only, routines EXCLUDED recorded divergence);
comments rebuild — `+issue_id, case_id, document_id NOT NULL,
author_type CHECK agent|user`, exactly-one CHECK, owner/doc
backfilled from thread, `author_type` from `author_agent_id`
presence; reactions FK re-pointed unchanged shape. Child-first
drop + rename (FK refs auto-rewrite). Anchor-snapshot audit
table stays deferred loud. Rebuild test: pre-seeded issue
thread/comment/reaction survive; CHECK rejects both-null and
both-set.

Store widening (L-DB, back-compat `Value` ops):
`create_annotation_thread` accepts `caseId` XOR `issueId`
(exactly one else `InvalidData`; same-company validate);
NEW `list_case_annotation_threads(company, case, document,
status, include_comments)` ORDER `updated_at DESC, id DESC`
(issue ASC op untouched); NEW
`list_open_case_annotation_threads(company, case, document)`;
`add_annotation_comment` accepts optional
`caseId/issueId/documentId/authorType`, validates equality
with thread owners, stamps them, bumps thread `updated_at`;
`set_annotation_reaction -> StoreResult<bool>` changed-signal
(issue caller ignores bool); projections gain `caseId`
(thread) and `caseId/documentId/authorType` (comment).
Remap op is owner-agnostic already (`lib.rs:11924` area).

GO routes (7, extend via NEW `routes_case_annotations.rs`,
order: `assert_enabled` → `load_case` → `validate_document_key`
422 → trust gate → document 404 → body → store → activity):
`GET .../annotations`, `GET .../annotations/{threadId}`,
`POST .../annotations` (strict keys; base≠latest 409; anchor
mismatch 422; `issueCommentId` accepted-ignored forced null;
201 `{thread, comments:[c]}`), `POST .../{threadId}/comments`,
`PATCH .../{threadId}` (same-status 200 unchanged),
`PUT|DELETE .../{threadId}/comments/{commentId}/reactions/{emoji}`
(reaction ∉ 4 → 422 house). Activity kinds
`case.document_annotation_*` per pin. Remap wired into case PUT
(existing body only) + restore, handler-side
(`document_anchors::remap_anchor`), activity WITHOUT snapshotId.
Every op scopes by the triple `(company, case, document)`
resolved from the case-document link — never threadId alone
(adversarial pin). Lifts from `routes_mcp4.rs`
(`parse_annotation_body`, `annotation_actor_fields`,
`fetch_annotation_comment_with_reactions`) become `pub(crate)`.

## S5. Import wave 2 — projects (no migration, no new routes)

Slice `import-apply-core` (inventory `:823`; review `:43-47`
bounded company+agents only). Pin source: cases/import lane.
Wave 2 lives INSIDE existing preview/apply routes
(`routes_portability.rs:1450,1872`); no new route slice.

GO: `include.projects:true` becomes legal in preview — remove
the deferred error (`routes_portability.rs:1184` area;
`include.issues`/`include.skills` stay deferred errors).
`projectPlans {slug, action: create|skip, plannedName,
existingProjectId, reason}` filled (today hardcoded `[]`,
`:1474`); agent_safe NEVER updates (update only
board_full+replace, replace stays refused `:1890`); collision
by `slugify(name)` vs existing names (no `url_key` column,
`0001_phase1.sql:109`): skip → existing id; rename →
`uniqueProjectName "Name 2"` + slug; `nameOverrides[slug]`
applies. Env bindings validated agent_safe in preview
(unknown kind = preview error). Apply: lead from
`leadAgentSlug` via imported∪existing slug map (unresolved →
null + recorded warning); plain env → `projects.env`; secret
env via `envInputs[projectSlug]` → ciphertexts pre-tx under
slot `project:{slug}\x1f{key}` → mint `company_secrets` +
`company_secret_bindings(target_type=project)` in-tx; icon
verbatim-or-null (upstream allowlist deferred, recorded);
status verbatim if in `ProjectStatus` (`domain:270`) else
`backlog`; `executionWorkspacePolicy` default-workspace
strip-then-hydrate from workspace key map in-tx; workspaces
INSERTed in-tx (table exists `0001:139`, no store op).
Manifest has NO goal field → `goal_id` NULL, `project_goals`
untouched (goals = later wave).

Store (L-DB): NEW
`import_apply_atomic(company_id: Uuid, agent_inputs: &[Value],
project_inputs: &[Value], ciphertexts: &BTreeMap<String,String>)
-> StoreResult<Value>` — one tx: existing agents section →
projects section (ids minted first) → reportsTo second pass
(already in agents section). `import_agents_atomic`
(`lib.rs:770`) delegates with empty `project_inputs` (existing
caller/tests untouched in shape). Response gains
`projects: [{id, name, action}]`; activity
`company.imported` details gain `projectCount`.
**In-tx FK/slug recheck is binding** (adversarial pin):
preview runs outside tx, so slugs, lead, secret names and
workspace keys are re-validated inside the tx; bad project
FK/env aborts the WHOLE tx including agents (recorded
stronger-than-upstream divergence). Approval side-effects
stay post-commit best-effort activity only (no hire approvals
for projects). Export `include.projects` STAYS deferred loud
(`:744` area) — wave 2 is import-only; round-trip gap recorded.

## S6. Skills write subset + decisions `assign_issue` (no migration)

Slices `skills-crud-widening`/`skills-files`
(inventory `:893-912`); decisions effects (review `:90-92`).
Pin source: skills/decisions lane + adversarial scan.
**Bounded picks (exactly these):**

(a) Skills write (4 routes, board-only pin
`require_company_board`, `routes_skills.rs:135-138`; D7 policy
gate NOT wired silently, D12-3): `POST
/api/companies/{cid}/skills` create — managed-DB only, accept
`name/slug/description/markdown/categories/sharingScope` only,
422-loud on `folderId/forkedFromSkillId/idempotencyKey/iconUrl/
color/tagline/authorName/homepageUrl`; `PATCH
/api/companies/{cid}/skills/{skillId}` SUBSET —
`description/categories/sharingScope` only (columns exist),
other schema fields + `public_link` 422-loud; `PATCH
.../skills/{skillId}/files/{path}` — inventory-aware publish
over `file_inventory_json`: `assert_skill_snapshot_path`
(`routes_skills.rs:529-546`), caps 100 MiB / 10000 files,
SKILL.md utf8-only + canonical base64 + `expectedVersionId`
OCC, new revision + current flip + markdown sync; **MUST land
with replacement of the hardcoded single-file snapshot**
(`lib.rs:11237-11239`, fork `:11327-11329`) or version-create
silently drops written files (binding precondition);
`DELETE .../files/{path}` — managed logic (folder prefix,
SKILL.md 422, 404, new version). Ingest validation on EVERY
entry path + normalized-collision reject + executable-bit
gating are binding (adversarial pin: caller `executable` flag
is a supply-chain path — reject executable=true loud unless
board policy later allows). DEFERRED loud: DELETE skill
(usage/protected-version substrate absent), rename (disk-folder
semantics), import/install slice (13+13), update-status/
update-diff/audit/reset, `local_path` branch, idempotency
receipts.

(b) Decisions: **`assign_issue` is the ONLY newly executed
effect type.** Executor mirrors `execute_decision_status_effect`
(claim/existence/strict-staleness/comment/finish,
`lib.rs:8849` area) inside `execute_decision_effects`
(`routes_decisions.rs:1347`): assignee must exist in the
decision company (agent row exists; user id non-empty),
exactly-one-assignee validation kept (`:513-525` area),
interpolation as `:1443-1446`. Authority divergence RECORDED
(D12-4): upstream origin-intersection + decider `tasks:assign`
(`decisions.ts:459-478`) has no Rust substrate (`auth.rs:82-119`
company-gate only); bounded core continues board-only +
signed-spec (`verify_row`) like the two shipped types — board
click is the human approval; **main risk stated plainly: an
agent-created decision can reassign any company issue to any
agent/user on board click with no origin-consent recheck.**
If the owner wants parity, fund origin-intersection FIRST and
`assign_issue` stays deferred instead (coordinator records the
choice before S6 starts; lane never decides). DEFERRED loud:
`resolve_blocker` (needs blockedBy store op; second in queue,
re-entry terms in section 9), `create_issue` (NewIssue lacks
`blockedByIssueIds`, `lib.rs:452-461` — partial shape would
drop blockers silently), `cancel_issue_tree` (destructive;
no descendant collector, no signed descendant-set validation).

## 9. Deferred register (loud; never fake success)

| Item | Envelope | Re-entry |
|---|---|---|
| Chat outbound publications | registered route → 422, sends nothing, no row | live provider senders (owner rule) |
| Chat Discord/Teams/Telegram/Photon verify | 422 after endpoint resolution | SDK adapters ported + fixture-secret tests |
| Chat 48 mgmt routes (OAuth/registration/resources/principals/activity/replay/test) | absent 404 | each substrate named in S1 lane doc |
| Chat ingress `sourceTrust` stamp | null (D12-2) | security-lane ruling |
| Access Tier B: cli-auth challenges ×5 + `/cli-auth/me` | absent 404 | `cli_auth_challenges` table + board-key mint (Tier A landed) |
| Access Tier B: invite logo/onboarding/skills/test-resolution | absent 404 | storage substrate; SSRF review for test-resolution |
| Access Tier C: TOOLACCESS-OAUTH-AS (107), full `decide()`, non-null grant scopes, invite email | absent 404 / deny-loud | owner AS-substrate decision |
| Secrets-B/C, proposals, agent-me, access-events, instance | absent 404; providers loud UnsupportedProvider | resolve-funnel consolidation; SDK decision for AWS |
| Issues-tail (all ISSUES-A/B/C + queued/recovery/watchdog/work-products/attachments/feedback/grants/tree-control/compact/search) | absent 404 | per-row visibility + own slice studies |
| Cases snapshot audit table | deferred loud (no table) | snapshot slice |
| Import goals/issues/skills waves; export projects | preview/apply deferred errors stay; export error stays | later waves (BACKLOG `:32`) |
| Skills DELETE skill/rename/import-install/policy gate | 404/422 loud as pinned | usage substrate; D7 ruling (D12-3) |
| Decisions resolve_blocker/create_issue/cancel_issue_tree | `failed`/`deferred_effect_type` rows (existing loud path) | blockedBy op; blockedByIssueIds; descendant collector + signed set |
| Postgres live proof 0006–0037 | deferred loud | owned instance only |
| Email ingress (14, inventory `:174`) | not funded | own probe + contract (adversarial unresolved) |

## 10. Inventory addendum (append-only; history not rewritten)

The coordinator appends section 10 below verbatim to
`docs/plans/2026-12-09-phase11-inventory.md` at close-out (this
contract lane edits ONLY the contract file; the addendum text
is pinned here so the append is mechanical). Reclassification
applies per landed slice on verification, never on merge alone.

### 10. Phase 12 addendum (2026-12-09-phase12-contract)

| Slice id | Routes | Phase-12 classification |
|---|---|---|
| chat-channels-management-core | 10 of 58 | PRESENT (management subset + Slack/GitHub ingress); publications DIVERGENT-BOUNDED (422 loud); 48 ABSENT-FEASIBLE unchanged |
| access | 26 of 40 | PRESENT Tier A, DIVERGENT-BOUNDED gates (scoped authz); 14 ABSENT-FEASIBLE unchanged (Tier B/C) |
| secrets-widening | 5 surface changes | DIVERGENT-BOUNDED (PATCH split, company-gate catalog); remainder ABSENT-FEASIBLE unchanged |
| issues-long-tail | 0 of 29 | unchanged ABSENT-FEASIBLE (deferred loud this phase) |
| cases-documents-labels-handoffs (annotations) | 7 | PRESENT |
| import-apply-core (wave 2) | projects in preview/apply | DIVERGENT-BOUNDED (import-only; export deferred) |
| skills-crud-widening / skills-files | 4 writes | PRESENT subset; remainder ABSENT-FEASIBLE unchanged |
| decisions effects | assign_issue | DIVERGENT-BOUNDED (board-only authority, D12-4); 3 types deferred loud |

## 11. Acceptance gates (normative, Phase 12)

Coordinator runs gates at close-out; lanes keep tests green and
do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **850 tests enumerated, 0
   failed** (`--list` count reported alongside). Final = 850 +
   new tests − flipped assertions (flips change expectations,
   never delete coverage). Zero failures.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies fmt
   at close-out if needed).
4. Smokes IF PRESENT (coordinator runs; lanes must not break
   APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py` if present
   at close-out. Smoke edits are coordinator-owned, never
   lane-owned.
5. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound).
6. Migrations: fresh in-memory migrate applies `0001`–`0037`
   in order on SQLite; rebuild test for 0037 green; no existing
   DB touched; no `DATABASE_URL` used anywhere. (If S1 reports
   DEFER-LOUD, 0034 is not created and 0035–0037 renumber by
   amendment BEFORE lanes start — never after.)
7. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions);
   `cargo audit` no new vulnerabilities.
8. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only;
   server `lib.rs`/`main.rs` by INT only; adapters files
   untouched; upstream tree untouched.

### 11.1 Allowed test flips (exhaustive; anything else red = fail)

- Migration head pin: `store.rs` count/latest assertions
  advance 0033 → 0034 (S1, already in tree) → 0037 (final).
- S3 secrets PATCH split: `routes_secrets.rs` PATCH-rotates
  expectations (`:341-351` behavior) replaced by metadata-only
  PATCH + rotate-route assertions; `SecretRow` projection
  tests gain new columns; user-scope reveal/resolve tests
  tighten to owner-only.
- S4 annotations: projection gains `caseId/documentId/
  authorType`; `set_annotation_reaction` bool return (issue
  callers ignore); new rebuild/CHECK tests. Issue-annotation
  suites (`routes_mcp4.rs` areas) stay green otherwise.
- S5 import: `include.projects` deferred-error assertions
  replaced by `projectPlans` assertions; `projectPlans: []`
  expectation filled. Export-deferred assertions UNCHANGED.
- S6 skills: files-write 404-absent assertions
  (`routes_skills.rs:594-597`, catalog `files=[get]`
  `lib.rs:1270-1273`) replaced by write-matrix assertions;
  single-file snapshot tests replaced by inventory tests.
- S6 decisions: `deferred_effect_type` assertions for
  `assign_issue` ONLY (`routes_decisions.rs:1464-1475` area,
  incl. `:3299` area) replaced by execution assertions;
  `resolve_blocker/create_issue/cancel_issue_tree` deferred
  assertions STAY.
- S2 access: second-instance-admin expectations flip only if
  a live test asserts the 0035-dropped index (D12-1); claim
  tests stay green via count guard.
- Gap-fix amendments (recorded post-review, loud): revoke-
  current 422→functional 200 (`board_keys_lifecycle` flip);
  chat ingress assertions gain low-trust stamp checks;
  access clamp-smuggling regression tests added; secrets
  owner-only matrix added (`routes_secrets_core.rs`).
- Everything else (auth, cases core/documents/labels,
  decisions-create, portability-export, plugin-secrets,
  finance, skills-read, webhook, runner-spike, WS, heartbeat
  suites) stays green byte-identical. NEW tests required per
  slice: S1 (lane-doc matrix), S2 (invite/member/admin/board-key
  matrix + clamp + CAS + expiry), S3 (rotate/PATCH-split/
  owner-only matrix), S4 (vertical + rebuild + remap matrix),
  S5 (plans + atomic-rollback matrix), S6 (files-write +
  snapshot + assign matrix). A flip not listed here fails the
  gate even if intended — amend this contract first.

## 12. Open decisions (loud; lanes never resolve)

- D12-1 — Multi-admin parity: DROP `user_one_admin_idx` in
  0035 (pinned above; parity with upstream
  `instance_user_roles`). Keep-single-admin alternative =
  promote answers loud 409 when slot taken. Owner ratifies;
  lane implements the pin as written.
- D12-2 — Chat ingress `sourceTrust` null stamp (S1). Security
  lane / coordinator decision point; pinned null this phase.
  SUPERSEDED at gap-fix by security-review ruling (reject
  null): all bounded-core ingress stamps
  `build_low_trust_source_trust` quarantined (code + header +
  tests loud). Residual: issue description carries no
  `source_trust` column (needs issues substrate slice).
- D12-3 — Skills policy gate wiring (D7 carry-over): board-only
  pin stands for S6 writes; wiring the policy gate is a
  separate ruling.
- D12-4 — Decisions origin-intersection vs recorded board-only
  divergence for `assign_issue` (S6b). Coordinator records the
  choice BEFORE S6 starts; parity choice defers `assign_issue`.
- D12-5 — Board-key scopes shape: Rust flat list pinned;
  upstream `{channels,actions}` jsonb + child-key narrowing
  deferred loud.
- D12-6 — Postgres live proof `0006`–`0037`: still owed, owned
  instance only (BACKLOG `:32`); SQLite-only proof this phase.

## 13. Research-lane gaps carried (not hidden)

Prior results 1–5 arrived as structured pointers with
`error_kind=null-result` gaps in the handoff index; their
readable bodies (access pin, secrets/issues pin,
cases/import pin, skills/decisions pin, adversarial scan) were
all read in full for this contract and are cited per slice.
Unpinned-by-design items stay in section 9 re-entry terms:
email ingress probe, skill runtime-cache symlink handling,
UI markdown sanitization, per-provider non-Slack/GitHub chat
verification bodies. No slice above claims evidence it does
not cite.



