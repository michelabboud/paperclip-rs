# Phase 13 contract — secrets B/C, issues wave, access Tier B cheap, chat hardening + resolve_blocker

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.14` (`76113c1`, VERSION 0.1.14, 894 tests per
`BACKLOG.md:32`).

Sources for every pin below: Phase-12 contract
(`docs/plans/2026-12-09-phase12-contract.md:1`, slices S1–S6,
deferred register section 9, open decisions section 12),
Phase-11 inventory (`docs/plans/2026-12-09-phase11-inventory.md:162-166`
slice counts), `BACKLOG.md:33` (Phase 13+ line), and the two
Phase-13 verify lanes (prior results 1–2, read in full for this
contract: secrets verify PIN-A1…C3; issues/access/chat/decisions
verify PIN A1…D). This contract re-verified the load-bearing
citations against the current trees (section 1); pins carried
from the verify lanes without re-opening are attributed to them
in place and stay impl-time re-verification duties where noted.

Hard rules (owner, all lanes, no exceptions): workspace
`/home/michel/projects/paperclip-rs`; upstream TS read-only at
`/home/michel/projects/paperclip` (never edit it); never run
destructive commands (no rm/truncate/purge/git reset/clean/stash/
history rewrite); NO `git add`/commit/tag/push (coordinator owns
registrar); `CARGO_HOME=/tmp/pl-cargo-home` always; zero new
dependencies; tests are oneshot + in-memory/temp SQLite the test
itself creates only; never bind ports (`127.0.0.1:0` if
unavoidable), never touch `DATABASE_URL`, ports 3100/10000, or any
existing DB; fake fixtures only, no real provider/vendor/cloud
calls. Deferred work must answer loud 422/404 (or existing
deferred rows), never fake success (section 9).

## 1. Baseline verification (this contract, current tree)

- Committed HEAD is `76113c1` (`checkpoint/0.1.14`); VERSION is
  `0.1.14`; committed migrations end at
  `0037_case_annotations.sql` (verified by listing
  `crates/paperclip-db/migrations/`). Next free number is **0038**.
  The fresh-migrate pin lives at
  `crates/paperclip-db/tests/store.rs:963-979` (count 37, latest
  `0037_case_annotations`); L-DB advances it (section 11.1).
- Secrets substrate re-verified: routes are list/create/resolve/
  catalog/get/patch/rotate/usage only
  (`crates/paperclip-server/src/routes_secrets.rs:40-57`);
  `board_user_id` falls back to `local-board`
  (`routes_secrets.rs:71-76`); company-board gate
  `require_company_board` (`routes_secrets.rs:78-81`); metadata
  already emits `ownerUserId`/`userSecretDefinitionId`
  (`routes_secrets.rs:104-128`); `store_validation` maps
  `InvalidData` → 422 (`routes_secrets.rs:165-172`,
  `error.rs:49,67` validation→422, `error.rs:74-83`
  `Conflict`→409 / `NotFound`→404). Provider trait is
  local-only: `UnsupportedProvider`
  (`crates/paperclip-server/src/services/secrets.rs:51-52`),
  `provider_from_config` rejects non-local env
  (`services/secrets.rs:155-163`), `global_provider`
  (`services/secrets.rs:176-181`). Migration 0036 already added
  `provider_config_id`/`owner_user_id`/
  `user_secret_definition_id` columns as plain TEXT with no FK
  (`crates/paperclip-db/migrations/0036_secrets_widening.sql:6-10,28-31`).
  No provider-config/definition/me routes exist yet.
- Issues substrate re-verified: `routes()` has no diagnostics,
  recent-comments, read/inbox-archive, issue-activity/runs/
  context-usage routes (`routes_issues.rs:27-115`); only company
  activity `GET|POST /api/companies/{cid}/activity`
  (`routes_issues.rs:110-113`). Loaders: `load_issue` /
  `load_issue_by_ref` (`routes_issues.rs:164-188`, anon 401,
  cross-company via `require_company`), `board_user_id`
  local-board fallback (`routes_issues.rs:156-161`).
  `list_comments` is unbounded ascending with no human-only
  filter (`crates/paperclip-db/src/lib.rs:1964-1992`);
  `activity_value` drops `details` (`lib.rs:3521-3539`);
  `IssueUpdate` has no blockedBy field (`lib.rs:4250-4256`);
  no conversation columns exist in domain or migrations
  (verify-lane grep, re-confirmed: only chat-conversation tables
  in `0034_chat_channels.sql:71-121`).
- MCP4 interactions re-verified: routes are create/list +
  accept/reject/respond/withdraw/dismiss/skip/cancel, no
  verdicts route (`routes_mcp4.rs:108-140`, header `routes_mcp4.rs:32-33`
  area); `evaluate_resolver_audience` (`routes_mcp4.rs:3884`),
  `load_interaction_for_resolve` (`routes_mcp4.rs:4006`),
  `claim_resolution` terminal-once over
  `0011_issue_thread_interactions.sql` (`lib.rs:6841-6852` store
  op). The terminal-only claim must NOT be reused for partial
  verdicts (T3 pin).
- Access substrate re-verified: Tier-A routes
  (`routes_access.rs:100-167`) include board keys and
  `POST /api/cli-auth/revoke-current`; header records cli-auth
  ×5+me and invite logo/onboarding/skills/test-resolution absent
  404 (`routes_access.rs:65-67`). `get_invite_by_token` rejects
  accepted tokens (`routes_access.rs:1424-1429`) and resolves
  company name via `get_company` (`routes_access.rs:1430-1442`) —
  onboarding needs a forked lookup WITHOUT the accepted check
  (T4 pin). `create_board_key` mints token+hash then
  `store.create_board_key` (`routes_access.rs:3177-3188` area);
  `Config` carries host/deployment fields
  (`crates/paperclip-server/src/config.rs:77-96`); auth
  exemptions are shape-exact single-segment GET for invites
  (`crates/paperclip-server/src/lib.rs:322-326`) — the
  `onboarding` suffix is NOT covered today (INT duty, T4).
  `Actor::Board` carries `user_id/source/company_scope/
  instance_admin/memberships/read_only` but no membership role
  (`crates/paperclip-server/src/auth.rs:83-101`); store
  `find_membership` returns `membership_role`+status
  (`lib.rs:5526-5553` area) — the T2 definitions gate needs that
  lookup (T2 pin).
- Chat substrate re-verified: `endpoint_json` emits
  `providerAccountId`/`botExternalId`
  (`crates/paperclip-server/src/routes_chat.rs:265-266`); create
  allowlist (`routes_chat.rs:329-339`) and patch allowlist
  (`routes_chat.rs:506-519`) exclude both (unknown-key → 422);
  mention gate filters only when `bot_external_id` is `Some`,
  else admits (`routes_chat.rs:1458-1471`); paused fence returns
  before signature checks (`routes_chat.rs:1786-1788`, handlers
  at `:1346`/`:1496`); limiter is a static map that resets
  windows but never evicts keys (`routes_chat.rs:929-956`,
  called pre-dispatch keyed `publicId:peer` at `:1713-1722`).
- Decisions substrate re-verified: `resolve_blocker` create
  validation exists (`routes_decisions.rs:536-557`, 1..100 ids);
  executor arms: comment/status/assign via
  `execute_decision_assign_effect` (`routes_decisions.rs:1493`),
  everything else → `record_deferred_decision_effect`
  (`routes_decisions.rs:1521-1532`) — `resolve_blocker` lands
  there today. Store assign op `lib.rs:10935`, deferred recorder
  `lib.rs:11114`.
- Upstream spot-re-verified in this lane (bodies opened):
  registry imports the REAL aws provider
  (`server/src/secrets/provider-registry.ts:2,11-16`); aws
  descriptor `configured=canLoadAwsSecretsManagerConfig()`
  (`aws-secrets-manager-provider.ts:262-276`); local descriptor
  `configured:true`
  (`local-encrypted-provider.ts:300-309`); gcp/vault are stubs
  `configured:false` (`external-stub-providers.ts:38-47`, stub
  aws export unused by registry); chat create/update schemas
  exclude bot/provider-account fields and are strict
  (`packages/shared/src/validators/chat-channels.ts:82-110`);
  paused fence is deliberate pre-verification 200
  (`server/src/services/chat-channels.ts:3011-3017` + verified
  bodies at `:3018-3025`); Slack mention gate uses SDK
  mention (`services/chat-channels/slack/messages.ts:107-120`);
  `resolve_blocker` executor reads current blockers then writes
  current−remove, result `{removedBlockedByIssueIds}` verbatim
  (`server/src/services/decisions.ts:537-549`); definitions
  gate `assertSecretDefinitionAdmin` incl. local-implicit/
  instance-admin/membership-role branches
  (`server/src/routes/secrets.ts:70-81` area),
  `currentUserId` 401 when no user (`secrets.ts:88-92` area);
  activity routes incl. heartbeat-runs 200-`[]` oracle closure
  (`server/src/routes/activity.ts:367-433`); cli-auth create/
  poll/approve bodies (`server/src/routes/access.ts:2748-2880`);
  onboarding routes check revoked/expired only, NOT accepted
  (`access.ts:3634-3674`); verdicts schema
  (`packages/shared/src/validators/issue.ts:2464-2489`).

### 1.1 Loud adjustments to the slice-map shorthand (verify-forced)

The coordinator slice map is adopted except where verify
evidence forces a change. Each adjustment is recorded here and
at its slice; lanes implement the ADJUSTED pin, never the
shorthand, and never silently revert it.

- **ADJ-1 (migration split/renumber).** Verify lane 1 proposed
  one migration `0038` carrying BOTH provider configs and user
  definitions; verify lane 2 proposed `0038` presence + `0039`
  cli-auth. The coordinator ledger instead pins four migrations
  (0038 providers, 0039 definitions, 0040 presence, 0041
  cli-auth). Adopted: table SHAPES from the verify lanes are
  unchanged; only numbering and the T1/T2 split move. Consequence:
  0038's `delete_provider_config` nulls
  `company_secrets.provider_config_id` only (definitions table
  does not exist yet); T2/0039 must extend that same store op
  (still L-DB, sequential) to also null
  `user_secret_definitions.provider_config_id`. Plain-TEXT refs,
  no FK, per 0036 precedent.
- **ADJ-2 (T3 "resolve" deferred).** Resolve-from-comment is
  NOT implemented this phase; it stays absent 404 (section 9).
  Verify lane 2 PIN A5b: its security core needs active-run
  binding + conversation generation/boundary substrate that Rust
  lacks (`relayed_human_user_id` always `None`,
  `auth.rs:111-115`; no conversation columns). A partial port
  would forge relayed consent. Only verdicts (A5a) ship in T3.
- **ADJ-3 (T5 "settable bot ids" → fail-closed gate).** Bot
  identity fields are NOT added to create/patch allowlists.
  Upstream schemas exclude them as server-written identity
  (`validators/chat-channels.ts:82-110`, re-verified), and Rust
  allowlists already match (`routes_chat.rs:329-339,506-519`).
  The defect is the fail-open gate when `bot_external_id` is
  `None` — which is always in Rust today (no writer). T5 pins
  fail-closed filtering instead; a verified-identity writer
  (Slack `auth.test`/registration) is deferred loud (section 9,
  D13-5). If the coordinator wants client-settable ids, that is
  a contract amendment BEFORE Lane C starts, never a lane choice.
- **ADJ-4 (T5 "paused oracle fix" → parity kept).** The paused
  pre-verification 200 is intentional upstream behaviour (durable
  fence against provider retry storms, re-verified at
  `services/chat-channels.ts:3011-3017`); Rust already matches
  (`routes_chat.rs:1786-1788`). Normative pin: KEEP parity
  (wontfix), tested as such. The verify-first hardening variant
  (paused+valid→200 ignored, paused+invalid→401) is recorded as
  open decision D13-6; it lands only on an explicit coordinator
  override recorded as an amendment, with its own test flip
  (section 11.1).
- **ADJ-5 (AWS "configured=false" premise corrected).** The
  Phase-12 shorthand "aws configured=false" is upstream-wrong:
  real AWS is conditional on env
  (`provider-registry.ts:11-16`,
  `aws-secrets-manager-provider.ts:262-276`). The Rust descriptor
  still pins `configured:false` — honest-for-Rust (no SDK, no
  env loading), recorded divergence in T1. All AWS
  discovery/remote-import stays deferred loud 422 (zero-new-deps
  rule bars the SDK-equivalent); un-deferring needs D13-1.

## 2. Slice map (one bounded slice per lane; DB lane first)

| Slice | Lane | Inventory slice id | Disposition |
|---|---|---|---|
| T1 | S (secrets B) | `secrets-widening` (34) providers subset | GO providers+configs (0038); discovery/remote-import registered 422 |
| T2 | S (secrets C) | `secrets-widening` definitions+me subset | GO definitions+me/user-secrets (0039) |
| T3 | I (issues) | `issues-long-tail` (29) waves A+B+C | GO diagnostics/activity/recent (no tables) + presence (0040) + verdicts; resolve-from-comment DEFERRED loud (ADJ-2) |
| T4 | A (access) | `access` (40) Tier B cheap subset | GO onboarding builders + cli-auth challenges + `/cli-auth/me` (0041) |
| T5 | C (chat+decisions) | `chat-channels-management-core` (58) hardening + decisions effects | GO fail-closed mention gate (ADJ-3) + paused parity pin (ADJ-4) + limiter eviction + `resolve_blocker`; NO migration |

Execution order is binding: **L-DB implements ALL store ops and
migrations 0038–0041 FIRST, alone** (section 4), and only then do
server lanes S/I/A/C start, each against landed signatures. A
server lane whose store ops have not landed reports
BLOCKED-BY-LDB, never invents a local stub store (Phase-11/12
rule). Merge order at INT: L-DB → S (T1+T2) → I (T3) → A (T4) →
C (T5) → INT catalog. T5 depends on no migration and may run in
parallel with S/I/A after L-DB; T2 server work depends on T1's
store ops only through the shared secrets files (same Lane S,
sequenced inside the lane).

## 3. Migration ledger (pinned once; lanes never renumber)

Applied in order on fresh in-memory SQLite; registration in
`crates/paperclip-db/src/lib.rs` by L-DB only. Postgres live
proof for `0006`–`0041` stays DEFERRED loud (owned instance only;
`BACKLOG.md:33`, D13-7).

| # | File | Slice | Content |
|---|---|---|---|
| 0038 | `0038_secrets_provider_configs.sql` | T1 | `company_secret_provider_configs` + partial-unique default per (company, provider) + indexes; partial-unique user-secret owner backstop on `company_secrets` |
| 0039 | `0039_user_secret_definitions.sql` | T2 | `user_secret_definitions` + partial-unique (company, key) where `deleted_at IS NULL` + indexes |
| 0040 | `0040_issue_presence.sql` | T3 | `issue_read_states` + `issue_inbox_archives` (TEXT-adapted upstream shapes) |
| 0041 | `0041_cli_auth_challenges.sql` | T4 | `cli_auth_challenges` (TEXT-adapted upstream shape) |

No gaps: every number ships a file + registration row, or the
coordinator renumbers by amendment BEFORE lanes start (never
after L-DB lands). T3 diagnostics/activity/recent/verdicts and
all of T5 create NO migration. House style: TEXT ids/timestamps,
`*_json` TEXT payloads, plain-TEXT references with no FK where
the bounded core cannot honour the upstream FK (0036 precedent,
`0036_secrets_widening.sql:6-10`) — recorded per table below,
never silently dropped.

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only** (ALL store
  ops for T1–T5, migration registration 0038–0041, row structs,
  `store.rs` head pin in `crates/paperclip-db/tests/store.rs`,
  NEW `crates/paperclip-db/tests/phase13_store.rs`). No server
  lane edits it. L-DB runs FIRST and alone (section 2).
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only** (`ROUTE_CATALOG` rows for every new route,
  `is_auth_exempt` entries for T4 public shapes). Adapters
  untouched. Lanes deliver handlers in their own files and stop;
  INT merges/catalogs. Routes are already merged
  (`lib.rs:149-173` merges issues/secrets/mcp4/decisions/chat/
  access), so no new `pub mod` is expected; any needed merge
  edit is INT's.
- Lane S: `src/routes_secrets.rs` + `src/services/secrets.rs`
  only; NEW tests `tests/routes_secrets_b.rs` (T1) and
  `tests/routes_secrets_c.rs` (T2). Existing
  `tests/routes_secrets_core.rs` / `tests/secrets_routes.rs`
  stay green except flips in section 11.1.
- Lane I: `src/routes_issues.rs` + `src/routes_mcp4.rs` only;
  NEW tests `tests/routes_phase13_issues.rs`. Existing
  `tests/routes_issues.rs` stays green except section 11.1.
- Lane A: `src/routes_access.rs` only; NEW tests
  `tests/routes_access_tierb.rs`. Existing
  `tests/routes_access.rs` stays green except section 11.1.
- Lane C: `src/routes_chat.rs` + `src/routes_decisions.rs` only;
  NEW tests `tests/routes_chat_hardening.rs` and
  `tests/routes_decisions_resolve_blocker.rs`. Existing
  `tests/routes_chat.rs` stays green except section 11.1 flips.
- Upstream tree: read-only for every lane (no `cp` writes, no
  server/DB runs). Lanes do NOT commit/`git add` (coordinator
  commits); every lane runs with `CARGO_HOME=/tmp/pl-cargo-home`.

## T1. SECRETS-B — providers + configs (migration 0038, Lane S)

Slice `secrets-widening` providers subset. Pin source: verify
lane 1 PIN-A1…A6 + C1/C2 (T1 parts), spot-re-verified in
section 1. Gate for every T1 route: board + company
(`require_company_board`, `routes_secrets.rs:78-81`); agents 403,
anon 401 via middleware. Rust paths are company-prefixed
(SECRETS-A precedent, `routes_secrets.rs:48-56`) even where
upstream single-id routes are unprefixed — recorded divergence,
upstream-verified shapes otherwise.

GO routes (12; axum `{param}` form):

| # | Method + path | Upstream body | Disposition |
|---|---|---|---|
| 1 | `GET /api/companies/{cid}/secret-providers` | `routes/secrets.ts:367-373` | descriptors (pin below) |
| 2 | `GET /api/companies/{cid}/secret-providers/health` | `routes/secrets.ts:374-380` | `{providers:[…]}` (pin below) |
| 3 | `GET /api/companies/{cid}/secret-provider-configs` | `routes/secrets.ts:382-387` | list |
| 4 | `POST /api/companies/{cid}/secret-provider-configs` | `routes/secrets.ts:424-457` (201) | create |
| 5 | `GET /api/companies/{cid}/secret-provider-configs/{id}` | `routes/secrets.ts:459-465` area | get, cross-company 404 |
| 6 | `PATCH /api/companies/{cid}/secret-provider-configs/{id}` | `routes/secrets.ts:466-500` area | update |
| 7 | `DELETE /api/companies/{cid}/secret-provider-configs/{id}` | `routes/secrets.ts:501-529` area | delete + null refs (pin) |
| 8 | `POST /api/companies/{cid}/secret-provider-configs/{id}/default` | `routes/secrets.ts:530-558` area | set default |
| 9 | `POST /api/companies/{cid}/secret-provider-configs/{id}/health` | `routes/secrets.ts:559-586` area | per-config health + persist |
| 10 | `POST /api/companies/{cid}/secret-provider-configs/discovery/preview` | `routes/secrets.ts:389-422` | REGISTERED 422 loud (pin) |
| 11 | `POST /api/companies/{cid}/secrets/remote-import/preview` | `routes/secrets.ts:934-968` area | REGISTERED 422 loud (pin) |
| 12 | `POST /api/companies/{cid}/secrets/remote-import` | `routes/secrets.ts:970-1003` area | REGISTERED 422 loud (pin) |

Route-order pin: literal `discovery/preview` and
`remote-import` segments must not be captured by `{id}` routes
(register them before/around accordingly); a `discovery` id
lookup must never answer. Cross-company/missing config on
single-id routes → 404 `Provider vault not found` parity
(verify PIN-A1; upstream `getAccessibleResource` body not
re-opened — company-prefixed Rust paths make the semantics
store-scoped, impl-time verify only).

Descriptors (exact; shape
`packages/shared/src/types/secrets.ts:126-134`, constants
`packages/shared/src/constants.ts:887-893`): `local_encrypted`
{label `Local encrypted (default)`, requiresExternalRef false,
supportsManagedValues true, supportsExternalReferences false,
configured true} (upstream
`local-encrypted-provider.ts:300-309`); `aws_secrets_manager`
{label `AWS Secrets Manager`, requiresExternalRef false,
supportsManagedValues true, supportsExternalReferences true,
configured **false**} (ADJ-5: honest-for-Rust divergence from
upstream conditional `aws-secrets-manager-provider.ts:262-276`);
`gcp_secret_manager` / `vault` {requiresExternalRef true,
supportsManagedValues false, supportsExternalReferences true,
configured false} (stub parity,
`external-stub-providers.ts:38-47`).

Global health `GET …/health` → `{providers:[{provider,status,
message,warnings?,details?}]}` (upstream
`routes/secrets.ts:374-380`, registry `provider-registry.ts:32-34`).
Rust pin: local `ok` when `global_provider()` loads
(`services/secrets.rs:176-181`) else `error`; aws `warn`
"not configured … runtime resolution will fail" (stub text
`external-stub-providers.ts:66-75` mirror); gcp/vault `warn`
stub text. Health NEVER answers 500 for a provider row.

Per-config health + CRUD rules (verify PIN-A4; upstream
`services/secrets.ts:121-124,856-858,996-1009,1354-1412,
3834-3863,3881-3906,3940-3975,3977-4007`): `COMING_SOON =
{gcp_secret_manager, vault}`; static `disabled`→disabled,
coming-soon→`coming_soon`/`runtime_locked`; else module health
mapped ok→`ready` (config warning→`warning`), error→`error`,
else `warning`; persist HealthStatus/CheckedAt/Message/Details.
Create with `isDefault` on coming-soon/disabled → 422;
per-(company,provider) default exclusivity in one tx. Update
unlocking gcp/vault out of coming_soon/disabled → 422;
disabled/coming_soon clears `isDefault`. Delete hard-deletes
the row and NULLs `company_secrets.provider_config_id` in the
same tx (upstream FK set-null `company_secrets.ts:28`; T2
extends the nulling to definitions, ADJ-1). Config payloads:
strict per-provider validation + sensitive-key deny
(`packages/shared/src/validators/secret.ts:278-363`, aws region
regex `:298`, vault origin-only `:313-337`); selectable check
(same company+provider, not coming_soon/disabled,
`services/secrets.ts:996-1009`) is reused by T2.

Discovery preview (pin): route EXISTS with board+company gate;
validate payload (provider enum, sensitive keys, per-provider
shape, `validators/secret.ts:434-454`) → 422 on shape errors;
then ALL providers including aws → 422 loud (`{provider}
provider does not support provider vault discovery`, aws
suffix `-deferred: no AWS SDK runtime`). No fake candidates,
no network, no activity log on 422 (upstream logs success only,
`routes/secrets.ts:405-418`).

Remote-import (pin, both routes): board+company gate; validate
schemas (`validators/secret.ts:425-473`); config missing/
cross-company → 404 first (`services/secrets.ts:3091-3097`);
coming_soon/disabled → 422 (`assertSelectable`,
`services/secrets.ts:996-1009`); then 422 loud deferred for
every provider. Zero rows created. (Upstream requires
`listRemoteSecrets`/`linkExternalSecret`,
`services/secrets.ts:4552-4554,4653-4655,4686-4696`; only real
AWS implements them upstream — Rust has neither.)

Migration 0038 shapes: `company_secret_provider_configs`
mirror `packages/db/src/schema/company_secret_provider_configs.ts:6-32`
TEXT-adapted: `(id TEXT PK, company_id TEXT NOT NULL, provider
TEXT NOT NULL, display_name TEXT NOT NULL, status TEXT NOT NULL
DEFAULT 'ready', is_default INTEGER NOT NULL DEFAULT 0, config
TEXT NOT NULL DEFAULT '{}', health_status TEXT,
health_checked_at TEXT, health_message TEXT, health_details
TEXT, disabled_at TEXT, created_by_agent_id TEXT,
created_by_user_id TEXT, created_at TEXT NOT NULL, updated_at
TEXT NOT NULL)`; partial `UNIQUE (company_id, provider) WHERE
is_default=1`; indexes `(company_id)`, `(company_id,provider)`.
Plus partial unique backstop `company_secrets_user_definition_
owner_uq ON company_secrets(company_id,
user_secret_definition_id, owner_user_id) WHERE scope='user'
AND deleted_at IS NULL AND user_secret_definition_id IS NOT
NULL` (upstream `company_secrets.ts:64-66`). No changes to
`company_secrets` columns.

Store ops (L-DB FIRST, exact names/signatures; cf.
`create_secret_wide` `lib.rs:6186`, `rotate_secret`
`lib.rs:6313`):

- `list_provider_configs(company_id) -> Vec<ProviderConfigRow>`
- `get_provider_config(id) -> Option<ProviderConfigRow>`
- `create_provider_config(NewProviderConfig) -> ProviderConfigRow`
  (tx clears same company+provider default)
- `update_provider_config(id, patch: &Value) -> Option<ProviderConfigRow>`
- `delete_provider_config(id) -> Option<ProviderConfigRow>`
  (tx; nulls `company_secrets.provider_config_id`; T2 extends
  to definitions in the same op)
- `set_default_provider_config(id) -> Option<ProviderConfigRow>`
- `update_provider_config_health(id, status, message,
  details_json, checked_at) -> ()`

Row structs mirror `SecretRow`/`NewSecret` (`lib.rs:4551-4602`
area). `StoreError::Conflict` exists (`lib.rs:177` area);
`ApiError::from` maps Conflict→409/NotFound→404
(`error.rs:74-83`); `InvalidData`→422 goes through the existing
`store_validation` helper (`routes_secrets.rs:165-172`) — Lane S
must reuse it, never surface InvalidData as 500.

Tests (oneshot + temp SQLite, fake fixtures, no network/ports):
descriptor exact 4 rows; global health shapes (local ok,
aws/gcp/vault warn, configured flags); CRUD happy path +
default exclusivity per provider; coming-soon lock
(create-with-ready 422, update-unlock 422); isDefault+disabled
422; sensitive config key 422 (e.g. `accessKeyId`); aws bad
region 422; vault path-URL 422; cross-company
get/patch/delete/default/health 404; agent 403 on every T1
route; per-config health persisted for disabled/coming_soon/
local-ready/aws-warning; discovery preview 422 for all 4
providers on valid payload + 422 on invalid payload, zero
rows; remote-import preview+import 422 for all providers with
zero rows, missing config 404. Full matrix in verify PIN-C3.

## T2. SECRETS-C — definitions + me/user-secrets (migration 0039, Lane S)

Slice `secrets-widening` definitions/me subset. Pin source:
verify lane 1 PIN-B1…B6 + C1 (T2 parts). Depends on T1 store ops
(selectable check, provider configs) — same Lane S, sequenced.

GO routes (10):

| # | Method + path | Upstream body | Gate |
|---|---|---|---|
| 1 | `GET /api/companies/{cid}/user-secret-definitions` | `routes/secrets.ts:608-613` | definition-admin |
| 2 | `POST /api/companies/{cid}/user-secret-definitions` (201) | `routes/secrets.ts:615-652` area | definition-admin |
| 3 | `PATCH /api/companies/{cid}/user-secret-definitions/{definitionId}` | `routes/secrets.ts:653-696` area | definition-admin |
| 4 | `DELETE /api/companies/{cid}/user-secret-definitions/{definitionId}` (`{ok:true}`) | `routes/secrets.ts:697-725` area | definition-admin |
| 5 | `GET /api/companies/{cid}/user-secret-definitions/{definitionId}/coverage` | `routes/secrets.ts:726-732` area | definition-admin |
| 6 | `GET /api/companies/{cid}/me/user-secrets` | `routes/secrets.ts:733-740` | board+company+owner |
| 7 | `POST /api/companies/{cid}/me/user-secrets` (201) | `routes/secrets.ts:741-780` area | board+company+owner |
| 8 | `PATCH /api/companies/{cid}/me/user-secrets/{secretId}` | `routes/secrets.ts:781-825` area | owner only, else 404 |
| 9 | `POST /api/companies/{cid}/me/user-secrets/{secretId}/rotate` | `routes/secrets.ts:826-864` area | owner only, else 404 |
| 10 | `DELETE /api/companies/{cid}/me/user-secrets/{secretId}` (`{ok:true}`) | `routes/secrets.ts:865-891` area | owner only, else 404 |

Definitions gate (pin, verify PIN-B1): upstream
`assertSecretDefinitionAdmin` (`routes/secrets.ts:70-81`,
re-verified) = board + company access + (local-implicit |
instance-admin | active membership role owner|admin), else 403
`Company admin access required`. Rust `Actor` carries no role
(`auth.rs:83-101`), so the gate is: `require_company_board` +
(`instance_admin==true` OR `source==LocalImplicit` OR store
membership `(cid,'user',actor_user_id)` status `active` with
`membership_role in {owner,admin}` via
`find_membership` (`lib.rs:5545` area)). LocalImplicit carries a
nil user id (`auth.rs:84-86`) — impl MUST pass it before the
store lookup, never 403 the implicit board on a lookup miss.
Agents 403 on all definition routes.

Migration 0039 shape: `user_secret_definitions` mirror
`packages/db/src/schema/user_secret_definitions.ts:7-36`
(re-verified) TEXT-adapted: `(id TEXT PK, company_id TEXT NOT
NULL, key TEXT NOT NULL, name TEXT NOT NULL, description TEXT,
status TEXT NOT NULL DEFAULT 'active', provider TEXT NOT NULL
DEFAULT 'local_encrypted', managed_mode TEXT NOT NULL DEFAULT
'paperclip_managed', provider_config_id TEXT, provider_metadata
TEXT, usage_guidance TEXT, created_by_agent_id TEXT,
created_by_user_id TEXT, updated_by_agent_id TEXT,
updated_by_user_id TEXT, deleted_at TEXT, created_at TEXT NOT
NULL, updated_at TEXT NOT NULL)`; partial `UNIQUE
user_secret_definitions_company_key_uq ON (company_id, key)
WHERE deleted_at IS NULL`; indexes `(company_id,status)`,
`(company_id,provider)`, `(provider_config_id)`. Plain-TEXT
refs, no FK (0036 precedent). T2 also extends
`delete_provider_config` (T1) to null
`user_secret_definitions.provider_config_id` in the same tx
(ADJ-1) — L-DB lands this extension before Lane S T2 handlers.

Definition CRUD semantics (verify PIN-B3; upstream
`services/secrets.ts:4082-4128,4145-4154,3665-3700`): create —
duplicate non-deleted key → 409 Conflict; provider-config must
be same-company/same-provider/selectable (T1 check) else 422;
trim key/name. Update schema has NO key/provider/managedMode
(`validators/secret.ts:208-215`) → Rust rejects those fields
422 unknown-field; `status=deleted` delegates to soft-delete.
Remove — resolve (404 deleted/missing
`services/secrets.ts:1101-1119`), cascade-remove every user
value of the definition (values+versions), soft-delete with
`key='{key}__deleted__{id}'`, status deleted, `deleted_at=now`;
store tx does cascade+rename atomically. Accepted divergence:
upstream `withoutConnectionSignIn` guard
(`services/secrets.ts:3655-3663`) has no Rust consumer this
phase (verify-lane scope assertion; recorded, not hidden).

Coverage (exact, verify PIN-B4; `services/secrets.ts:4198-4232`,
shape `types/secrets.ts:119-124`): resolve definition first
(404 if deleted/missing); members = active user membership
principal ids; values = scope user + this definition + status
≠ deleted; `configuredCount` = active values owned by members;
`inactiveCount` = non-active values owned by members;
`missingCount = max(0, members − configured − inactive)` →
`{definitionId, configuredCount, inactiveCount, missingCount}`.

Me/user-secrets (verify PIN-B5; upstream
`services/secrets.ts:3099-3145,4234-4348`): owner identity =
`board_user_id` (`routes_secrets.rs:71-76`; local-implicit
`local-board` consistent with SECRETS-A stamping
`routes_secrets.rs:386` area) — FLAGGED divergence from upstream
`currentUserId` 401 (`routes/secrets.ts:88-92`): impl MUST 401
when Board `user_id==nil && source!=LocalImplicit` (identity-less
non-local board keys), so the fallback never clones an upstream
401-forbidden principal. List: definitions status≠deleted desc
joined with own values → `[{definition, secret|null}]`
(`services/secrets.ts:4234-4254`). Create: `definitionId|
definitionKey` required (`validators/secret.ts:226-233`),
`value|externalRef` required (`:234-240`), definition active
else 422, existing own value → 409, managed+externalRef → 422,
managed-without-value → 422, external-without-ref → 422;
stored key `user.{def.key}.{uuid}`, name `{def.name}
({owner})` (`services/secrets.ts:3144-3145`). PATCH: value-ish
fields → rotate path, `status=deleted` → remove, else
status-only (`services/secrets.ts:4298-4342`). Rotate:
owner-scoped resolve+rotate (`:4277-4296`); impl-time verify of
`rotateUserSecretValueSchema` refine (verify unresolved —
validators `:255-260` only opened there). Delete: owner-scoped
remove → `{ok:true}` (`:4344-4348`).

Provider restriction (BINDING pin): values may be created/
rotated ONLY when the definition is `local_encrypted` +
`paperclip_managed` with (no providerConfigId OR a local config
status ready|warning). AWS managed/external and gcp/vault in
any mode → 422 loud deferred (upstream stub throws 422 for
managed, `external-stub-providers.ts:51-56`; real AWS works
upstream but the Rust store refuses non-local —
`create_secret_wide` `lib.rs:6188-6193` area, routes reject
`routes_secrets.rs:357-363,505-511` areas). Definition ROWS for
other providers ARE allowed as metadata drafts. Cross-owner/
cross-company/missing → 404 everywhere (no existence oracle;
precedent `routes_secrets.rs:142-147`). Reuse the `SecretRow`
metadata shape (`routes_secrets.rs:104-128`). Declarations
mediation (runtime `user_secret_ref` resolution,
`services/secrets.ts:5853-5949`) is DEFERRED loud: no
declarations table/routes in 0039; user-scope values stay
unresolvable by runtime (agents already 404 user-scope,
`routes_secrets.rs:686-690` area) — fail-closed is the loud
answer, never fake mediation.

Store ops (L-DB FIRST; verify PIN-C1):

- `create_user_secret_definition(NewDefinition) -> Row`
  (Conflict on partial-unique dup)
- `get_user_secret_definition(cid, id) -> Option<Row>`
- `get_user_secret_definition_by_key(cid, key) -> Option<Row>`
  (status≠deleted)
- `list_user_secret_definitions(cid) -> Vec<Row>`
  (status≠deleted, desc)
- `update_user_secret_definition(cid, id, patch: &Value) -> Option<Row>`
- `soft_delete_user_secret_definition(cid, id, actor) -> Option<Row>`
  (tx: cascade-delete values+versions, rename-key soft-delete)
- `get_user_secret_value(cid, owner, definition_id) -> Option<SecretRow>`
- `list_user_secret_values(cid, owner) -> Vec<SecretRow>`
- `list_active_user_member_ids(cid) -> Vec<String>` (coverage)

Note: existing `create_secret_wide` permits user-scope with
definition id `None` (`lib.rs:6206-6222` area) — keep permissive
for the SECRETS-A direct path; the me-path always sets it.
Recorded divergence (0038 header + here).

Tests (new file `routes_secrets_c.rs`): definitions create
dup-key 409; gate matrix (admin pass, plain member 403, agent
403, instance-admin pass, local-implicit pass, other-company
403); mismatched/cross-company providerConfig 422; patch
key/provider 422; patch `status=deleted` soft-deletes + deletes
values + renames key (list excludes, get 404); delete cascades
values; coverage counts incl. non-member value excluded,
inactive counted, missing math, deleted-definition 404; me list
join null/non-null; create byKey + byId; dup 409; inactive-def
422; non-local-def 422; managed+externalRef 422;
identity-less board key 401; cross-owner PATCH/rotate/DELETE
404 and other-owner value invisible in list/dup scope; rotate
bumps version + old superseded; PATCH status-only; DELETE
`{ok:true}`; store-level partial-unique race → Conflict
(`phase13_store.rs`).

## T3. ISSUES wave A+B+C (migration 0040, Lane I)

Slice `issues-long-tail` (29). Pin source: verify lane 2 PIN
A1…A5 + lane-2-notes PINs A1–A5b (renumbered: presence is 0040
here, ADJ-1). GO = 13 routes. Gates use the existing loaders
(`load_issue_by_ref` `routes_issues.rs:173-188` for Lane-I
read routes; mcp4 `load_interaction_for_resolve` for verdicts);
anon 401, cross-company 404, never a 403 existence oracle.

Wave A — diagnostics/activity/recent (NO migration, 8 routes):

| # | Method + path | Upstream body | Pin |
|---|---|---|---|
| A1 | `GET /api/issues/{ref}/diagnostics/blockers` | `routes/issues.ts:10138` | caps 100; readiness null iff truncated |
| A2 | `GET /api/issues/{ref}/diagnostics/wakes` | `routes/issues.ts:10178` | 14d window; internal ids suppressed for agents |
| A3 | `GET /api/issues/{ref}/diagnostics/subtree` | `routes/issues.ts:10232` | depth 8 / nodes 100 caps |
| A4 | `GET /api/issues/{ref}/activity` | `routes/activity.ts:367-382` | `view=recent|comment-inputs` |
| A5 | `GET /api/issues/{ref}/runs` | `routes/activity.ts:384-402` | `runIds` 1..100, recent 2 |
| A6 | `GET /api/issues/{ref}/context-usage` | `routes/activity.ts:404-412` | + compaction availability (impl-time shape copy) |
| A7 | `GET /api/heartbeat-runs/{runId}/issues` | `routes/activity.ts:414-433` | ANY miss/deny → 200 `[]` |
| A8 | `GET /api/issues/{ref}/recent-comments` | `routes/issues.ts:18430-18434` | non-conversation branch only |

A1–A3 semantics (verify PIN A1): service caps 100/50/50 + 14d
wakes, subtree 8/100/20/5/5 (`services/issues.ts:324-332`);
blockers = relations type `blocks`, order title,id, limit+1
truncation (`services/issues.ts:9182-9239`); wakes merge
`agent_wakeup_requests` since lookback + activity
(`services/issues.ts:9241-9348`, helpers `:398-414`); subtree =
recursive expansion (`services/issues.ts:9350-9480`+). Builders
port `routes/issues.ts:1346-1427,1780-1864,1959-2068` shapes
verbatim (readiness null unless complete visible set; omitted
count null when truncated). Recorded divergences: identity
filter (same-company rows only, omitted=0) instead of upstream
`decideIssueAccess`; dependency readiness ported MINUS the
workspace-finalize barrier (`pendingFinalize` always `[]` — no
`workspace_operations` substrate); `includeInternalIds` = Board
&& (instance-admin || LocalImplicit || unscoped BoardKey) per
`auth.rs:83-101`, agents false. Store: iterative BFS bounded
(depth 8/nodes 100) or SQLite `WITH RECURSIVE` — L-DB picks one
and pins it in `phase13_store.rs`; query shapes must be
company-bound in SQL.

A4–A7 semantics (verify PIN A2): query validation per
`activity.ts:373-394` (commentIds ≤100 uuids, runIds 1..100
uuids, parse fail → 400). Activity needs a details-bearing
projection — extend `activity_value` (`lib.rs:3521-3539`, today
drops details) or add a details op (L-DB pin); wake/inputFacts
predicates read details (`services/activity.ts:470-531`).
Runs: reuse heartbeat-run projection + union of activity
run ids (`services/activity.ts:533-626`); NO liveness-backfill
write (read-only divergence). Context-usage ports
`services/issue-context-usage.ts:34-119` JSON paths; compaction
`availability()` shape is impl-time copy (verify unresolved).
A7 oracle closure is binding: missing run, cross-tenant, and
agent-no-read ALL answer 200 `[]`, indistinguishable.

A8 semantics (verify PIN A3): port `readRecentComments`
(`routes/issues.ts:18397-18428`) non-conversation branch only —
desc window + first-human logic, dedupe order
`[firstHuman, human, recent…]`, `hasMore` at >20. Conversation
branch pinned always-false DIVERGENCE (no conversation columns
in Rust); antigravity markers skipped (no substrate). Apply the
existing comment redaction path on read. New store op
`list_comments_window(issue, company, order, limit, human_only)`
— existing unbounded `list_comments` (`lib.rs:1964`) untouched.

Wave B — presence (migration 0040, 4 routes): `POST|DELETE
/api/issues/{id}/read`, `POST|DELETE /api/issues/{id}/inbox-
archive` (upstream `routes/issues.ts:13303-13538`). Tables
TEXT-adapted from `issue_read_states.ts:5-25` (UNIQUE
company+issue+user) and `issue_inbox_archives.ts:8-36`
(`archived_by_actor_type` CHECK user|agent; agent/run plain
TEXT, no FK — recorded). Store: `mark_read` UPSERT greatest
lastReadAt (`services/issues.ts:8964-8993`), `mark_unread`
(`:8995-9007`), `archive_inbox`/`unarchive_inbox`
(`:9045-9061` symmetry; `archiveInbox` body `:8180` impl-time
verify — verify unresolved). Gates: read/unread Board-only
(403 board-required strings; user = actor user or `local-board`
per `routes_issues.rs:156-161`); `throughCommentId` → 422
deferred-loud (needs conversation columns; only `{}` body
supported, strict schema `validators/issue.ts:1293`); archive
board→self only (body `userId` ignored on board branch),
Agent actor → 403 deferred-loud (no `inbox:manage` decide
substrate). Activity: `issue.read_marked/read_unmarked/
inbox_archived/inbox_unarchived`. Responses: read row; unread
`{id,removed}`; archive row; unarchive row-or-`{ok:true,
userId}`. GET-issue inboxArchiveFields enrichment
(`routes/issues.ts:10309`) OUT of scope, deferred field.

Wave C — verdicts (NO migration, 1 route): `POST
/api/issues/{id}/interactions/{interactionId}/verdicts`
(upstream `routes/issues.ts:19640-19741`, schema
`validators/issue.ts:2464-2489` re-verified: `verdicts[]`
`{id, verdict, reason?}` min 1, unique ids, enum+limit
impl-time copy). Reuse `load_interaction_for_resolve`
(`routes_mcp4.rs:4006`) + `evaluate_resolver_audience`
(`routes_mcp4.rs:3884`) + open-issue gate. NEW store op
`apply_interaction_verdicts(company, issue, interaction,
verdicts_json, actor…)` in ONE tx (verify PIN A5a): wrong kind
→ 422; unknown item → 422; answered replay (all submitted
already resolved) → return current, newly=[]; other terminal →
409; expired-stale → return expired row parity; partial merge,
complete → status answered + resolved stamps, else stay pending
with merged result `{version:1,outcome:resolved,complete,
items}`; guarded UPDATE. Do NOT reuse terminal-only
`claim_interaction_resolution` (`lib.rs:6841`) for partials.
Wake ONLY when newlyResolved>0 via `enqueue_wakeup`, source
`issue.interaction.verdicts`, idempotency key per upstream
`buildRequestItemVerdictsWakeIdempotencyKey` (impl-time copy);
activity `issue.thread_interaction_item_verdicts_submitted`.
Response = interaction projection. Resolve-from-comment:
DEFERRED loud absent 404 (ADJ-2; schema recorded
`validators/issue.ts:2409-2422` for the future lane).

Store ops (L-DB FIRST): `get_blocker_diagnostics(company,
issue)`, `get_wake_diagnostics(company, issue, since)`,
`get_subtree_diagnostics(company, issue, caps)`,
`dependency_readiness_map(company, issue_ids)`,
`list_issue_activity(company, issue, limit)`,
`input_facts_for_issue(company, issue, comment_ids)`,
`runs_for_issue(company, issue, viewer?, limit?, selected?)`,
`issues_for_run(run_id)` (company-bound), 
`context_usage(company, issue)`,
`list_comments_window(…)`, details-bearing activity projection,
`mark_read/mark_unread/archive_inbox/unarchive_inbox`,
`apply_interaction_verdicts(…)` (tx above).

Tests (`routes_phase13_issues.rs`): blocker order/truncation/
readiness-null; wakes merge+sort+14d+agent suppression;
subtree caps/edges; activity view variants + comment-inputs
dedupe; runs selected/recent limits; context-usage null-no-
assignee; A7 `[]` indistinguishability (missing vs cross-
company vs agent-no-read); recent-comments dedupe/hasMore/
human-only/cross-company 404; presence upsert monotonic,
unread true/false, agent-403 reads, archive→unarchive→again
fallback, `throughCommentId` 422; verdicts partial→pending
merged, complete→answered+wake-once, replay newly=[],
unknown-id 422, wrong-kind 422, closed-issue 409,
cross-company 404, audience-denied 403; anon 401 across waves.

## T4. ACCESS Tier B cheap (migration 0041, Lane A)

Slice `access` Tier B subset. Pin source: verify lane 2 PIN
B1…B3 (renumbered: migration is 0041 here, ADJ-1). GO = 7
routes in `routes_access.rs`. Tier C (OAuth-AS, full `decide()`)
stays deferred (section 9, D13-2).

Onboarding (NO migration, 2 routes): `GET
/api/invites/{token}/onboarding`, `GET
/api/invites/{token}/onboarding.txt` (upstream
`routes/access.ts:3634-3674`, re-verified: revoked/expired →
404 only, accepted NOT checked `:3642`). Pin: token-hash lookup
WITHOUT the accepted check (forked helper — existing
`get_invite_by_token` rejects accepted at
`routes_access.rs:1424-1429`, do not reuse it here) +
revoked/expired → 404 + `rate_limit_token_route`
(`routes_access.rs:448`). Pure builders port
`buildInviteOnboardingManifest` (`access.ts:1740-1838`),
`buildInviteOnboardingTextDocument` (`:1840-2025`+),
diagnostics (`:1623-1693`), candidates (`:1695-1738`) BUT
path-only URLs (existing Rust divergence,
`routes_access.rs:27-29` — never Host-derived baseUrl; upstream
`approvalUrl`-style absolutes stay null/path-only). Company name
via `get_company` (pattern `routes_access.rs:1430-1442`);
diagnostics/candidates from `Config` only (`config.rs:77-96`
host/mode/exposure/allowed_hostnames), no interface
enumeration; instructions append the external-agent guidance
string verbatim (`shared/external-agent-guidance.ts:2`, copy at
impl). `.txt` answers `text/plain; charset=utf-8`. INT duty:
`is_auth_exempt` shape-exact additions — current single-segment
GET (`lib.rs:322-326`) does NOT cover the `/onboarding` suffix;
add both onboarding shapes only, deeper paths stay
authenticated.

Cli-auth (migration 0041, 5 routes): `POST
/api/cli-auth/challenges` (201), `GET
/api/cli-auth/challenges/{id}?token=`, `POST
/api/cli-auth/challenges/{id}/approve`, `POST
/api/cli-auth/challenges/{id}/cancel`, `GET /api/cli-auth/me`
(upstream `routes/access.ts:2748-2931`, re-verified bodies).
Table `cli_auth_challenges` TEXT-adapted from
`packages/db/src/schema/cli_auth_challenges.ts:7-35`
(re-verified): secrets stored as sha256 hex only (challenge
secret + pending board token; upstream `board-auth.ts:328-380`),
TTL 10 min challenge / 30 d key (`board-auth.ts:27-28`), status
derived cancelled>expired>approved>pending (`:72-82`).

- Create (PUBLIC, INT-exempt `POST /api/cli-auth/challenges`
  only): per-peer limiter (upstream constants impl-time copy —
  verify unresolved); body `command` 1..240, `clientName?`,
  `requestedAccess` board|instance_admin_required (default
  board), `requestedCompanyId?` guid; `challengeKind=agent_key`
  → **422 deferred-loud at create** (agent branch needs
  `decide()` + headless-agent substrate,
  `board-auth.ts:472-631,528-538` — never half-mint). Response
  201 `{id, token, boardApiToken, approvalPath:
  /cli-auth/{id}?token=…, approvalUrl: null, pollPath,
  expiresAt, suggestedPollIntervalMs: 1000}` (upstream
  `:2748-2770`; path-only divergence as onboarding).
- Poll (PUBLIC, INT-exempt): missing token → 404, non-uuid id →
  400, wrong secret → 404 (indistinguishable; upstream
  `:2772-2801`). Enrichment `canApprove/requiresSignIn/
  currentUserId`: signed-in = Board source Session (or
  cloud-tenant equivalent) + non-nil user, LocalImplicit counts
  signed-in (upstream `:2783-2800`, `auth.rs:62-101` mapping).
- Approve (NOT exempt; Board only): BoardKey-source → 403
  (upstream `:2851-2860`); non-uuid → 400. Tx: lock row, secret
  match else 404, expired/cancelled → return status shape,
  approved-by-other → 409, same-user replay idempotent;
  company-membership/instance-admin checks via NEW store op
  `resolve_board_access(user) -> {user, isInstanceAdmin,
  companyIds, memberships}` (port `board-auth.ts:99`+). Board
  branch calls existing `store.create_board_key(…)` (pattern
  `routes_access.rs:3177-3188`, `lib.rs:5913` area) with 30 d
  expiry + `board_api_key.created` activity (upstream
  `:634-674`). Response `{approved, status, userId, keyId,
  agentId: null, companyId, expiresAt}`.
- Cancel (PUBLIC, INT-exempt): token body 16..256
  (`validators/access.ts:82-84`), pending→cancelled else status
  echo (upstream `:2882-2894`).
- `GET /api/cli-auth/me` (NOT exempt): board+user required else
  401; session/local full snapshot from Actor+store user row;
  BoardKey: `isInstanceAdmin=false` + companyIds/memberships
  filtered to `company_scope` when `Some` (upstream narrowing
  `:2908-2920`); lockedProfile/scopes narrowing DEFERRED
  divergence (`routes_access.rs:41-46`, D12-5 carry).

Store ops (L-DB FIRST): `create_cli_auth_challenge(…)`,
`get_cli_auth_challenge(id)`, `get_cli_auth_challenge_by_secret_hash`,
`approve_cli_auth_challenge(id, user, key_name, key_hash,
expires_at)` (tx/CAS), `cancel_cli_auth_challenge(id)`,
`resolve_board_access(user_id)`. Reuse `create_board_key`;
no new key table.

Tests (`routes_access_tierb.rs`): onboarding unknown/revoked/
expired 404, ACCEPTED still 200 (pin the fork), manifest field
matrix, `.txt` content-type + key lines (registration endpoint,
claim template, skill path), rate-limit 429; cli-auth full
lifecycle create→poll pending→approve→poll approved + minted
key authenticates (list/revoke-current) + same-user replay
idempotent / other-user 409; cancel→approve returns cancelled;
expiry past TTL; wrong-company 403; instance_admin_required 403
for non-admin; BoardKey approve 403; `agent_key` create 422;
me narrowing matrix; 404 indistinguishability bad-token vs
unknown-id. Oneshot only; tokens are fake fixtures.

DEFERRED loud (stay absent 404, section 9): invite logo (needs
company_logos+assets+storage — none in Rust; upstream
`access.ts:3581-3632`), test-resolution (SSRF-probing oracle,
`access.ts:2452-2558,3717-3758` — outbound/DNS violates
bounded-core no-network posture), invite skills index/detail
(fs `SKILL.md` substrate, `access.ts:179-198,3676-3715` — no
owned skills dir). Onboarding manifest may still emit skill
PATH strings (text only).

## T5. CHAT hardening + DECISIONS resolve_blocker (no migration, Lane C)

Pin source: verify lane 2 PIN C1…C3 + D, as CORRECTED by ADJ-3
and ADJ-4. NO new routes.

C1 — Mention gate fail-closed (ADJ-3). Today the gate filters
only when `bot_external_id` is `Some` (`routes_chat.rs:1461-1471`),
and no writer ever sets it (create/patch allowlists exclude it,
`routes_chat.rs:329-339,506-519`; store fields exist,
`lib.rs:15477-15478` area, with zero handler writers). Upstream
parity confirms exclusion: create/update schemas are strict
without bot fields (`validators/chat-channels.ts:82-110`,
re-verified; identity is server-written via provider
verification, gate `slack/messages.ts:107-120` re-verified).
PIN: `require_at_mention && !is_dm && bot_external_id.is_none()`
→ `complete_chat_delivery(filtered)` + `ignored_reply()` — same
complete-and-ignore shape as the known-bot no-mention branch.
The endpoint projection keeps emitting both fields
(`routes_chat.rs:265-266`); allowlists do NOT change (unknown-
field 422 for `botExternalId`/`providerAccountId` on create/
patch STAYS — see section 11.1). Verified-identity writer
(Slack `auth.test`/registration) DEFERRED loud (outbound).

C2 — Paused fence parity (ADJ-4). KEEP `routes_chat.rs:1786-1788`
pre-verification 200 ignored, matching upstream durable fence
(`services/chat-channels.ts:3011-3017`, re-verified). No code
change beyond a pinning test: paused + unsigned → 200 ignored,
zero admissions, zero deliveries. Verify-first variant = D13-6
only.

C3 — Limiter eviction. Port the upstream sweep shape
(`invite-rate-limit.ts` `sweep()` semantics via verify PIN C3):
convert the static map (`routes_chat.rs:929-932`) to a struct
`{last_sweep: Instant, buckets}` (or equivalent); on consume,
when `now − last_sweep >= window`, retain only keys whose
current window is unexpired (`now − start < window`), then
consume. Keep the `(allowed, remaining, retry)` contract and
the existing unit test (`routes_chat.rs:1804-1837`). This bounds
the `publicId:peer` spray growth (`routes_chat.rs:1717`).

D — `resolve_blocker` executor (no migration). NEW store op
`execute_decision_resolve_blocker_effect(decision_id, index,
company_id, issue_id, remove_blocked_by: &[Uuid], decided_by,
origin_run_id, expected_updated_at: Option<&str>,
activity_details: &Value) -> StoreResult<Value>` mirroring
`execute_decision_assign_effect` (`lib.rs:10935`): claim
(`resolve_blocker` claim-once → terminal replay) → existence
(missing target → failed/`invalid_effect_reference`) →
strict-stale → skipped/`target_changed`. Apply in one tx:
select current blocker ids WHERE company=? AND
related_issue_id=? AND type=blocks (mirror upstream
`services/decisions.ts:537-549`, re-verified); `remaining =
current − remove` (subset ⇒ same-company + acyclicity inherited,
no fresh cycle check — recorded reasoning); DELETE all blocks
rows for the issue; INSERT remaining with new ids,
`created_by_user_id=decided_by`, `created_by_agent_id=NULL`;
touch `issues.updated_at`; finish executed with result
`{"removedBlockedByIssueIds":[verbatim strings]}`. Executor:
add a `resolve_blocker` arm BEFORE the other-deferred fallthrough
(`routes_decisions.rs:1521-1532`), parsing
`removeBlockedByIssueIds` leniently from the create-validated
shape (`routes_decisions.rs:536-557`); drift → the assign-style
deferred-record pattern (`routes_decisions.rs:1508-1519`).
Do NOT widen `IssueUpdate` (`lib.rs:4250-4256`) — generic PATCH
must not silently gain relation rewrite; the dedicated op is
the only writer. `create_issue`/`cancel_issue_tree` remain
deferred rows (section 9).

Tests (`routes_chat_hardening.rs`,
`routes_decisions_resolve_blocker.rs`): bot=None + require +
non-DM → ignored + delivery filtered + no admission (NEW pin);
bot=Some + mention → 202 admitted; bot=Some + no-mention →
filtered (existing); DM exempt in all cases; create/patch with
`botExternalId`/`providerAccountId` → still 422 unknown-field
(ADJ-3 pin); paused unsigned → 200 ignored (ADJ-4 pin);
paused valid-signed → 200 ignored (parity, either way);
limiter: aged keys evicted on next consume after window
(assert map len), hot keys retained, distinct-publicId spray
bounded; resolve_blocker: subset removal relations + executed
verbatim list incl. absent-id, remove-all → zero rows,
strict-stale skipped untouched, missing target failed row,
replay claim-once, cross-company remove-id no-op still executed,
reinserted rows carry `created_by_user_id=decided_by`.

## 9. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane that
cannot honour the envelope reports BLOCKED, never invents a
success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Secrets proposals (6) | absent 404 | proposals substrate slice |
| Secrets agent-me (2) | absent 404 | resolve-funnel consolidation (Phase-12 carry) |
| Secrets access-events (1) | absent 404 | `decide()`/audit substrate (T4 does not fund it) |
| User-secret declarations mediation + `syncUserSecretDeclarationsForTarget` | absent; runtime resolution stays fail-closed 404 for user-scope | declarations table + runtime resolver slice |
| Secrets remote-import preview + import | REGISTERED routes → 422 loud, zero rows (T1 pin 11–12) | D13-1 AWS SDK decision |
| Secrets AWS discovery preview (real candidates) | REGISTERED route → 422 loud for every provider (T1 pin 10) | D13-1 |
| AWS provider runtime (managed/external values) | descriptor `configured:false`; store refuses non-local; no SDK, no network | D13-1 |
| Invite logo | absent 404 | `company_logos`+assets+storage substrate |
| Invite test-resolution | absent 404 | SSRF-reviewed probe design + network posture ruling |
| Invite skills index/detail | absent 404 (path strings in onboarding text allowed) | owned skills-dir fs substrate |
| OAuth-AS (107) + full `decide()` + non-null grant scopes + invite email | absent 404 / deny-loud | D13-2 owner AS-substrate decision |
| Cli-auth `agent_key` challenges | create → 422 loud (T4 pin) | `decide()` + headless-agent substrate |
| Chat outbound publications | registered route → 422, sends nothing, no row (Phase-12 carry) | live provider senders (owner rule) |
| Chat other providers (Discord/Teams/Telegram/Photon verify) | 422 after endpoint resolution (Phase-12 carry) | SDK adapters + fixture-secret tests |
| Chat 48 mgmt routes (registration/OAuth/resources/principals/activity/replay/test) | absent 404 | each substrate named when scoped |
| Chat verified bot-identity writer (`botExternalId`/`providerAccountId` setters) | no writer; fields emit null; mention gate fail-closed (ADJ-3) | outbound provider verification slice (D13-5) |
| Chat paused verify-first hardening | NOT landed; parity 200 kept (ADJ-4) | D13-6 coordinator override + amendment |
| Issues resolve-from-comment | absent 404 (ADJ-2) | conversation-columns + relayed-identity lane |
| Issues audit pair (`GET …/audit/agent-actions[.csv]`) | absent 404, never board-open | `decide()` + `audit:view_agent_actions` substrate |
| Issues `throughCommentId` on read-mark | 422 deferred-loud (T3 pin) | conversation-columns lane |
| Issues conversation branch (recent/diagnostics) + finalize barrier + GET-issue inbox fields | pinned divergences (always-false / omitted) | conversation-columns / workspace-operations lanes |
| Issues deferred families (queued/recovery/watchdog/work-products/attachments/feedback/grants/tree-control/compact/search + remainder of 29) | absent 404 | per-family slice studies with visibility pins |
| Skills DELETE skill / rename / import-install (+ policy gate D12-3 carry) | 404/422 loud as pinned Phase 12 | usage substrate; D7 ruling |
| Decisions `create_issue` | existing `failed`/`deferred_effect_type` rows stay | `blockedByIssueIds` on NewIssue substrate |
| Decisions `cancel_issue_tree` | existing `failed`/`deferred_effect_type` rows stay | descendant collector + signed descendant set |
| Postgres live proof 0006–0041 | deferred loud | owned instance only (D13-7) |
| Webhook `none` mode + test receipts (D1 carry) | 422 loud (existing) | D13-3 |
| Runner bounded core / real runnerd (D6 carry) | NO-GO loud fallback (existing) | D13-4 |

## 10. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers below
VERBATIM to `docs/plans/2026-12-09-phase11-inventory.md` at
close-out (this lane edits ONLY this contract file; the append
must be mechanical). Reclassification applies per landed slice
on verification, never on merge alone. Route counts are by the
tables in T1–T5 above (T1 12 + T2 10 = 22 secrets routes; T3
13; T4 7; T5 zero new routes).

<!-- BEGIN Phase 13 addendum (verbatim) -->
### 10. Phase 13 addendum (2026-12-09-phase13-contract)

| Slice id | Routes | Phase-13 classification |
|---|---|---|
| secrets-widening (providers, T1) | 12 | PRESENT descriptors/configs CRUD+health DIVERGENT-BOUNDED (company-prefixed ids, aws configured=false honest-for-Rust ADJ-5); discovery-preview + remote-import×2 REGISTERED 422 loud deferred |
| secrets-widening (definitions+me, T2) | 10 | PRESENT definitions+coverage+me/user-secrets DIVERGENT-BOUNDED (store membership-role gate, board_user_id owner with nil-key 401); declarations mediation ABSENT-FEASIBLE unchanged |
| secrets-widening (remainder) | 12 of 34 | ABSENT-FEASIBLE unchanged (proposals 6, agent-me 2, access-events 1, +3) |
| issues-long-tail (T3 waves A+B+C) | 13 of 29 | PRESENT diagnostics/activity/runs/context-usage/recent (DIVERGENT-BOUNDED: identity filter, no finalize barrier, no conversation branch), presence (0040), verdicts; resolve-from-comment + heartbeat audit pair ABSENT-FEASIBLE deferred loud (ADJ-2); remainder 16 ABSENT-FEASIBLE unchanged |
| access (Tier B cheap, T4) | 7 added (33 of 40 incl. Tier A) | PRESENT onboarding×2 (path-only) + cli-auth×4 + /cli-auth/me (0041) DIVERGENT-BOUNDED (agent_key 422, lockedProfile/scopes narrowing deferred); logo/test-resolution/invite-skills ABSENT-FEASIBLE unchanged; OAuth-AS ABSENT-FEASIBLE unchanged |
| chat-channels-management-core (T5) | 0 new (10 of 58) | PRESENT unchanged; mention gate fail-closed + limiter eviction DIVERGENT-BOUNDED hardening (ADJ-3/ADJ-4); publications/other×4/48 mgmt ABSENT-FEASIBLE unchanged |
| decisions effects (T5) | resolve_blocker | PRESENT DIVERGENT-BOUNDED (board-only authority carry D12-4); create_issue/cancel_issue_tree deferred loud unchanged |

<!-- END Phase 13 addendum (verbatim) -->

## 11. Acceptance gates (normative, Phase 13)

Coordinator runs gates at close-out; lanes keep tests green and
do NOT commit. Every lane runs with `CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **894 tests enumerated, 0
   failed** (`--list` count reported alongside). Final = 894 +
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
6. Migrations: fresh in-memory migrate applies `0001`–`0041`
   in order on SQLite; no existing DB touched; no
   `DATABASE_URL` used anywhere. (If any migration slice reports
   DEFER-LOUD, renumbering happens by amendment BEFORE lanes
   start — never after.)
7. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions);
   `cargo audit` no new vulnerabilities.
8. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only;
   server `lib.rs`/`main.rs` by INT only; adapters files
   untouched; upstream tree untouched; each lane's diff confined
   to its section-4 files (plus its NEW test files).

### 11.1 Allowed test flips (exhaustive; anything else red = fail)

- Migration head pin: `store.rs` count/latest assertions
  advance 37/`0037_case_annotations` → 41/`0041_cli_auth_
  challenges` (`store.rs:963-979` area; L-DB only).
- Decisions: `deferred_effect_type` assertions for
  `resolve_blocker` ONLY (executor fallthrough
  `routes_decisions.rs:1521-1532` area incl. create/DTO
  expectations that pin it deferred) replaced by execution
  assertions. `create_issue`/`cancel_issue_tree` deferred
  assertions STAY byte-identical.
- Chat mention gate (ADJ-3): admission expectations for
  `requireAtMention && !is_dm && bot_external_id=None` flip
  admitted→filtered+ignored (`routes_chat.rs:1458-1471` old
  behavior; existing `tests/routes_chat.rs` cases that seed no
  bot id). Allowlist expectations do NOT flip:
  `botExternalId`/`providerAccountId` on create/patch remain
  422 unknown-field — a flip there requires the D13-5 amendment
  FIRST. Paused-oracle expectations do NOT flip under ADJ-4
  (parity kept); a verify-first flip requires D13-6 amendment
  FIRST. Limiter unit test (`routes_chat.rs:1804-1837`) may gain
  eviction assertions; its existing window/retry assertions
  STAY.
- Secrets: new-route coverage is additive in the NEW test files.
  Existing SECRETS-A assertions (`routes_secrets_core.rs`,
  `secrets_routes.rs`) stay green byte-identical EXCEPT any that
  pin provider-config/definition/me routes absent-404 (none
  known at base; if found, the flip is recorded here by
  amendment before Lane S starts — discovered-at-impl flips are
  still amend-first, never silent).
- Issues/access: additive coverage in NEW test files only.
  Existing `routes_issues.rs` / `routes_access.rs` suites stay
  green byte-identical, including: invite token GET still
  rejects accepted (`routes_access.rs:1424-1429` — onboarding
  fork does not change it); mcp4 interaction suites unchanged
  except additive verdicts cases; `list_comments`/
  `list_activity` existing projections unchanged for existing
  callers (details projection is additive).
- Everything else (auth, cases, case-documents/labels/
  annotations, portability/import, teams, skills-read/writes,
  chat CRUD/ingress beyond the C1 flip above, plugin-secrets,
  finance, routines, webhook, runner-spike, WS, heartbeat
  suites) stays green byte-identical. NEW tests required per
  slice: T1 (descriptor/health/CRUD/discovery/remote matrix),
  T2 (gate/coverage/me matrix), T3 (diagnostics/activity/
  recent/presence/verdicts matrices), T4 (onboarding/cli-auth
  lifecycle matrix), T5 (mention/paused/limiter +
  resolve_blocker matrices). A flip not listed here fails the
  gate even if intended — amend this contract first.

## 12. Open decisions (loud; lanes never resolve)

- D13-1 — AWS SDK dependencies: pins above keep AWS
  `configured:false` + discovery/remote-import 422 because zero
  new dependencies bars the SDK-equivalent (SigV4 gateway +
  credential chain upstream,
  `aws-secrets-manager-provider.ts:88-260` area). Owner decision
  needed to fund any AWS runtime/discovery/import work; until
  then lanes must not add crates or fake candidates.
- D13-2 — OAuth-AS substrate (TOOLACCESS-OAUTH-AS 107 + full
  `decide()`): Phase-12 Tier-C deferral carries unchanged. T4
  agents_key cli-auth + access-events + audit pair all queue
  behind this decision. Owner picks the AS substrate (in-process
  vs external) before any lane is funded.
- D13-3 — D1 carry (webhook `none` mode + test receipts):
  still reverted loud 422; receipts slice needs its own ruling.
- D13-4 — D6 carry (runner bounded-core gate: DB registry +
  real runnerd interop): production NO-GO stands; spike-grade
  fake-only evidence only.
- D13-5 — Chat bot identity: ADJ-3 pins fail-closed WITHOUT a
  writer. Owner/coordinator choice: fund the verified-identity
  writer (outbound Slack `auth.test`/registration) next, or —
  recorded divergence — allow client-settable
  `botExternalId`/`providerAccountId`. Either needs an amendment
  before Lane C touches allowlists.
- D13-6 — Chat paused fence: ADJ-4 keeps upstream parity
  (pre-verification 200). Verify-first hardening
  (paused+invalid→401) trades provider retry storms and
  upstream divergence; lands only on explicit coordinator
  override recorded as an amendment with its test flip.
- D13-7 — Postgres live proof `0006`–`0041`: still owed, owned
  instance only; SQLite-only proof this phase.
- D13-8 — Decisions authority carry (D12-4): `resolve_blocker`
  inherits the board-only + signed-spec divergence (no
  origin-intersection/`tasks:assign` substrate). Parity choice
  would defer T5-D; coordinator records the choice before
  Lane C starts. Lane does not re-decide.

## 13. Research-lane gaps carried (not hidden)

Both verify results were read in full (every handoff part) and
are cited per slice above. Items the verify lanes left as
impl-time copies — NOT hidden, NOT waived — are binding
re-entry checks for the implementing lane, each landed as a
test expectation copied from the upstream body at build time:

- T2: `rotateUserSecretValueSchema` refine target
  (`validators/secret.ts:255-260` only opened in verify);
  `getAccessibleResource`/`assertCompanyAccess` bodies
  (`routes/authz.ts` not opened; company-prefixed pins avoid
  the question — verify at impl).
- T3: context-compaction `availability()` shape
  (`services/context-compaction.ts` not opened);
  `requestItemVerdictValueSchema` enum values +
  `REQUEST_ITEM_VERDICTS_ITEM_LIMIT`;
  `buildRequestItemVerdictsWakeIdempotencyKey` format;
  `archiveInbox` body (`services/issues.ts:8180`);
  `svc.listComments` humanOnly predicate exact definition;
  whether Rust `heartbeat_runs` carries
  `context_snapshot`/`responsible_user_id` (deferred A5b
  revisit only).
- T4: cli-auth create/poll rate-limiter constants
  (`access.ts` top, `limitCliAuth` defs not opened).
- T1: `discoverAwsProviderConfigCandidates` shaping
  (irrelevant while discovery is 422-deferred; needed only if
  D13-1 un-defers it).

No slice above claims evidence it does not cite. Amendments to
this contract (renumbering, ADJ reversals, D13 resolutions,
flips) are coordinator-owned and recorded loud before the
affected lane starts.




