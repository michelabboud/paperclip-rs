# Phase 23 contract — chat foundation (migration 0047, ingress principal upsert, links not consulted at ingress) + heartbeat declarations guard (guard-only; sync writers deferred loud)

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.24` (`a6de303`, VERSION 0.1.24, migrations end
`0046_chat_publications`, 1183 tests enumerated per
`HANDOFF.md:7-9` and `docs/reviews/2026-12-09-phase22-review.md`
Counts — opened). Route catalog base: **269 paths / 353 ops**
(Phase-22 review `:5-7` — opened; tuple recount this contract:
269 tuples, 0 duplicate path strings, 353 ops).

**Slice choices (recorded here, rationale in section 2): E1 is
the chat foundation** — migration `0047_chat_foundation.sql`
pinned once (endpoint resources + external principals +
identity links tables, `chat_deliveries.principal_id`), the
foundation store ops, ingress principal upsert with
**identity links not consulted at ingress** (deferred loud,
exact envelope in sections 5.1/6), and the eight foundation
routes (resources GET/PUT, principals GET, link-intent POST,
link DELETE, confirm POST, request-access POST, preview GET).
INT adds the pinned catalog rows last: **8 new ops → 361 ops;
7 new path tuples → 276 distinct paths** (resources GET+PUT
share one tuple; section 9 E23-8 records the counting ruling
against the "+8 paths" task arithmetic). **E2 is the heartbeat
declarations runtime guard, guard-only**: `user_secret_ref`
env resolution in `run_once` on landed `0045` primitives, no
migration. The route declaration-sync writers stay deferred
loud (envelopes in sections 5.2, 6) per the recorded pairing
rationale. **Skills legacy import is NOT this phase** — it
stays a Phase 24 candidate and migration slot `0047` follows
E1 (section 3 records the slot choice).

Sources for every pin below: `HANDOFF.md:3,7-9,14-17,19-31`
(seam, 1183 tests, gates, muse-wonder catalog note — opened),
`BACKLOG.md:43` (Phase 23+ line naming the foundation slice
pinned Phase 22 V3 with migration 0047 + 8 routes and
links-not-consulted deferred, the heartbeat guard + writers
pair pinned Phase 22 V2, and skills legacy queued — opened),
the Phase-22 review
(`docs/reviews/2026-12-09-phase22-review.md` — opened; D2
sequencing correction at `:50-55`, deferred register at
`:93-103`), the Phase-22 contract
(`docs/plans/2026-12-09-phase22-contract.md` sections 1, 5.2,
6, 12–13 — opened), the Phase-21 contract
(`docs/plans/2026-12-09-phase21-contract.md` sections 1, 5.1
pin 4, 6, 12–13 — opened), and inventory sections 10–19
(`docs/plans/2026-12-09-phase11-inventory.md:2219-2306` —
opened). **Evidence caveat:** no VERIFY handoff parts (no ctx
refs, no resolved prior results) were present in this
architect lane's context, so no V1 (chat foundation) / V2
(heartbeat guard + writers) / V3 (skills legacy) verdict of
THIS phase is cited as evidence anywhere below. The one V2
fact relied on is the Phase-22 close-out record itself
(`phase22-contract.md` section 13: V2 pinned the guard
FEASIBLE bounded, no migration — opened). Every other
load-bearing pin was re-derived this contract from opened
bodies (section 1); the coordinator MUST diff these pins
against the V-lane results (V1 foundation, V2 guard+writers,
V3 skills legacy) before any lane starts, and any mismatch
is an amendment, never a silent lane choice (sections
10–11).

Carried loud, not reopened (section 6): **X16-9** (assign
both-fail reports `userReason` only), **W15-1** (skills DELETE
tx-serialization window; rename-only discharge stands),
**W15-4** (skills lease-window parity deferred), **W15-5**
(lenient cancel unreachable), **Y17-7** (proposals quota
advisory-lock absence), **D1** in both recorded senses —
webhook none mode and the secrets `secrets:propose` decide-gate
omission divergence — and **resolve-from-comment Blockers A–D**
(conversation writers + review-policy producer/restriction +
run-write revocation + atomic claim tx; still loud 404). None
of the carried items is touched by E1/E2 except as section 6
states.

Hard rules (owner, all lanes, no exceptions): workspace
`/home/michel/projects/paperclip-rs`; upstream TS read-only at
`/home/michel/projects/paperclip` (never edit it); never run
destructive commands (no rm/truncate/purge/git reset/clean/stash/
history rewrite; coordinator owns cleanup); NO `git add`/commit/
tag/push (coordinator owns registrar); `CARGO_HOME=/tmp/pl-cargo-home`
always; zero new dependencies (no `Cargo.toml`/`Cargo.lock`
edits); tests are oneshot + in-memory/temp SQLite the test
itself creates only; never bind ports (`127.0.0.1:0` if
unavoidable), never touch `DATABASE_URL`, ports 3100/10000, or
any existing DB; fake fixtures only, no real provider/vendor/
cloud calls. Deferred work must answer loud 422/404 (or the
existing deferred envelope), never fake success (section 6).

## 1. Baseline verification (this contract, current tree)

- Committed HEAD is `a6de303` (`checkpoint/0.1.24`, Phase 22);
  VERSION is `0.1.24` (workspace root `VERSION` file — opened).
  Committed migrations end at `0046_chat_publications.sql`
  (listed `crates/paperclip-db/migrations/` this contract:
  `0001`..`0046`). **Exactly one migration is allocated this
  phase**: `0047_chat_foundation.sql` (section 3).
  Fresh-migrate pins today:
  `crates/paperclip-db/tests/store.rs:964`
  (`fresh_migrate_applies_0001_through_0046`; body count 46 +
  latest `0046_chat_publications` — opened),
  twin `crates/paperclip-db/tests/phase13_store.rs:271`
  (`fresh_migrate_applies_0001_through_0046_in_order`, body
  `versions.len()` 46 + `versions[45]` — opened), plus the
  third pin at `crates/paperclip-db/tests/phase19_store.rs`
  (second-store `0044+0045+0046` premise, ledger count 46 +
  latest `0046_chat_publications` assert — opened). These
  three, and only these three, flip through-0046 →
  through-0047 (section 8.1 exhaustive; grep this contract
  found no other through-0046/count-46/latest-0046 assert).
  Migration registry tail in `crates/paperclip-db/src/lib.rs`
  ends with the `0046` entry at `:204-205` (grep this
  contract); L-DB appends the `0047` entry there (section
  5.1 pin 1).
- **E1 upstream facts (all opened this contract).** Tables
  (`packages/db/src/schema/chat_channels.ts` — opened):
  `chat_endpoint_resources` (`:207-263`): `id, company_id→
  companies CASCADE, endpoint_id (composite FK→endpoints
  CASCADE), type, provider_resource_id, parent_provider_
  resource_id NULL, label, detail NULL, provider_url NULL,
  availability DEFAULT 'available' CHECK in
  ('available','unavailable','removed'), enabled DEFAULT
  false, execution_defaults jsonb NULL, metadata jsonb
  DEFAULT {}, created_at, updated_at`; endpoint index,
  unique `(endpoint_id,type,provider_resource_id)`, unique
  `(company_id,id)`. `chat_external_principals`
  (`:264-308`): `id, company_id→companies CASCADE, provider
  CHECK in 8 providers, provider_account_id, external_id,
  kind DEFAULT 'user' CHECK in ('user','bot','app',
  'system'), display_name NULL, handle NULL, avatar_url
  NULL, is_bot DEFAULT false, last_seen_at NULL,
  created_at, updated_at`; company index, unique
  `(company_id,provider,provider_account_id,external_id)`,
  unique `(company_id,id)`. `chat_identity_links`
  (`:310-362`): `id, company_id→companies CASCADE,
  endpoint_id, principal_id, paperclip_user_id NULL,
  status DEFAULT 'pending' CHECK in ('pending','linked',
  'revoked','expired'), confirmation_token_hash NULL,
  expires_at NULL, confirmed_at NULL, revoked_at NULL,
  created_at, updated_at`; user index, unique
  `(endpoint_id,principal_id)`, composite FKs (company,
  endpoint) CASCADE + (company,principal) CASCADE.
  `chat_conversations.resource_id` FK→resources SET NULL
  (`:369-371` — opened) and `chat_deliveries.principal_id`
  (FK at `:515` — grep this contract) exist upstream; Rust
  `0034` carries neither column (opened below).
  Types (`packages/shared/src/types/chat-channels.ts` —
  opened): kinds/statuses/availabilities (`:130-148`);
  `ChatExecutionDefaults {projectId?, workspace?}` (`:3-6`);
  resource/principal/link projections (`:296-356`).
  Validators (`packages/shared/src/validators/
  chat-channels.ts` — opened): replace-resources `{resources:
  [{id uuid, enabled?, executionDefaults? nullable}] max
  500}` strict (`:151-164`); link-intent `{expiresInSeconds
  int 300..86400 default 1800}` strict (`:221-226`); confirm
  `{token string 32..4096}` strict (`:228-231`);
  execution-defaults `{projectId? uuid nullable, workspace?
  nullable}` strict (`:5-8`). Routes
  (`server/src/routes/chat-channels.ts` — opened):
  resources GET (`:495`) / PUT (`:501`), principals GET
  (`:516`), link-intent POST (`:522`), link DELETE (`:539`),
  confirm POST (`:551`), request-access POST (`:561`),
  preview GET (`:568`), all under `managementGuard`
  connections:read/configure except confirm/request-access/
  preview which gate on `assertIdentityLinkAccess`
  (board + signed-in user id, `:124-132` — opened) plus
  `assertIdentityProviderEnabled` (`:135-140` — opened).
  Endpoint peeks: `assertEndpointAccess` = board-or-agent +
  accessible resource (`:83-96` — opened);
  `assertEndpointManagementAccess` adds connection-manager
  (`:180-187` — opened). Service bodies opened in full:
  identity-links (`identity-links.ts:28-400`): list joins
  principals (company+provider+providerAccountId match,
  displayName order) with links/users, Slack connects from
  `chat_actions` (`:28-90`); link-intent mints
  `randomBytes(32)` base64url token, stores sha256-hex hash,
  advisory-locked upsert on `(endpoint,principal)` resetting
  to `pending`, bot/non-user→422 `Only a human external
  identity can be linked`, already-linked→409
  (`:92-169`); preview hash-lookup `pending`+unexpired,
  endpoint active/verifying, Slack `selfService` via
  `chat_actions.slack_connect`, `canConfirm` = active
  membership (`:171-231`); confirm re-checks hash/expiry/
  endpoint in-tx, membership-active else 403 `The signed-in
  Paperclip account is not a member of this company`,
  different-user link→409, consume-and-link clearing the
  hash, Slack confirmation effect staged when a connect
  receipt exists (`:233-360`); revoke sets `revoked` +
  clears hash/user (`:362-399`). Slack self-service join
  (`slack/identity-links.ts:76-114` — opened): requires
  `selfService`, member→`{status:"member"}`, else creates an
  accepted+expired invite plus a `pending_approval` join
  request and logs `join.requested`. Resources
  (`resource-reconciliation.ts:161-340` — opened): list
  excludes `type='direct_message'`, label order, execution
  defaults normalized per provider; replace validates every
  id belongs to the endpoint else 422 `Every resource must
  belong to this endpoint`, enabling an unavailable row→409,
  per-entry enabled/executionDefaults netting with audit
  changes + authority-change notice. Ingress principal
  upsert (`inbound/authorization.ts:62-114` — opened):
  `ensurePrincipal` inserts on conflict
  `(company,provider,providerAccountId ?? "unknown",
  externalId)` updating displayName/handle/isBot/lastSeen,
  `externalId` from `stableExternalPrincipalId` = author
  user id except Teams canonicalization
  (`message-lifecycle.ts:10-22` — opened); the linked-user
  consultation follows in the same function (`:115-145` —
  opened) and is exactly the half E1 defers (pin 4).
  GitHub principal fields: `{githubUserId: externalId,
  githubLogin: handle}` (`github/identity-links.ts:3-7` —
  opened).
- **E1 Rust current state (all opened this contract).** No
  foundation tables: `0034_chat_channels.sql` header states
  resources/principals/identity-links are NOT created
  (opened); grep `crates/` finds no principal/resource/link
  store op (this contract). Router carries endpoints/setup/
  conversations/publications/chat-binding/ingress only
  (`routes_chat.rs:100-142` — opened); module doc lists
  resources/principals/identity-links ABSENT
  (`routes_chat.rs:10-12` — opened). Catalog chat block ends
  at publications status (`crates/paperclip-server/src/
  lib.rs:826-870` — opened); no foundation rows exist.
  Ingress today: Slack/GitHub parsers fill only
  `external_user_id` (+ text/ids/labels)
  (`routes_chat.rs:3080-3092`, `:3296-3308` — opened);
  `NormalizedMessage` (`:2731-2742` — opened) carries no
  display name/handle/bot flags. `finish_admission`
  (`:2866-2925` — opened) stamps every comment low-trust
  quarantined with author `chat:{provider}:{external_user}`
  and never consults any link (module header divergence,
  `:44-53` — opened). Deliveries carry no `principal_id`
  (`0034` DDL — opened). Gates precedent:
  `load_endpoint` company check (`:265-273` — opened),
  `require_board_or_assigned` (`:254-263` — opened),
  `board_user_id` (`:240-249` — opened), `path_uuid` 404s
  (`:169-171` — opened). Token precedent:
  `generate_setup_secret` mints 32-byte `getrandom` +
  URL_SAFE_NO_PAD base64 (`:784-786` — opened). OpenAPI
  builder inserts catalog tuples by path string with
  overwrite (`lib.rs:1837-1848` — opened), so one merged
  resources tuple is required (E23-8). Access substrate for
  request-access exists (`0035_access_invites.sql` invites +
  join_requests — opened); Slack `chat_actions` substrate
  does not (no actions table in `0034` — opened).
- **E2 upstream facts (all opened this contract).** Runtime
  guard: `resolveUserSecretValue`
  (`server/src/services/secrets.ts:4442-4532` — opened in
  relevant part): definition resolved by key/id (404 when
  absent; optional→null), inactive definition→`User secret
  definition is not active` (optional→null), missing
  responsible→`Responsible user is required for user secret
  resolution` code `responsible_user_missing`
  (optional→null), declaration lookup by `(company,
  definition, consumerType, consumerId, configPath)` absent
  →`User secret is not declared for {type}:{id} at {path}`
  code `binding_missing` (optional→null), value absent→
  `User secret value is not configured` code
  `user_secret_missing` (optional→null); value fetch by
  `(company, owner=responsible, definition)`, version from
  `input.version ?? "latest"`. `optionalBinding =
  allowMissingOverride || required === false` (binding
  fields only). Env resolution
  (`resolveEnvBindings`, same file `:5470-5535` region —
  opened): `user_secret_ref` entries resolve through the
  guard with `configPath = env.{key}`; `secret_ref` entries
  resolve company secrets; `plain` passes through. Heartbeat
  run-preparation calls `resolveEnvBindings` for
  environment/project/routine env and
  `resolveAdapterConfigForRuntime` for the adapter config
  with consumer `(agent, agentId)`, actor agent,
  `responsibleUserId` from the run
  (`heartbeat/run-preparation.ts:487-575` — opened).
  Sync writers: `collectUserSecretRefs` gathers
  `user_secret_ref` objects from adapter-config `env.*`
  and top-level keys into defs
  (`agent-secret-bindings.ts:108-146` — opened);
  `syncAgentAdapterEnvBindings` writes them with
  `replaceAll` (`:148-180` — opened), invoked from
  `agentCredentialService.syncAgentSecretBindings`
  (`agent-credentials.ts:14-60` — opened) on agent
  credential writes. Env binding shapes
  (`packages/shared/src/validators/secret.ts:66-92` —
  opened): string | plain `{type,value}` | secret_ref
  `{type,secretId,version?,...}` | user_secret_ref
  `{type,key,version?,required?,allowMissingOverride?}`.
- **E2 Rust current state (all opened this contract).**
  `0045` declaration substrate + store ops exist:
  `sync_user_secret_declarations_for_target`
  (`lib.rs:9356` — grep), `get_user_secret_declaration`
  (`lib.rs:9493` — grep), definition getters incl.
  by-key (`lib.rs:8985` — grep), value fetch
  `get_user_secret_value(company, owner, definition)`
  (`lib.rs:9204-9226` — opened). `user_secret_declarations`
  remains test-seeded only: no route writes declarations
  (Phase-21 B21-7 stands; runtime postures byte-unchanged
  at `routes_secrets.rs:887-896` — opened). Heartbeat:
  `run_once(store, registry, agent_id, run_auth)`
  (`services/heartbeat.rs:474-479` — opened) has **no
  provider parameter** and no declaration consultation;
  `config_env` (`:316-332` — opened) folds only string
  env values, silently skipping object bindings (today's
  `user_secret_ref` env entries never materialize), and
  strips loader-injection + run-token keys. Env assignment
  site: `ctx.env = config_env(...)` then token insertion
  (`:700-713` — opened). `HeartbeatRun.responsible_user_id`
  exists (`paperclip-domain` — grep this contract; runs
  table carries the column — opened via SELECT lists).
  Provider plumbing precedent: `global_provider(&config)`
  OnceLock (`services/secrets.rs:176-183` — opened) +
  best-effort `record_secret_access_event`
  (`:192-200` — opened); `0042_secret_access_events.sql`
  `error_code` is plain TEXT with no CHECK (opened), so
  widening codes needs no migration. Sole `run_once`
  production caller is the `main.rs` dispatcher
  (`main.rs:96` — grep this contract). Agent write path
  (writers surface, untouched by E2-guard):
  `create_agent`/`update_agent` in `routes_core.rs`
  (`:496-654` region — grep this contract) write
  `adapter_config` with no declaration side-effect today.
- **Skills legacy note (slot competition; opened).** Phase
  21 close-out queues skills legacy import as a bounded
  future slice (source-columns migration + upsert op +
  policy-gate wiring, Phase-22 B21-6 record at
  `phase22-contract.md` section 13 — opened) and
  `BACKLOG.md:43` keeps its URL arm behind an owner SSRF
  decision (opened). Rust `company_skills` carries no
  source columns (`0014_company_skills.sql` — opened).
  Both E1 and skills-legacy need the next migration number;
  section 3 pins `0047` to E1 and queues skills legacy as
  the Phase 24 `0048` candidate (default, E23-7).

## 2. Slice map (smaller chunk: two landed slices, writers + skills deferred loud)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| E1 | L-DB then L-SRV (sequential), INT catalog last | Chat foundation: NEW migration `0047_chat_foundation.sql` (resources + principals + identity links + `chat_deliveries.principal_id`) + foundation store ops (L-DB first) + 8 foundation routes in `crates/paperclip-server/src/routes_chat.rs` incl. ingress principal upsert with links not consulted at ingress (L-SRV second) + 7 INT catalog tuples (8 ops) → 276 paths / 361 ops | chat-channels-management-core (resources/principals/identity-links) | GO per section 5.1 pins; link consultation at ingress, Slack connect effects, resource reconciliation deferred loud |
| E2 | L-SRV (after E1 L-DB landing is irrelevant; no store change) | Heartbeat declarations guard, guard-only: `user_secret_ref` env resolution in `run_once` (`services/heartbeat.rs`) + provider plumbing (`main.rs` dispatcher). No migration, no route change, catalog unchanged for E2 | secrets-widening (remainder) — heartbeat runtime guard | GO guard-only per section 5.2 pins; route sync writers deferred loud (E23-6/E23-7) |

**E1 rationale (binding choice):** the foundation is feasible
bounded precisely because upstream already separates the
three tables from every consumer: resources are reconciled
rows listed/toggled by two routes, principals are upserted
at ingress and listed with links, and links are a
token-confirm lifecycle over those two tables (all bodies
opened, section 1). Rust ports the tables + store ops +
route halves verbatim (keys, token hash/TTL, error strings
opened) and replaces each missing-substrate consumer with
the house deferred-loud posture: no provider inventory
reconciliation (rows arrive via the seeding store op until
a reconciliation slice exists), no `chat_actions` Slack
effects (`lastConnectAt` always null, `selfService` always
false, request-access always 403), and **no link
consultation at ingress** — ingress upserts the principal
row and stamps the delivery, then admits exactly as today
(low-trust quarantine, guest author). No provider SDK, no
worker, no fake linked attribution is ever produced.

**E2 rationale (binding choice, recorded here): guard-only
GO, writers deferred.** The guard re-derivation passes the
bounded test on opened bodies: every primitive already
exists (`0045` declarations + get/sync ops, by-key definition
getter, owner value fetch, `global_provider` decrypt,
`0042` access events with free-TEXT `error_code`,
`run.responsible_user_id`), the sole production caller is
the `main.rs` dispatcher, and the change is confined to
`services/heartbeat.rs` + dispatcher plumbing with direct
resolver tests (section 5.2). This matches the Phase-22
close-out record (V2 pinned the guard FEASIBLE bounded, no
migration, on landed `0045` primitives + provider plumbing —
opened). The writers half does **not** pass bounded this
phase on opened bodies: it needs definitionKey→definition
resolution failure surfacing on agent create/update/hires
(what HTTP status blocks an agent write when a key is
unknown?), collect parity across env + top-level refs, the
`secret.binding.created` activity tail, and an agent-write
+ declaration-sync tx posture ruling (E23-6) — a second
decision cluster over `routes_core.rs` surfaces this
contract did not body-open to pin depth. Per the recorded
pairing caveat (Phase-22 section 13: guard deferred to pair
with writers), guard-only ships first because fail-closed
required-ref semantics are upstream parity and today's
silent skip (object env values vanish, run proceeds without
the secret) is the unsafe posture; writers follow as the
Phase 24 candidate so route-written configs self-declare
(E23-7). The coordinator may overturn to both-halves ONLY
by recorded amendment presenting V2 evidence (exact writer
files + failure surface + tx posture) before L-SRV starts.

**Skills slot rationale (binding choice):** skills legacy
import stays NOT this phase (Phase 24 candidate, `0048`).
E1 and skills-legacy each need one migration; E1 has no
owner-decision blocker, while skills legacy still carries
the SSRF owner decision for its URL arm (`BACKLOG.md:43` —
opened) and policy-gate wiring weight. Slot `0047`
therefore follows E1; capacity (E1 three tables + eight
routes + ingress change, plus E2 runtime guard) already
fills the smaller-chunk phase. If V3 + coordinator capacity
say otherwise, the swap is an amendment before L-DB starts
(E23-7), never a mid-lane renumber.

Execution order is binding: **L-DB implements FIRST, alone**
— migration `0047`, the store ops (section 5.1 pins 1–2),
`phase23_store.rs` cases (section 5.1 pin 5), and the three
allowed fresh-pin flips (section 8.1) — and only then does
L-SRV start (E1 routes + ingress in `routes_chat.rs`, NEW
`tests/routes_chat_foundation.rs`; E2 guard in
`services/heartbeat.rs` + `main.rs` plumbing), against the
landed signature. **INT runs last**, adding exactly the
seven pinned catalog tuples to server `lib.rs` (sections
4, 5.1 pin 3, E23-8). A server lane whose store ops have not
landed reports BLOCKED-BY-LDB, never invents a local stub
store.

## 3. Migration ledger (pinned once; lanes never renumber)

**Exactly one migration ships**: `0047_chat_foundation.sql`
(registry name `0047_chat_foundation`). Fresh-migrate ends
at `0001`–`0047`; exactly the three pins in section 8.1 flip
through-0046 → through-0047.

| Slice | Migration | Why |
|---|---|---|
| E1 | `0047_chat_foundation.sql` (NEW) | Rust has no resources/principals/links tables and no delivery principal column (section 1; `0034` header); foundation + ingress upsert are impossible without it. Mirrors upstream schema TEXT-adapted to house style (`0034`/`0046` precedent — opened) |
| E2 | none | Guard-only slice needs no migration: `0045` declarations are its substrate and `0042` `error_code` is free TEXT (opened). `chat_conversations.resource_id` also does NOT land here (E23-1) |
| Skills legacy | none this phase (Phase 24 candidate `0048`) | Slot follows E1 per section 2; URL-arm SSRF owner decision still open |

Lanes never renumber, never shadow a number, never edit a
shipped migration. If impl-time verify proves a second
migration is required for E1, the lane stops and reports
BLOCKED — the coordinator amends this ledger first; any
amended Phase-23 migration would be exactly one additional
file `0048_*`, never mid-lane. Postgres live proof extends
to `0006`–`0047` and stays DEFERRED loud (section 6).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only, sole
  owner** (E1: `0047` registry entry appended after the
  `0046` entry at `:204-205` — grep this contract; NEW
  foundation row types + ops, section 5.1 pin 2). L-DB runs
  FIRST and alone (section 2). Plus L-DB-owned files:
  `crates/paperclip-db/migrations/0047_chat_foundation.sql`
  (NEW), `crates/paperclip-db/tests/phase23_store.rs` (NEW),
  and the three section-8.1 flip files ONLY
  (`crates/paperclip-db/tests/store.rs`,
  `crates/paperclip-db/tests/phase13_store.rs`,
  `crates/paperclip-db/tests/phase19_store.rs` — pin lines
  only, no other edit).
  `crates/paperclip-domain/src/lib.rs`: **no lane edits it**
  — foundation surfaces as store rows/projections; no
  domain type change.
- L-SRV: `crates/paperclip-server/src/routes_chat.rs`
  **only** for E1 source (foundation routes + ingress
  upsert at pins 3–4, inline tests where house style puts
  them), plus NEW
  `crates/paperclip-server/tests/routes_chat_foundation.rs`
  (route matrix, pin 5 — Phase-22 `routes_chat_publications.rs`
  precedent, ratified there); `crates/paperclip-server/src/
  services/heartbeat.rs` for E2 (resolver + `run_once`
  signature + inline tests); `crates/paperclip-server/src/
  main.rs` for E2 provider plumbing ONLY (dispatcher passes
  the provider into `run_once`; no other `main.rs` edit).
  L-SRV starts only after the L-DB landing (section 2). No
  other server file is touched by L-SRV — in particular
  `routes_core.rs` (agent write path) and `routes_secrets.rs`
  stay untouched (writers + resolve-by-name deferred,
  sections 5.2/6).
- INT: `crates/paperclip-server/src/lib.rs` **catalog rows
  ONLY** — append exactly the seven pinned tuples (section
  5.1 pin 3 verbatim, 8 ops) at the chat catalog block (after
  the publications status row at `:866-870` — opened); no
  other `lib.rs` edit. Any other INT diff is an
  ownership-audit failure (section 8 gate 9) absent a prior
  recorded amendment.
- `crates/paperclip-server/src/routes_secrets.rs`,
  `routes_skills.rs`, `routes_catalog.rs`, `routes_core.rs`,
  `error.rs`, `routes_mcp4.rs`: **no lane edits them**
  (E2 guard-only bound, section 6; 404/409/422 mappings
  exist — `error.rs` precedent opened in Phase 22).
- Shared/existing test files are edited ONLY where section
  8.1 lists a flip (the three migration pins). No lane edits
  another lane's files.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs
  with `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 E1 — chat foundation, links not consulted at ingress (L-DB first, then L-SRV, INT last)

**Ship gate: satisfied for the foundation bound.** Upstream
table/route semantics (section 1) map onto opened Rust
substrate with exactly one new migration; every consumer
needing absent substrate (`chat_actions`, provider
inventory, ingress link authorization) stays deferred loud
(pin 4). Pins 1–2 + store tests are L-DB; pin 3 + route
tests are L-SRV; the 7 catalog tuples are INT.
Re-verification duties are section 10.

Pin 1 — migration `0047` (L-DB,
`crates/paperclip-db/migrations/0047_chat_foundation.sql`
NEW + one registry entry after `0046` in
`crates/paperclip-db/src/lib.rs`): TEXT-adapted mirrors of
upstream (`chat_channels.ts:207-362` — opened), house style
per `0034`/`0046` (opened):
  (a) `chat_endpoint_resources`: `id TEXT PRIMARY KEY`,
  `company_id TEXT NOT NULL REFERENCES companies (id) ON
  DELETE CASCADE`, `endpoint_id TEXT NOT NULL REFERENCES
  chat_endpoints (id) ON DELETE CASCADE`, `type TEXT NOT
  NULL`, `provider_resource_id TEXT NOT NULL`,
  `parent_provider_resource_id TEXT`, `label TEXT NOT NULL`,
  `detail TEXT`, `provider_url TEXT`, `availability TEXT
  NOT NULL DEFAULT 'available' CHECK (availability IN
  ('available','unavailable','removed'))`, `enabled INTEGER
  NOT NULL DEFAULT 0 CHECK (enabled IN (0,1))`,
  `execution_defaults TEXT`, `metadata TEXT NOT NULL
  DEFAULT '{}'`, `created_at TEXT NOT NULL`, `updated_at TEXT
  NOT NULL`; index `chat_endpoint_resources_endpoint_idx`
  on `(company_id, endpoint_id)`, unique
  `chat_endpoint_resources_external_uq` on `(endpoint_id,
  type, provider_resource_id)`, `UNIQUE (company_id, id)`.
  (b) `chat_external_principals`: `id TEXT PRIMARY KEY`,
  `company_id TEXT NOT NULL REFERENCES companies (id) ON
  DELETE CASCADE`, `provider TEXT NOT NULL CHECK (provider
  IN ('slack','github','discord','microsoft-teams',
  'telegram','speko','agentmail','imessage-photon'))`,
  `provider_account_id TEXT NOT NULL`, `external_id TEXT NOT
  NULL`, `kind TEXT NOT NULL DEFAULT 'user' CHECK (kind IN
  ('user','bot','app','system'))`, `display_name TEXT`,
  `handle TEXT`, `avatar_url TEXT`, `is_bot INTEGER NOT NULL
  DEFAULT 0 CHECK (is_bot IN (0,1))`, `last_seen_at TEXT`,
  `created_at TEXT NOT NULL`, `updated_at TEXT NOT NULL`;
  index `chat_external_principals_company_idx` on
  `(company_id)`, unique `chat_external_principals_external_uq`
  on `(company_id, provider, provider_account_id,
  external_id)`, `UNIQUE (company_id, id)`. `provider_account_id`
  is NOT NULL here: the store canonicalizes absent endpoint
  account to `"unknown"` at upsert (E23-2; upstream
  `ensurePrincipal` precedent — opened).
  (c) `chat_identity_links`: `id TEXT PRIMARY KEY`,
  `company_id TEXT NOT NULL REFERENCES companies (id) ON
  DELETE CASCADE`, `endpoint_id TEXT NOT NULL REFERENCES
  chat_endpoints (id) ON DELETE CASCADE`, `principal_id TEXT
  NOT NULL REFERENCES chat_external_principals (id) ON DELETE
  CASCADE`, `paperclip_user_id TEXT`, `status TEXT NOT NULL
  DEFAULT 'pending' CHECK (status IN ('pending','linked',
  'revoked','expired'))`, `confirmation_token_hash TEXT`,
  `expires_at TEXT`, `confirmed_at TEXT`, `revoked_at TEXT`,
  `created_at TEXT NOT NULL`, `updated_at TEXT NOT NULL`;
  indexes `chat_identity_links_user_idx` on `(company_id,
  paperclip_user_id)`, unique
  `chat_identity_links_endpoint_principal_uq` on
  `(endpoint_id, principal_id)`. No `UNIQUE(company_id,id)`
  is added beyond the PK (upstream has none here — opened;
  tenancy enforced by store-scoped predicates).
  (d) `ALTER TABLE chat_deliveries ADD COLUMN principal_id
  TEXT REFERENCES chat_external_principals (id) ON DELETE SET
  NULL` (E23-1; SQLite ADD COLUMN house precedent — impl
  verifies syntax on the memory store). `chat_conversations.
  resource_id` is deliberately NOT added (E23-1, pin 4).
  Composite tenant FKs are NOT ported (**divergence loud**:
  upstream `(company,endpoint)`/`(company,principal)`
  composite FKs — opened; `0034`/`0046` single-column FK +
  scoped-predicate precedent). `IF NOT EXISTS` house style
  throughout (ALTER form excepted).

Pin 2 — store ops (L-DB, `lib.rs` only). NEW row types
`ChatEndpointResourceRow`, `ChatExternalPrincipalRow`,
`ChatIdentityLinkRow` (explicit column lists = pin-1 DDL
exactly; SELECT* class closed Phase 20 — no `*` anywhere)
+ ops; exact Rust shapes follow the chat precedents
(`lib.rs:22970-23962` region — grep this contract), names
and semantics pinned:
  (a) `create_chat_endpoint_resource(company_id, endpoint_id,
  type, provider_resource_id, parent_provider_resource_id:
  Option, label, detail: Option, provider_url: Option,
  availability, enabled, execution_defaults_json: Option,
  metadata_json)` — INSERT one row (seeding/reconciliation
  surface; upstream rows arrive via provider reconciliation,
  pin 4). Unique collision ⇒ loud constraint error.
  (b) `list_chat_endpoint_resources(endpoint_id)` — rows for
  the endpoint excluding `type='direct_message'` ordered
  `label ASC, id ASC` (upstream list — opened).
  (c) `replace_chat_endpoint_resources(company_id,
  endpoint_id, updates)` — ONE serialized tx mirroring
  `updateResourceSelection` netting (opened): re-read rows
  for the submitted ids scoped `(company,endpoint)`; any id
  absent/foreign ⇒ `NotFound`-typed loud error, whole tx
  rolls back (route maps to 422 `Every resource must belong
  to this endpoint`); any entry enabling a row whose
  availability ≠ `available` ⇒ `Conflict` (route maps to
  409 `A destination must still be available from the
  provider before it can be enabled`); apply per-entry
  `enabled` (when present) + `execution_defaults` (when
  present: JSON text verbatim, pin 4 divergence) + refreshed
  `updated_at`. Returns the refreshed list via (b).
  (d) `upsert_chat_external_principal(company_id, provider,
  provider_account_id: Option<&str>, external_id, kind,
  display_name: Option, handle: Option, is_bot)` — INSERT …
  `ON CONFLICT (company_id, provider, provider_account_id,
  external_id) DO UPDATE` display_name/handle/is_bot/
  last_seen_at/updated_at (canonical account `"unknown"`
  when None — E23-2); returns the full row. `last_seen_at`
  stamped store-side.
  (e) `list_chat_external_principals(company_id, provider,
  provider_account_id: Option<&str>)` — ordered
  `display_name ASC, id ASC` (upstream order — opened;
  account canonicalized as in (d)).
  (f) `get_chat_identity_link(company_id, endpoint_id,
  principal_id)` — scoped; absent ⇒ `None`.
  (g) `create_link_intent(company_id, endpoint_id,
  principal_id, token_hash, expires_at)` — ONE serialized
  tx: re-read link for `(endpoint,principal)`; `linked` ⇒
  `Conflict` (route maps 409 `This external identity is
  already linked`); else upsert resetting `paperclip_user_id`
  NULL, `status='pending'`, hash, expiry, `confirmed_at/
  revoked_at` NULL (upstream onConflictDoUpdate — opened).
  (h) `get_pending_identity_link_by_token_hash(token_hash)`
  — `pending` rows only; absent ⇒ `None` (expiry re-checked
  by caller against store timestamps).
  (i) `confirm_identity_link(link_id, user_id, now)` — ONE
  serialized tx with CAS re-check (`id` + `pending` + hash
  match + `expires_at > now`): sets `paperclip_user_id`,
  `status='linked'`, hash NULL, `confirmed_at=now`; CAS miss
  ⇒ `None` (route maps 409 consumed string, pin 3).
  (j) `revoke_identity_link(company_id, endpoint_id,
  principal_id)` — sets `revoked`, clears user/hash, stamps
  `revoked_at`; absent ⇒ `None` (route 404).
  (k) `list_chat_identity_links_for_endpoint(endpoint_id)`.
  (l) `set_chat_delivery_principal(delivery_id, principal_id)`.
  No existing signature changes (endpoint/conversation/
  delivery/publication ops untouched except the additive
  delivery column read) — flips stay section 8.1 only.

Pin 3 — routes (L-SRV, `routes_chat.rs` only; INT catalog
rows last). Router gains, beside the existing routes
(`:100-142` — opened):
  `GET|PUT /api/chat-endpoints/{id}/resources`
  `GET /api/chat-endpoints/{id}/principals`
  `POST /api/chat-endpoints/{id}/principals/{principalId}/link-intent`
  `DELETE /api/chat-endpoints/{id}/principals/{principalId}/link`
  `POST /api/chat-identity-links/confirm`
  `POST /api/chat-identity-links/request-access`
  `GET /api/chat-identity-links/preview`
INT appends exactly these seven tuples verbatim (after the
publications status row at server `lib.rs:866-870`):
  `("/api/chat-endpoints/{id}/resources", &["get", "put"], "List or update a chat endpoint's resources (bounded core)"),`
  `("/api/chat-endpoints/{id}/principals", &["get"], "List a chat endpoint's external principals and identity links (bounded core)"),`
  `("/api/chat-endpoints/{id}/principals/{principalId}/link-intent", &["post"], "Create an identity-link intent for an external principal (bounded core)"),`
  `("/api/chat-endpoints/{id}/principals/{principalId}/link", &["delete"], "Revoke an external principal's identity link (bounded core)"),`
  `("/api/chat-identity-links/confirm", &["post"], "Confirm an identity link with a one-time token (bounded core)"),`
  `("/api/chat-identity-links/request-access", &["post"], "Request company access via an identity link (Slack self-service deferred loud)"),`
  `("/api/chat-identity-links/preview", &["get"], "Preview an identity-link request (bounded core)"),`
Handler order (endpoint-scoped five): `path_uuid` 404s
(house `:169-171` — opened) → `load_endpoint` company
check (`:265-273` — opened) → gate (E23-9) → scoped work.
  RESOURCES GET: board-or-assigned. Answer 200 array of
  pin-2(b) rows projected
  `{id, companyId, endpointId, type, providerResourceId,
  parentProviderResourceId, label, detail, providerUrl,
  availability, enabled, executionDefaults (parsed JSON or
  null), metadata (parsed JSON), createdAt, updatedAt}`
  (types `:296-314` — opened; `participants` omitted —
  pin 4). Empty endpoint ⇒ `[]` (never faked rows).
  RESOURCES PUT: board-only. Strict body `{resources:
  [{id, enabled?, executionDefaults?}]}` (validator —
  opened): unknown keys, non-bool `enabled`, malformed
  `executionDefaults` (`projectId` non-uuid/non-null,
  unknown keys inside defaults), >500 entries ⇒ 422
  validation, zero writes. Empty array ⇒ 200 current list,
  zero writes (upstream non-GitHub early return — opened).
  Else pin-2(c); foreign id ⇒ 422 `Every resource must
  belong to this endpoint`; unavailable-enable ⇒ 409
  `A destination must still be available from the provider
  before it can be enabled`. Answer 200 refreshed list.
  No activity/authority notice is faked (pin 4 divergence).
  PRINCIPALS GET: board-or-assigned. Answer 200 array over
  pin-2(e) joined with pin-2(k) + acting-company user labels
  (user display lookup impl-locates store precedents):
  `{id: link.id ?? principal.id, principalId, externalLabel:
  displayName ?? handle ?? externalId, externalDetail:
  handle ? "@{handle}" : externalId, paperclipUserId,
  paperclipUserLabel, paperclipUserImage, status: link ??
  "pending", lastConnectAt: null}` (upstream list — opened;
  `lastConnectAt` null divergence pin 4). GitHub endpoints
  add `{githubUserId: externalId, githubLogin: handle}`
  (opened — verbatim).
  LINK-INTENT POST: board-only. Strict body
  `{expiresInSeconds?}` int 300..86400, absent ⇒ 1800
  (validator — opened; non-int/out-of-range ⇒ 422, zero
  writes). Principal must exist in `(company, provider)`
  else 404 `External identity not found` (upstream —
  opened; providerAccountId equality dropped, E23-2).
  `is_bot` or `kind != "user"` ⇒ 422 `Only a human external
  identity can be linked`. Token: 32-byte `getrandom`,
  URL_SAFE_NO_PAD base64 (`generate_setup_secret`
  precedent `:784-786` — opened); stored value is lowercase
  sha256-hex of the token string (E23-3); expiry =
  now + TTL (store timestamp format). Pin-2(g) `Conflict`
  ⇒ 409 `This external identity is already linked`.
  Answers **201** `{confirmationUrl:
  "/chat-identity/confirm?token={token}", expiresAt}`
  (relative path — no public-base-url config in Rust,
  divergence loud).
  LINK DELETE: board-only. Pin-2(j) absent ⇒ 404 `Identity
  link not found` (upstream — opened). Success ⇒ **204**,
  empty body.
  CONFIRM POST: board actor with user id (`board_user_id`
  `:240-249` — opened; agent/none ⇒ 403/401 house gates,
  never a link write). Strict body `{token}` string
  32..4096 (validator — opened; else 422, zero writes).
  Lookup pin-2(h): absent or `expires_at <= now` ⇒ 422
  `This identity-link request is invalid or expired`.
  Endpoint status ∉ (`active`,`verifying`) ⇒ 422 `This
  connection is not available` (upstream — opened).
  Acting user must hold an active company membership
  (membership lookup impl-locates precedents; non-member
  ⇒ 403 `The signed-in Paperclip account is not a member of
  this company`). A different user already linked to the
  same principal ⇒ 409 `This provider identity is linked
  to a different Paperclip account` (pre-check read before
  pin-2(i); race still CAS-safe). Pin-2(i) CAS miss ⇒ 409
  `This identity-link request was already used or expired`.
  Success ⇒ 200 `{ok: true, endpointId}`. No Slack
  confirmation effect is staged (pin 4 divergence).
  PREVIEW GET: board actor with user id. `token` query
  param length ∉ 32..4096 ⇒ 422 `A valid identity-link
  token is required` (upstream 400 — house divergence
  loud). Invalid/expired token ⇒ 404 `Identity-link
  request not found` (upstream route shape — opened;
  no existence oracle). Valid token but acting user holds
  no active membership in the link company ⇒ same 404
  (Rust has no Slack `selfService` bypass — pin 4).
  Success ⇒ 200 `{selfService: false, canConfirm: true,
  endpointId, companyId, companyName, companyPrefix,
  provider, providerAccountLabel, botLabel, externalLabel,
  externalDetail, expiresAt}` (upstream preview fields —
  opened) with `Cache-Control: no-store`. Provider-enabled
  gate NOT ported (pin 4).
  REQUEST-ACCESS POST: board actor with user id + strict
  `{token}` validation as CONFIRM. Always ⇒ **403**
  `This identity link cannot request access` in the bounded
  core (E23-10; upstream Slack self-service join — opened —
  deferred pin 4). No invite/join-request row is ever
  written by this route this phase.
  INGRESS (same L-SRV edit): in `finish_admission`
  (`:2866-2925` — opened), BEFORE `create_comment`, upsert
  the author principal via pin-2(d)
  (`provider_account_id = endpoint.provider_account_id`,
  `external_id = message.external_user_id` — stable-id
  rule opened, Teams arm N/A to Slack/GitHub ingress;
  `kind="user"`, `display_name=NULL`, `handle=` GitHub
  login (=`external_user_id`) or NULL for Slack,
  `is_bot=false` — bounded-parser divergence loud, pin 4),
  then pin-2(l) stamps the delivery. Upsert/store failure
  ⇒ admission fails loud (existing `store_failure` reply,
  no comment admitted) — fail-closed, never admit without
  the principal row. Comment author string
  (`chat:{provider}:{external_user}`) and low-trust stamp
  stay byte-identical: **no link row is read anywhere on
  the ingress path** (links-not-consulted envelope, pin 4).
  Gates unchanged elsewhere: HMAC/dedupe, mention gate,
  publications, endpoint CRUD all untouched. No
  `tools:manage_connections` decide is faked (E23-9).

Pin 4 — stays deferred / N/A loud (never fake success):
- **Links at ingress (exact envelope):**
  `identity links are not consulted at ingress in the
  bounded core; external messages are always unlinked
  guests` — carrier: module doc statement updated in the
  same edit + pin-5 behavior proof (linked principal's
  message still low-trust quarantined, author
  `chat:{provider}:{external_user}`, delivery stamped).
  Upstream `ensurePrincipal` link+membership authorization
  (`authorization.ts:115-145` — opened) is NOT ported; no
  linked user ever gains ingress authority this phase.
  Re-entry: ingress-authorization slice (link lookup +
  viewer fence + sponsor guest terms, own contract).
- **Slack connect substrate:** no `chat_actions` table.
  `lastConnectAt` always null in principals list;
  `selfService` always false in preview; confirm stages no
  ephemeral confirmation effect; request-access always 403
  (E23-10). **Divergences loud** vs upstream
  `slack/identity-links.ts` (opened).
- **Resource reconciliation:** no `reconcileProviderResourceRows`,
  no provider inventory fetch, no row creation from setup/
  refresh (opened upstream bodies name it; Rust rows arrive
  only via pin-2(a), tests seed through it). PUT toggles
  existing rows only. Empty list is the honest default.
- **Execution-defaults normalization/access:** upstream
  per-provider normalization + `assertChatExecutionDefaultsAccess`
  (opened) NOT ported; PUT stores defaults JSON verbatim
  after shape validation. `participants` (iMessage) omitted
  from projections. Conversation `resource_id` absent
  (E23-1). Activity `chat.resource_*`/authority notices on
  PUT not emitted (no faked audit).
- **Provider-enabled gate:** `assertIdentityProviderEnabled`
  (experimental-settings rollout — opened) NOT ported;
  confirm/preview/request-access answer purely on token +
  membership (above). Recorded divergence.
- **Composite tenant FKs, providerAccountId link lookup,
  token-in-URL logging:** single-column FKs + scoped
  predicates (pin 1); link-intent principal match on
  `(company,id,provider)` only (E23-2); upstream error
  `code` details dropped (house `{error}` shape).
- **Other-provider ingress + management remainder:**
  discord/microsoft-teams/telegram/imessage-photon ingress
  keeps 422 loud; remaining management routes (setup
  wizards, activity, actions resolve, deliveries replay,
  test/finish, conversations list already present, …) stay
  unregistered 404, no catalog rows (section 6).

Pin 5 — E1 test matrix (binding). Store cases in NEW
`crates/paperclip-db/tests/phase23_store.rs` (L-DB, memory
store style; fixtures via endpoint precedents in
`chat_store.rs` — impl locates exact ops):
(S1) resource roundtrip: create+list ordered label/id,
direct_message row excluded, company-scoped.
(S2) replace netting: enabled flip + defaults write;
foreign id ⇒ loud error, prior rows byte-intact (tx
rollback); enable unavailable ⇒ loud conflict, zero writes;
empty updates ⇒ no-op list.
(S3) principal upsert: insert then re-upsert same key updates
display/handle/is_bot/last_seen, one row; absent account ⇒
`"unknown"` canonical; same external id different company
coexists.
(S4) CHECKs: bogus availability/kind/status raw inserts ⇒
loud CHECK failures.
(S5) link intent: create pending with hash/expiry; re-intent
resets to pending clearing user/confirmed; linked row ⇒
loud conflict; unique `(endpoint,principal)` holds.
(S6) confirm CAS: happy ⇒ linked, hash NULL, confirmed_at
set; second confirm (hash cleared) ⇒ `None`; expired ⇒
caller-visible miss.
(S7) revoke: linked ⇒ revoked, user/hash NULL, revoked_at
set; absent ⇒ `None`. Cascades: endpoint delete ⇒
resources+links gone; principal delete ⇒ links gone,
deliveries `principal_id` NULL (FK SET NULL — impl
verifies FK enforcement in memory store; absent ⇒ BLOCKED
per section 10).
(S8) delivery stamp: `set_chat_delivery_principal` roundtrip
+ wrong-company principal insert ⇒ FK loud failure.
Route cases in NEW
`crates/paperclip-server/tests/routes_chat_foundation.rs`
(oneshot+memory house style; fixture: board user + endpoint
+ seeded resource/principal — impl locates seed ops from
`tests/routes_chat.rs`):
(R1) resources GET empty ⇒ `[]`; seeded two rows + one
direct_message ⇒ 200 ordered, DM excluded, fields exact.
(R2) resources PUT happy: toggle enabled + defaults ⇒ 200
refreshed list persisted; foreign id ⇒ 422 exact string,
zero writes; enable unavailable ⇒ 409 exact string;
malformed/501 entries/unknown key ⇒ 422 zero writes;
assigned-agent actor ⇒ 403, wrong-company ⇒ 404.
(R3) principals GET: seeded principal (no link) ⇒ pending
row shape (`id == principalId`, user fields null,
`lastConnectAt` null); after confirm ⇒ linked row with
user label; GitHub endpoint row carries github fields.
(R4) ingress upsert: Slack fixture message admitted ⇒ one
principal row (key fields exact), delivery `principal_id`
stamped (store read), comment author unchanged; same sender
again ⇒ still one principal, last_seen refreshed.
(R5) links-not-consulted proof: link the sender principal
to a board user (seed via ops), admit another message ⇒
comment still low-trust quarantined stamp (body read),
author still `chat:slack:{user}`, no user attribution in
comment/activity — the pin-4 envelope made observable.
(R6) link-intent: human principal ⇒ 201, token 32..4096
chars, stored hash = sha256hex(token) (store read), expiry
≈1800s; bot principal ⇒ 422 exact string; unknown principal
⇒ 404; re-intent after link ⇒ 409; bad TTL ⇒ 422 zero rows.
(R7) confirm lifecycle: preview (member) ⇒ 200 fields +
no-store header; confirm ⇒ 200 `{ok, endpointId}`, link
`linked`, hash NULL; replay same token ⇒ 409 consumed;
expired token ⇒ 422; non-member ⇒ 403 confirm / 404 preview;
agent actor ⇒ 403; tampered token ⇒ 422/404 per pin 3.
(R8) revoke: DELETE ⇒ 204, link `revoked`, principals list
shows revoked/no user; DELETE again on never-linked ⇒ 404.
(R9) request-access: valid token ⇒ 403 exact string, zero
invite/join_request rows (store counts); bad token ⇒ 422.
(R10) fences: unknown endpoint 404, foreign-company
endpoint 404, unauthenticated 401 on endpoint-scoped reads
— zero writes each.

### 5.2 E2 — heartbeat declarations guard, guard-only (L-SRV; no migration)

**Ship gate: satisfied for the guard-only bound.** Every
primitive exists on landed substrate (section 1); the slice
consults declarations at heartbeat env materialization and
fails closed exactly where upstream fails closed. Writers
stay deferred loud (pin 3). Re-verification duties are
section 10.

Pin 1 — resolver (L-SRV, `services/heartbeat.rs` only).
NEW async helper (name impl-locates house style, e.g.
`resolve_user_secret_env`) called from `run_once`
immediately after `ctx.env = config_env(...)` (`:700` —
opened) and BEFORE run-token insertion. Inputs: store,
provider (`Option<Arc<dyn SecretProvider>>`, pin 2),
`run.company_id`, `agent_id`, `run.responsible_user_id`,
adapter-config `env` object. Behavior per entry, in key
order (BTreeMap — deterministic):
  - String values: already folded by `config_env`; untouched.
  - Loader-injection (`LD_*`/`DYLD_*`) and run-token keys:
    skipped before any parse (today's stripping stands).
  - Object values that parse as
    `{type:"user_secret_ref", key: string, version?: string,
    required?: bool, allowMissingOverride?: bool}` (binding
    shape opened section 1; `required` default true,
    `allowMissingOverride` default false): resolve per
    pin-1a. Malformed `user_secret_ref` objects (missing/
    non-string `key`) count as a required-ref parse failure
    (pin-1a failure surface, code `binding_missing` is NOT
    used for parse failures — error string
    `Invalid user secret binding for env key {KEY}` — impl
    may reword BEFORE L-SRV starts via amendment; default
    stands).
  - All other object values (`plain`, `secret_ref`, unknown
    shapes): skipped exactly as today (**divergence loud**,
    pin 3 — company `secret_ref` env resolution is a
    separate slice; no value is ever invented for them).
Pin-1a resolution (upstream `resolveUserSecretValue` —
opened): `configPath = "env.{KEY}"`, consumer
`(agent, agentId)`, `optional = required==false ||
allowMissingOverride==true` (binding fields only).
  1. Definition by key in company: absent/deleted ⇒
     failure `definition_missing`, message
     `User secret definition not found` (impl-locates the
     house 404 string precedent; optional⇒omit).
  2. `status != "active"` ⇒ failure, message `User secret
     definition is not active` (optional⇒omit).
  3. Responsible user absent/blank ⇒ failure code
     `responsible_user_missing`, message `Responsible user
     is required for user secret resolution` (optional⇒omit).
  4. Declaration `get_user_secret_declaration(company,
     definition_id, "agent", agent_id, configPath)` absent
     ⇒ failure code `binding_missing`, message `User secret
     is not declared for agent:{agentId} at env.{KEY}`
     (optional⇒omit).
  5. Value `get_user_secret_value(company, responsible,
     definition_id)` absent ⇒ failure code
     `user_secret_missing`, message `User secret value is
     not configured` (optional⇒omit).
  6. Selector `version ?? "latest"` ≠ `"latest"` ⇒ failure
     code `version_missing`, message `User secret version
     is not available` (**divergence loud**: pinned-version
     fetch deferred; optional⇒omit — E23-4).
  7. Provider `None` ⇒ failure code `provider_unavailable`,
     message `Secret provider is unavailable`
     (optional⇒omit). Decrypt error ⇒ failure code
     `provider_error` with the provider error string —
     **always fails the run, even when optional** (upstream
     decrypt errors propagate past the optional nulls —
     opened).
  Success ⇒ `ctx.env[KEY] = plaintext`. Every attempt
  (success + each failure class incl. parse failures)
  records ONE best-effort access event via the landed
  funnel: `consumer_type="agent"`, `consumer_id=agent_id`,
  `config_path="env.{KEY}"`, `heartbeat_run_id=run.id`,
  actor agent, `responsible_user_id` from the run,
  `secret_id`/`definition_id` when known else NULL,
  `error_code` per E23-5, `outcome` success/failure. No
  plaintext/ciphertext ever enters an event field.
Failure handling: any required-ref failure ⇒ settle the
claimed run FAILED with the failure message as the run
error (impl locates the `run_once` fail/settle precedent —
the denied-run marker test at `heartbeat.rs:952-1045`
region is the shape proof), return `Err`, and NEVER execute
the adapter. Optional failures omit the env var and the run
proceeds. String-env runs with no `user_secret_ref` entries
are byte-identical to today.

Pin 2 — provider plumbing (L-SRV, `main.rs` + signature).
`run_once` gains a provider parameter
`Option<Arc<dyn SecretProvider>>` (exact placement
impl-locates; sole production caller is the dispatcher —
opened). `main.rs` resolves it ONCE before the spawn loop
via the landed `global_provider(&config)` (`secrets.rs:176`
— opened): `Ok` ⇒ clone the Arc into each spawned task;
`Err` ⇒ log loudly + pass `None` (boot posture unchanged —
routes already init lazily; required refs then fail with
`provider_unavailable`, pin 1a step 7). No other `main.rs`
edit. Tests call the pin-1 helper directly with a test
provider (fixture precedent impl-locates in
`routes_secrets` tests; absent fixture path ⇒ BLOCKED,
section 10) — production `run_once` signature change is
exercised by exactly one run-level test (pin 4 T9).

Pin 3 — stays deferred / N/A loud (never fake success):
- **Route declaration-sync writers** (agent adapter-config
  sync + connection-credential sync): **DEFERRED loud**.
  No route writes declarations; the `0045` sync op remains
  test-seeded only; agent `adapter_config` writes gain no
  declaration side-effect and fake none. Hand-written
  configs therefore declare nothing today — and the guard
  now fails their required refs closed (upstream parity;
  the pairing rationale + re-entry terms are E23-6/E23-7).
  Re-entry: agent-write sync slice (own contract).
- **Company `secret_ref` / `plain` object env, top-level
  adapter-config refs, environment/project/routine env
  surfaces:** deferred unchanged (today's skip stands).
  Guard bound is agent.env `user_secret_ref` only.
- **Resolve-by-name + agent-me runtime:** byte-unchanged
  postures (agents company-scope only / board own
  user-scope — `routes_secrets.rs:887-896` — opened). The
  guard does NOT widen either surface.
- **Pinned versions:** non-`latest` selectors fail per
  pin 1a step 6 (divergence loud). **Low-trust
  `allowedBindingIds` fence, missing-bindings pre-dispatch
  collector, manifest/secretKeys plumbing:** not ported
  (no consumer this phase; resolution feeds `ctx.env`
  only).

Pin 4 — E2 test matrix (binding; inline in
`services/heartbeat.rs` unless noted):
(T1) parse: string/plain/secret_ref/unknown objects skipped
unchanged; `LD_*` key with `user_secret_ref` skipped;
run-token keys skipped.
(T2) happy path: declared ref + active definition + value
⇒ env var = plaintext (test provider), access event
success recorded with consumer/config_path/run ids.
(T3) undeclared required ⇒ `binding_missing` message
verbatim, run-level failure (see T9), event recorded.
(T4) undeclared optional (`required:false` and separately
`allowMissingOverride:true`) ⇒ omitted, no failure.
(T5) responsible missing (run without responsible user):
required ⇒ `responsible_user_missing`; optional ⇒ omitted.
(T6) inactive/missing definition: required fails with
pin-1a step-1/2 strings; optional omits.
(T7) value missing ⇒ `user_secret_missing`; non-latest
version ⇒ `version_missing`; provider None ⇒
`provider_unavailable`; decrypt error ⇒ run fails even
when optional (pin 1a step 7).
(T8) declaration for a DIFFERENT agent / different
configPath ⇒ `binding_missing` (exact tuple match).
(T9) run-level: agent config with required undeclared ref
⇒ adapter never executes (marker-file precedent), run
settled failed with the pin-1a message; same config with
the ref optional ⇒ adapter executes, env var absent.

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane
that cannot honour the envelope reports BLOCKED, never
invents a success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions assign both-halves combined deny reasons (upstream `decisions.ts:476-478`) | executor-first `userReason`-only deny stands (unchanged) | combined-deny alignment in executor (X16-9 carried loud) |
| Skills DELETE tx-serialization window (W15-1) | deferred-tx residual stands for DELETE/snapshot ops (rename-only discharge Phase 20 stands); loud errors, never fake success | tx-serialization substrate (W15-1 carry) |
| Skills lease-window protected parity (W15-4) | bounded fail-closed approximation stands; lease parity **deferred** — needs lease substrate/migration | run-pin/lease substrate slice (W15-4 carry) |
| Lenient cancel unreachable (W15-5) | carried loud unchanged | executor alignment (W15-5 carry) |
| Secrets proposals pg advisory quota lock (upstream `createWithinQuota`) | **DIVERGENCE (loud, Y17-7)**: count-then-insert stands; SQLite serialized writes mitigate. E2 adds no lock | quota-lock substrate (Y17-7 carry) |
| Webhook none mode (D1) | **DEFERRED**: none mode not shipped; existing loud behavior unchanged | webhook none-mode slice (D1 carry) |
| Secrets `secrets:propose` decide gate (upstream `secrets.ts:151-158`) | **DIVERGENCE D1 (loud)**: omitted, no decide faked (Phase-17 posture stands) | access/decide substrate (D1 carry) |
| Chat links at ingress — link+membership authorization (upstream `ensurePrincipal` second half `authorization.ts:115-145`) | **DEFERRED loud (exact)**: `identity links are not consulted at ingress in the bounded core; external messages are always unlinked guests` — principal upserted + delivery stamped, comment stays low-trust guest-authored, no link row read on ingress path | ingress-authorization slice (own contract) |
| Chat Slack connect effects (`chat_actions` slack_connect, confirmation ephemeral, `lastConnectAt`, `selfService`) | **DEFERRED loud**: `lastConnectAt` always null; preview `selfService:false` always; confirm stages no effect; request-access always 403 `This identity link cannot request access` | chat-actions/effects substrate slice (own contract) |
| Chat resource reconciliation + participants + PUT audit/authority notices | **DEFERRED loud**: rows seed via store op only; PUT toggles existing rows, stores defaults verbatim, emits no activity; projections omit `participants` | reconciliation slice (provider inventory substrate, own contract) |
| Chat `conversations.resource_id` (upstream FK SET NULL `:369-371`) | **DEFERRED loud**: column absent in `0047`; conversations never reference resources | resource-aware ingress/reconciliation slice (E23-1) |
| Chat provider-enabled rollout gate (`assertIdentityProviderEnabled`) | **DIVERGENCE (loud)**: not ported; confirm/preview/request-access gate on token + membership only | instance-settings substrate (own contract) |
| Chat composite tenant FKs + account-equality link lookup + error `code` details | **DIVERGENCE (loud)**: single-column FKs + scoped predicates (pin 1); `(company,id,provider)` principal match (E23-2); house `{error}` bodies | parity alignment only if a consumer needs them (recorded, not scheduled) |
| Chat management remainder (setup wizards, OAuth callbacks, activity, actions resolve, deliveries replay, test/finish/status, other-provider ingress) | **ABSENT-FEASIBLE deferred loud**: other-provider ingress 422 loud (`routes_chat.rs` module doc — opened); remainder unregistered 404, no catalog rows | management slices per census (own contracts) |
| Secrets declarations — route sync writers (agent adapter-config `syncAgentAdapterEnvBindings`; connection-credential sync) | **DEFERRED loud (E2 guard-only)**: no route writes declarations; sync op test-seeded only; required hand-written refs now fail closed at heartbeat (upstream parity) | agent-write sync slice (own contract; E23-6 tx posture + E23-7 pairing) |
| Secrets env resolution — company `secret_ref`/`plain` objects, top-level refs, env/project/routine surfaces, pinned versions, low-trust binding fence | **DEFERRED loud**: skipped/failed per section 5.2 pin 3; string env + run-token handling byte-unchanged | env-resolution widening slice (own contract) |
| Skills legacy import (source-columns migration + upsert + policy wiring; URL arm) | **ABSENT-FEASIBLE deferred loud**: unregistered 404, no catalog rows; Phase 24 `0048` candidate (slot follows E1, section 3) | legacy-import slice after owner SSRF decision for URL arm |
| Issues resolve-from-comment (`POST .../interactions/{id}/resolve-from-comment`) | **ABSENT loud 404**: unregistered, no catalog row; `routes_mcp4.rs` untouched (Phase-18–22 posture stands) | Blockers A–D closed: conversation writers + review-policy producer/restriction + run-write revocation + atomic claim tx |
| Postgres live proof `0006`–`0047` | deferred loud (range extends by `0047` only) | owned instance only |

Discharged this phase (not carried): the chat
**foundation tables + eight routes + ingress upsert**
themselves and the heartbeat **guard** — the Phase-22
register rows (management remainder foundation slice;
heartbeat guard D2 row as sequencing-corrected) convert
to E1/E2 closure on landed pins, while their consumer
halves (ingress authorization, Slack effects,
reconciliation, writers) stay above as deferred rows.
Not in this phase and not re-decided here: access Tier
C/OAuth-AS, issues deferred families beyond substrate,
import skills wave + export projects/goals, teams projects
wave, plugin registry, skills legacy import (Phase 24
candidate above) — all stay as registered in
`BACKLOG.md:43` and inventory addenda through section 19.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers
below VERBATIM to
`docs/plans/2026-12-09-phase11-inventory.md` at close-out
(this lane edits ONLY this contract file; the append must
be mechanical, at EOF after section 19). This block becomes
section 20. Reclassification applies per landed slice on
verification, never on merge alone. Lanes never edit this
block.

<!-- BEGIN Phase 23 addendum (verbatim) -->
### 20. Phase 23 addendum (2026-12-09-phase23-contract)

| Slice id | Routes | Phase-23 classification |
|---|---|---|
| chat-channels-management-core — foundation (E1) | 8 new ops on 7 paths (GET+PUT /api/chat-endpoints/{id}/resources; GET /api/chat-endpoints/{id}/principals; POST /api/chat-endpoints/{id}/principals/{principalId}/link-intent; DELETE /api/chat-endpoints/{id}/principals/{principalId}/link; POST /api/chat-identity-links/confirm; POST /api/chat-identity-links/request-access; GET /api/chat-identity-links/preview) | PRESENT DIVERGENT-BOUNDED (0047 chat_endpoint_resources/chat_external_principals/chat_identity_links TEXT mirrors + deliveries.principal_id; resource list excludes direct_message, PUT netting with foreign-id 422 + unavailable-enable 409 verbatim; principals upserted at ingress on (company,provider,account??unknown,external_id) + delivery stamped; link-intent sha256-hex token TTL 300..86400 default 1800, confirm/preview membership-gated with upstream error strings; LINKS NOT CONSULTED AT INGRESS deferred loud — comments stay low-trust guest-authored, no link read on ingress path; Slack chat_actions effects ABSENT (lastConnectAt null, selfService false, request-access registered 403 loud), resource reconciliation + defaults normalization + provider-enabled gate ABSENT-FEASIBLE deferred loud) |
| secrets-widening (remainder) — heartbeat guard (E2) | 0 new | PRESENT DIVERGENT-BOUNDED (agent.env user_secret_ref resolution in run_once on 0045 declarations: definition-active + responsible + declaration tuple + owner value + latest-only decrypt, upstream failure strings/codes verbatim, optional-omits vs required-fails-run, one access event per attempt with widened error_code set; route declaration-sync writers ABSENT-FEASIBLE deferred loud — sync op still test-seeded only (B21-7 stands), company secret_ref/plain env objects + resolve-by-name/agent-me postures unchanged) |
| skills legacy import — slot deferred | 0 new | ABSENT-FEASIBLE deferred loud unchanged (migration slot 0047 follows E1; skills legacy stays Phase 24 candidate 0048 behind owner SSRF decision for the URL arm) |

<!-- END Phase 23 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 23)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1183 tests enumerated, 0
   failed** (`HANDOFF.md:7-9`; Phase-22 review Counts —
   opened; `--list` count reported alongside). Final =
   1183 + new tests (E1 store `phase23_store.rs` S1–S8 +
   E1 route R1–R10 in NEW `routes_chat_foundation.rs` +
   E2 inline T1–T9) − 0 flipped assertions outside section
   8.1's three migration pins (flips change expectations,
   not counts). Zero failures. Known ETXTBSY flakes stay
   isolated-green per HANDOFF (never counted as regressions;
   coordinator reruns isolated before judging).
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies
   fmt at close-out if needed).
4. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions, no
   `Cargo.toml`/`Cargo.lock` edits); `cargo audit` no new
   vulnerabilities.
5. Smokes IF PRESENT (coordinator runs; lanes must not
   break APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py`
   if present at close-out (`HANDOFF.md:16-17` — opened).
   Smoke edits are coordinator-owned, never lane-owned.
6. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound).
7. Migrations: fresh in-memory migrate applies
   `0001`–`0047` in order on SQLite; **exactly one new
   migration file** (`0047_chat_foundation.sql`);
   the three section-8.1 pins flipped, no other pin moves;
   no existing DB touched; no `DATABASE_URL` anywhere.
8. E1/E2 surface gates: catalog grows by exactly the seven
   INT tuples (8 ops) to **276 distinct paths / 361 ops**
   (coordinator recounts distinct path strings + ops by the
   Phase-11 inventory section 1 method — E23-8; any other
   delta = fail); foundation matrix per section 5.1 pin 5
   (resources/principals lists, PUT 422/409 fences,
   link-intent 201/hash, confirm/preview/revoke lifecycle,
   request-access 403 zero-writes, ingress upsert +
   links-not-consulted proof R5); guard matrix per section
   5.2 pin 4 (declared resolves, required-missing fails the
   run without executing, optional omits, event codes);
   workspace star grep stays ZERO (Phase-20 closure carried
   — rerun `SELECT *` + dotted variants as a cheap guard).
9. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only (+
   NEW migration + NEW `phase23_store.rs` + three pin
   files, pin lines only); `routes_chat.rs` by L-SRV only
   (+ NEW `routes_chat_foundation.rs`);
   `services/heartbeat.rs` + `main.rs` by L-SRV only (E2:
   resolver/signature/plumbing, nothing else); server
   `lib.rs` touched by INT only (+7 catalog tuples, nothing
   else); `crates/paperclip-domain/src/lib.rs`, `error.rs`,
   `routes_secrets.rs`, `routes_skills.rs`, `routes_core.rs`,
   `routes_catalog.rs`, `routes_mcp4.rs` untouched; upstream
   tree untouched; each lane's diff confined to its
   section-4 files (plus its NEW/inline test files and
   section 8.1 flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

- **Migration pins: EXACTLY THREE flips (the only
  migration-pin flips allowed).** (1)
  `crates/paperclip-db/tests/store.rs:964`
  `fresh_migrate_applies_0001_through_0046` →
  `fresh_migrate_applies_0001_through_0047`; body count
  `46` → `47`, latest-version probe `0046%`/
  `0046_chat_publications` → `0047%`/`0047_chat_foundation`,
  ledger comment gains the Phase-23 `0047` line (opened
  body — pin lines only). (2)
  `crates/paperclip-db/tests/phase13_store.rs:271`
  `fresh_migrate_applies_0001_through_0046_in_order` →
  `..._through_0047_in_order`; `versions.len()` `46` →
  `47`, new `versions[46] = "0047_chat_foundation"`
  assert (opened body — pin lines only). (3)
  `crates/paperclip-db/tests/phase19_store.rs` (opened):
  second-store premise `0044+0045+0046` →
  `0044+0045+0046+0047` in comments, ledger count `46` →
  `47`, latest assert `0046_chat_publications` →
  `0047_chat_foundation`; fn name and pre-0044
  staged-fail asserts unchanged (Phase-21/22 third-flip
  precedent — pin lines only). If impl-time search finds
  ANY other through-0046 / count-46 / latest-0046
  assertion anywhere, the lane stops and reports BLOCKED
  for an amended flip entry — never flips unlisted.
- **E1 store: ZERO other flips.** NEW row types + NEW ops;
  no existing signature changes. Grep this contract found
  no existing foundation assertions in `routes_chat.rs`
  tests / `chat_store.rs` (no stub expectations to flip —
  foundation routes were unregistered 404 with no test
  pinning them; impl-time grep duty stands: any hit ⇒
  BLOCKED-amendment, never flip unlisted).
- **E1 ingress: ZERO flips.** Principal upsert is additive;
  comment author strings, low-trust stamps, delivery
  dedupe outcomes byte-identical (`finish_admission`
  opened — pin 3 inserts before `create_comment` and
  changes nothing downstream). Existing ingress tests must
  pass unmodified; any expectation on delivery shape that
  breaks is a BLOCKED report, not a flip.
- **E2 heartbeat: ZERO flips.** `config_env` pure behavior
  byte-identical (string fold + strips — existing inline
  tests at `heartbeat.rs:1047-1070` opened, unchanged);
  `run_once` signature gains one parameter (sole caller
  `main.rs` updated in-lane). Existing heartbeat tests
  calling `run_once` helpers keep passing; only NEW T1–T9
  tests are added.
- **No-flip pins:** resolve-by-name/agent-me postures
  unchanged (`routes_secrets.rs:887-896`); publications
  staging strings unchanged (D22-1); catalog existing rows
  byte-unchanged (INT adds tuples, never edits a row);
  runtime secret postures for board/agent actors unchanged.
- Everything else stays green byte-identical. NEW tests
  required: E1 store (`phase23_store.rs`, L-DB), E1 route
  (`routes_chat_foundation.rs`, L-SRV), E2 inline
  (`heartbeat.rs`, L-SRV) per sections 5.1 pin 5, 5.2 pin 4.

## 9. Open decisions (loud; lanes never resolve)

- E23-1 — `principal_id` / `resource_id` column timing
  (pins 1/4): pinned `chat_deliveries.principal_id` lands
  in `0047` and is populated at ingress (truthful writer
  exists day one); `chat_conversations.resource_id` does
  NOT land (no writer — ingress resolves no provider
  resource). Coordinator may rule both-columns-now (schema
  parity, `resource_id` always NULL this phase) BEFORE L-DB
  starts, as a recorded amendment. Default: as pinned.
- E23-2 — Principal upsert key + account canonicalization
  (pins 1b/2d/3): pinned key `(company_id, provider,
  provider_account_id, external_id)` with absent account
  canonicalized to `"unknown"` (upstream `ensurePrincipal`
  — opened); link-intent principal match drops the
  account equality upstream applies with a `""` fallback
  (opened inconsistency). Coordinator may rule strict
  account equality (some null-account endpoints then 404
  on link-intent) before L-SRV starts. Default: as pinned.
- E23-3 — Link token TTL/hash (pin 3): pinned token =
  32-byte `getrandom` URL_SAFE_NO_PAD (43 chars), stored
  = lowercase sha256-hex of the token string, TTL default
  1800s range 300..86400 (validator — opened), single-use
  (hash cleared on confirm/revoke/re-intent). Coordinator
  may reword the confirmationUrl base (absolute public URL)
  before L-SRV starts. Default: as pinned.
- E23-4 — Guard failure surface strings (pin 1a): pinned
  upstream messages verbatim (`binding_missing`,
  `responsible_user_missing`, `user_secret_missing`,
  inactive-definition) in the run error; house `{error}`
  shape has no HTTP surface here (run failure, not a
  response). Parse-failure and step-1/6/7 strings are
  pin-1a defaults. Coordinator may rule code-suffixed run
  errors (`{message} ({code})`) before L-SRV starts.
  Default: message only, code in the access event.
- E23-5 — Access-event codes widening (pin 1a): pinned
  widening of the `error_code` subset with
  `binding_missing`, `responsible_user_missing`,
  `user_secret_missing`, `definition_missing`,
  `provider_unavailable` alongside landed `provider_error`/
  `version_missing` (`0042` TEXT, no CHECK — opened; the
  `services/secrets.rs` funnel doc subset sentence updates
  in-lane). Coordinator may rule success-only recording
  (failures event-less) before L-SRV starts. Default:
  widen + record every attempt.
- E23-6 — Writer tx posture (deferred writers, pin 3):
  pinned default for the FUTURE writers slice: sequential
  (agent write commits, then declaration sync; sync failure
  answers loud 500 with the agent row standing — divergence
  loud vs upstream transactional credential service).
  Coordinator may rule atomic (combined store op: agent
  write + sync in one tx) when contracting that slice.
  No writers code lands this phase either way.
- E23-7 — Pairing + slot (sections 2/3): pinned guard-only
  E2 (writers Phase 24 candidate) and slot `0047`→E1
  (skills legacy Phase 24 `0048` candidate). Coordinator
  may overturn either ONLY by recorded amendment before
  the affected lane starts: writers join E2 on V2 evidence
  (exact files + failure surface + E23-6 ruling); skills
  takes `0047` on V3 + capacity evidence (E1 then drops or
  renumbers by amendment, never mid-lane). Default: as
  pinned.
- E23-8 — Catalog counting (pin 3): pinned ONE merged
  resources tuple `["get","put"]` (house style; OpenAPI
  builder overwrites duplicate path strings — `lib.rs:1837-
  1848` opened), giving 276 distinct paths / 361 ops. This
  corrects the task "+8 → 277/361" arithmetic (+8 is the
  ops delta; distinct paths delta is +7). Coordinator
  recounts by distinct path strings. Coordinator may rule
  split tuples (277 tuple-count) BEFORE INT starts,
  accepting the OpenAPI single-method loss loudly.
  Default: merged, 276/361.
- E23-9 — Foundation gates (pin 3): pinned resources GET +
  principals GET board-or-assigned; resources PUT +
  link-intent + link DELETE board-only; confirm/preview/
  request-access board-with-user-id. Upstream
  `tools:manage_connections` half NOT ported (D22-5
  precedent — no `tool_connections` substrate). Coordinator
  may rule board-only for the two GETs before L-SRV starts.
  Default: as pinned.
- E23-10 — Request-access registration (pin 3): pinned
  registered route answering always-403 `This identity
  link cannot request access` (Phase-14 qualityReview
  registered-loud precedent). Coordinator may instead rule
  the route unregistered (404, catalog −1 op → 276/360)
  before L-SRV starts. Default: registered 403.

Coordinator rulings already recorded and NOT reopened
here: **X16-9 CARRIED loud** — assign both-fail reports
`userReason` only. **W15-1, W15-4, W15-5 CARRIED loud**
(rename-only W15-1 discharge stands).
**Y17-7 CARRIED loud** — quota count-then-insert. **D1
CARRIED loud** in both senses (webhook none mode deferred;
secrets decide omission divergence) — section 6.
**Resolve-from-comment Blockers A–D CARRIED loud** —
section 6. **D22-1..D22-7 RATIFIED as built** (Phase-22
contract section 13 — opened); **B21-1..B21-7 RATIFIED as
shipped** (Phase-21 sections 12–13 — opened); nothing here
reopens declarations mediation, publications staging, or
re-decides B21-6/B21-7 queueing beyond E23-7's recorded
slot/pairing defaults (E1/E2 are those queues maturing).

## 10. Research-lane gaps carried (not hidden)

No VERIFY handoff parts were present in this architect
lane's context (no `ctx` refs, no resolved prior results,
no handoff files supplied), so no V-lane verdict is cited
as evidence. Pins were re-derived from bodies opened in
section 1. Items left open — NOT hidden, NOT waived — are
binding impl-time checks; the coordinator MUST diff this
contract against the three VERIFY results (V1 chat
foundation, V2 heartbeat guard+writers, V3 skills legacy)
before lanes start and amend any mismatch loudly
(amendment is coordinator-owned, recorded before the
affected lane starts):

- V-diff duty (coordinator): compare section 5.1 pins
  against V1 (foundation census — especially any V1-pinned
  narrower trim, exact links-not-consulted envelope, route
  count, or gate ruling contradicting E23-8/E23-9/E23-10),
  V2 (guard+writers boundedness — any V2-pinned exact
  writer file set + failure surface would trigger the
  E23-7 both-halves amendment review), V3 (skills legacy
  slot/capacity claim — any V3-pinned `0047` assignment
  triggers the E23-7 slot amendment review). Any V-pinned
  narrower trim, exact string, route/file name, or
  substrate fact contradicting this contract wins only via
  recorded amendment — lanes never pick silently between
  texts.
- Membership lookup (impl duty): confirm/preview active-
  membership reads are pinned by behavior (upstream
  `companyMemberships` status — opened); L-SRV locates the
  exact store op at build time (Phase-21/22 membership
  precedents expected — impl verifies the `active+user`
  predicate, BLOCKED if absent). Viewer-role confirm
  parity: upstream confirm checks `status === "active"`
  only (no viewer fence — opened); pin follows upstream.
- User labels (impl duty): principals-list
  `paperclipUserLabel/Image` resolve via the store user
  lookup (impl locates; absent user row ⇒ nulls, never a
  faked label).
- Test provider fixture (impl duty): E2 tests need an
  encrypt/decrypt fixture for user-secret values (impl
  locates the `routes_secrets` test-seed precedent —
  temp-home `local_encrypted` or existing test provider);
  no fixture path ⇒ BLOCKED-amendment for a test-only
  provider seam, never a plaintext bypass in prod code.
- Run settle precedent (impl duty): pin-1 required-failure
  settles the claimed run failed (impl locates the
  `run_once` fail path used by denied/gated runs — marker
  test region opened as shape proof `heartbeat.rs:952-
  1045`); if no settle-and-return-Err path exists for
  pre-execution failures, L-SRV reports BLOCKED instead of
  inventing run states.
- FK enforcement (impl duty): S7/S8 cascade + SET NULL
  proofs depend on SQLite FK pragma state in
  `connect_memory` (not opened here; Phase-22 §10 carry).
  L-DB verifies at build time; absent enforcement ⇒
  BLOCKED/amendment (section 5.1 pin 5), never a faked pass.
- ALTER syntax (impl duty): pin-1(d) ADD COLUMN with
  REFERENCES on existing `chat_deliveries` — L-DB verifies
  on the memory store + fresh-migrate count; failure ⇒
  BLOCKED-amendment (fallback: rebuild-table form in a
  Phase-19-style harness, coordinator-amended first).
- Target-line cites: store chat ops cited by grep ranges
  (`lib.rs:22970-23962`, `:8985`, `:9204`, `:9356`, `:9493`),
  registry tail by grep (`lib.rs:204-205`), pin lines by
  opened bodies (section 8.1), deliveries FK by grep
  (`chat_channels.ts:515`), `routes_core.rs` agent-write
  region by grep (`:496-654`), domain
  `responsible_user_id` by grep — owning lanes body-open
  by symbol before editing near them (pins rest on bodies,
  not stale numbers).
- Postgres: `0047` DDL + ALTER argued PG-portable from
  shared DDL only (no live PG run — section 6 deferred
  stands, Phase-22 carry). ADD COLUMN REFERENCES is valid
  in both dialects; PG proof of `0006`–`0047` stays
  owned-instance-only.

No slice above claims evidence it does not cite.

## 11. Amendment protocol (binding until close-out)

Amendments to this contract (E23 resolutions, V-diff
outcomes, ledger or flip changes, any writers/skills
promotion) are **coordinator-owned and recorded loud
before the affected lane starts** — as a dated amendment
block appended to this file (Phase-21 sections 12–13 and
Phase-22 sections 12–13 are the precedents), never as
silent lane edits, never mid-lane improvisation. BLOCKED
triggers (report, stop, await amendment): a second
migration proves necessary; any unlisted through-0046/
count assert surfaces; membership lookup, user-label
lookup, test-provider fixture, or run-settle path
unavailable (section 10); FK enforcement absent for
S7/S8; ALTER form fails; V-lane evidence contradicts any
section-1 substrate claim; any ingress link consultation,
Slack-effect staging, reconciliation fetch, or writer
side-effect tempts itself into existence. At close-out
the coordinator appends the dispositions block (and the
section-7 inventory block at EOF after section 19) in the
same loud style, so the next phase reverses nothing
silently.

## 12. Coordinator amendment (recorded pre-lane, 0.1.25)

No amendment recorded at contract issue. The coordinator
appends E23-1..E23-10 resolutions and V-diff outcomes here
BEFORE the affected lane starts (section 11); an empty
block at lane start means every section-9 default stands.

## 13. Close-out dispositions (coordinator, 0.1.25)

- **E1 PASS post-gap-fix.** 0047 + 12 store ops + 8 routes
  (7 catalog tuples; E23-8 merged resources tuple
  RATIFIED → 276 distinct paths / 361 ops, INT recount
  exact) + ingress principal upsert + delivery stamping;
  links-not-consulted-at-ingress deferred loud as pinned.
  E23-1 deliveries.principal_id-in / conversations.
  resource_id-out RATIFIED; E23-2 unknown-account
  canonicalization RATIFIED (LOW-1 account-equality
  reimposition carried); E23-3 token TTL/hash RATIFIED;
  E23-9 gates RATIFIED (no `tools:manage_connections`
  faked); E23-10 request-access registered-403 RATIFIED.
- **E2 guard-only PASS; writers deferred (E23-7 split
  RATIFIED).** Guard order/messages verbatim, optional-
  omits/required-fails-run, widened codes incl.
  `definition_inactive` + `binding_invalid` RATIFIED
  (E23-5). Route sync writers ABSENT-FEASIBLE deferred
  loud to Phase 24 (E23-6 sequential default stands for
  that slice); hand-written required refs now fail closed.
- **Gap-fix MEDIUMs fixed, mutation-proved:** (1) preview
  `?token=` dropped from request logs via `request_log_uri`
  (+2 unit tests) — INT-ownership-bound breach RATIFIED
  as the minimal correct fix site. (2) Confirm
  different-user cross-endpoint conflict at BOTH layers
  (new `list_linked_identity_links_for_principal` + CAS
  re-check; R11) — pin-2(i) text gap filled, RATIFIED.
- **Review ratifications:** local-implicit board 401 on
  confirm/preview/request-access RATIFIED as built
  (contract-pinned; upstream local-mode divergence loud);
  confirm-replay 422 pin-3 reading RATIFIED; preview
  inactive-endpoint uniform 404 RATIFIED (fail-closed
  extension beyond confirm-only pin).
- **LOWs carried loud:** correctness LOW-1..6 (account
  equality, request-access no-lookup 403, providerAccountLabel
  = account id, expires null→default, guard parse path
  untested + extra codes, unnamed *_external_uq indexes);
  security LOWs (ingress principal squat latent — kind/
  is_bot poisoned for future consulted-links slice;
  principals email fallback to agent actor;
  executionDefaults cross-company projectId verbatim;
  confirm validity oracle upstream-parity; PG advisory
  lock-key mismatch create-vs-confirm; heartbeat raw store
  errors into run.error; optional-ref downgrade parity).
  Gap-fix own observation carried: OTHER token-bearing
  paths (invite GETs, cli-auth poll) still log full URI —
  future log-redaction sweep candidate, out of scope here.
- **DB-lane micro-deviations RATIFIED:** token_hash CAS
  param, company-match Conflict in set_chat_delivery_
  principal, scoped create_link_intent validation, named
  links unique index, plain ORDER BY (PG NULL-ordering
  divergence flagged).
