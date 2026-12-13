# Phase 43 contract — B1 connection-grants substrate: migration 0057 (connection_grants + connection_grant_members) → grant-arm resolution (pinned triples, ownership-validated per-grant minting) → worker grant-pinned rows scannable (DB → SVC; no WIRE lane)

Status: LANDED in checkpoint/0.1.45; corrections in §11. Blocked pins: OAuth refresh DEFERRED BLOCKED (E43-8, three named carriers);
B2 per_user/per_agent auto-selection BLOCKED; B3 agent run credentials BLOCKED (E43-12). Inputs opened here
(bodies, not summaries): upstream `tool-access.ts:716-742` (`gitHubReadGrantAccess`), `:4692-4727`
(`githubReadConnectionIds`/`githubReadGrantIds`/`githubReadHeaders`), `:4729-4880` (`listGitHubRepositories`),
`project-repositories.ts:8-32` (`canBrowseProjectRepositoryGrant`), `tool-gateway.ts:334-344`
(`isConnectionGrantAudienceAllowed`), `skill-source-github-access.ts:42-91` (`candidates()`/`authorized()`),
`connection-credentials.ts:134-180` (ownership validation + resolve), `credential-store.ts:195-208`,
`grant-refresh.ts` full, `refresh-leases.ts:189-318`, schema `tool_access.ts:180-320`; Rust
`skill_github_auth.rs:105-109,288-309,318-443,450-594,600-631` (full seams), `skill_github_http.rs:149-232,439-607`,
`skill_source_worker.rs` binding/due/probe windows, `routes_skill_sources.rs:127-154`,
`skill_publish.rs:611-629` (C-F6 stamp), `paperclip-db/src/lib.rs:34,244-247` (MIGRATIONS tail),
migrations `0052,0054,0056` (full), phase42 contract §8 DDL (`2026-12-09-phase42-contract.md:494-509`).
Research R1–R4 evidence re-verified against the bodies above; where R-text and a body disagree, the body wins
(noted inline). Standing: fake/local fixtures only; zero external network (`127.0.0.1:0` stubs + temp local git
allowed; never bind 3100/10000); `CARGO_HOME=/tmp/pl-cargo-home`, `CARGO_INCREMENTAL=0`; targeted `-p` builds;
each lane runs `cargo clippy -p paperclip-server -p paperclip-db --all-targets -- -D warnings` +
`cargo fmt --check`. No commits inside lanes. Migration number 0057 is RESERVED here; the coordinator confirms
it at landing (if a parallel lane takes it, the grants migration lands as the next free number and §10 records
the deviation — the Phase 42 header rule). HEAD at contract time: `57db38b` checkpoint/0.1.44, migrations
through `0056_skill_import_budgets`.

Landed state reused verbatim (no rework): lazy per-candidate resolution (`resolve_candidate_descriptors` /
`resolve_descriptor` / `scan_with_fallback`, `skill_github_auth.rs:544-767`), `ResolvedReader{connection_id,
grant_id}` already triple-shaped (`:105-109`), `HttpGitHubRead::new_with_shared(..., grant_id, ...)` already
takes a grant id (`skill_github_http.rs:198-218`), publish stamp already carries chosen ids (`skill_publish.rs:
611-629`, Phase 42 C-F6), worker Insert stamp already carries `chosen_grant_id` (`skill_source_worker.rs:790`).
Today a pinned grant yields ZERO descriptors (`skill_github_auth.rs:559-561`, fail-closed Phase 41/42 pin) and
grant-pinned worker rows stamp the reconnect error without provider hits. Phase 43 replaces exactly that arm.

## 1. Migration 0057 — B1 substrate (PINNED)

### E43-1 DDL verbatim (PINNED)

Migration `0057_connection_grants.sql` (number per header rule), house TEXT style (`0052`/`0054`/`0056`
precedents), DDL recorded ready in Phase 42 §8 and re-verified against upstream `tool_access.ts:180-320`:

`connection_grants` — `id TEXT PRIMARY KEY`, `company_id TEXT NOT NULL REFERENCES companies(id) ON DELETE
CASCADE`, `connection_id TEXT NOT NULL` (plain column; membership in the company is enforced by the composite
FK below, exactly upstream), `kind TEXT NOT NULL CHECK(kind IN ('organization','user','agent'))`,
`subject_user_id TEXT`, `subject_agent_id TEXT REFERENCES agents(id) ON DELETE CASCADE`,
`provider_tenant TEXT NOT NULL DEFAULT '{}'`, `credential_secret_refs TEXT NOT NULL DEFAULT '[]'`,
`status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','revoked','expired','needs_reauthorization'))`,
`is_default INTEGER NOT NULL DEFAULT 0 CHECK(is_default IN (0,1))`, `created_by_agent_id TEXT REFERENCES
agents(id) ON DELETE SET NULL`, `created_by_user_id TEXT`, `revoked_at TEXT`, `revoked_by_agent_id TEXT
REFERENCES agents(id) ON DELETE SET NULL`, `revoked_by_user_id TEXT`, `last_used_at TEXT`,
`created_at TEXT NOT NULL`, `updated_at TEXT NOT NULL` (app-stamped RFC3339, no DEFAULT expression — `0056`
precedent; there is no `datetime('now')` default in house style). Table CHECKs verbatim upstream:
subject-XOR per kind (`kind='user'` ⇒ `subject_user_id NOT NULL AND subject_agent_id IS NULL`; `kind='agent'`
⇒ inverse; `kind='organization'` ⇒ both `NULL`), default-org (`is_default=0 OR kind='organization'`).
Composite FK `(company_id, connection_id) REFERENCES tool_connections(company_id, id) ON DELETE CASCADE`
(`tool_connections` carries `UNIQUE(company_id,id)` since `0052`/`0054` — verified). `UNIQUE(company_id, id)`,
`UNIQUE(connection_id, subject_user_id)`, `UNIQUE(connection_id, subject_agent_id)` inline (SQLite NULL-distinct
semantics: multiple NULL-subject org grants per connection coexist — pinned by test, E43-13). Indexes
`(company_id, connection_id)`, `(company_id, subject_user_id)`, `(company_id, subject_agent_id)`; partial
`UNIQUE(connection_id) WHERE is_default=1 AND kind='organization'` (the `0055` partial-index precedent).

`connection_grant_members` — `id TEXT PRIMARY KEY`, `company_id TEXT NOT NULL REFERENCES companies(id) ON
DELETE CASCADE`, `grant_id TEXT NOT NULL`, `subject_type TEXT NOT NULL CHECK(subject_type = 'user')` (upstream
admits ONLY `'user'` — there is no agent audience row this phase or upstream in this table),
`subject_id TEXT NOT NULL`, `created_at TEXT NOT NULL`; composite FK `(company_id, grant_id) REFERENCES
connection_grants(company_id, id) ON DELETE CASCADE`; `UNIQUE(grant_id, subject_type, subject_id)`; index
`(company_id, subject_type, subject_id)`.

Migration mechanics PINNED: file `crates/paperclip-db/migrations/0057_connection_grants.sql` PLUS one
`MIGRATIONS` entry appended after `0056` at `crates/paperclip-db/src/lib.rs:244-247` (the `migrate()` ledger
applies each migration once in its own tx keyed by `schema_migrations.version` TEXT PK, `lib.rs:634-664`).
Leading header in house form: `-- Phase 43 ... DEFERRED LOUD ... PG mirror sealed deferred`. `CREATE TABLE/
INDEX IF NOT EXISTS` for the new tables (new-table precedent `0056`). FKs are live because the pool sets
`PRAGMA foreign_keys=ON` per connection (`lib.rs:604`). No rebuild of any existing table.

### E43-2 Deliberately NOT in this migration (PINNED)

- `connection_grant_delegations` — NOT created. Upstream consults delegations ONLY in gateway autonomous
  agent-run grant selection (non-shared policy, no acting user, agent session → delegated user grant; >1 →
  `409 ambiguous_personal_grant`); it is never read by `gitHubReadGrantAccess`/`githubReadHeaders` (R2 bodies).
  That consumer is B3 (E43-12). Creating an unread table now would repeat the Phase 42 §2 empty-substrate
  error in miniature.
- `external_credential` column + the `credential_source_one_of` / `jsonb_array_length(credential_secret_refs)=0`
  CHECKs — NOT created. `external_credential` is Vercel Connect only (`credentialSource=vercel_connect` branch);
  vault GitHub grants forbid it by the upstream CHECK. `0054:8-11` already deferred `credential_source`/
  `external_credential` on `tool_connections` for the same reason; this migration matches that deferral.
  `jsonb_array_length` is not expressible in SQLite — omitted with the route-layer gate per the `0054:16-20`
  header precedent (JSON-extraction checks deferred to the service layer). If the column is ever added, the
  route layer owns the empty-refs gate.
- No `credential_source` column, no `github{}`/`oauth{}` JSON-shape CHECKs on `provider_tenant` (TEXT verbatim,
  never parsed by the store — `ToolConnectionRow` precedent `lib.rs:7155-7157`), no grant CRUD routes, no
  backfill from `tool_connections.config` (existing shared connections keep working through the legacyShared
  path, E43-5 — zero data migration).

## 2. DB store ops (paperclip-db only; exact list, no others)

All ops `pub async fn ... -> StoreResult<...>` house style. The store is a dumb SQL layer: it never parses
`provider_tenant`/`credential_secret_refs` JSON, never computes stamps, and enforces NO audience/policy logic
(that lives in the auth service, E43-6 — SQL cannot express actor-dependent checks). DB lane alone keeps
`paperclip-db` green; the server crate is red between DB and SVC only if SVC-owned types move — none do here
(store ops are additive; `CandidateDescriptor` is server-side), so DB→SVC is a clean sequence (§8).

### E43-3 Grant reads (PINNED)

Row types mirroring `ToolConnectionRow` house style (TEXT ids verbatim where the column is TEXT):

- `pub struct ConnectionGrantRow { pub id: String, pub company_id: String, pub connection_id: String, pub
  kind: String, pub subject_user_id: Option<String>, pub subject_agent_id: Option<String>, pub
  provider_tenant: String, pub credential_secret_refs: String, pub status: String, pub is_default: bool,
  pub created_by_agent_id: Option<String>, pub created_by_user_id: Option<String>, pub revoked_at:
  Option<String>, pub revoked_by_agent_id: Option<String>, pub revoked_by_user_id: Option<String>,
  pub last_used_at: Option<String>, pub created_at: String, pub updated_at: String }`
- `pub struct ConnectionGrantMemberRow { pub id: String, pub company_id: String, pub grant_id: String, pub
  subject_type: String, pub subject_id: String, pub created_at: String }`

Ops (signatures PINNED; SVC may rename internally but the DB surface is these three):

1. `get_tool_connection_grant_in_company(company_id, connection_id, grant_id: &str) ->
   StoreResult<Option<ConnectionGrantRow>>` — beside `get_tool_connection_in_company` (`lib.rs:11544-11561`).
   SQL fence is part of the op: `WHERE company_id=? AND connection_id=? AND id=? AND status='active'` —
   revoked/expired/`needs_reauthorization`/cross-company/cross-connection rows are `None` in SQL (the §E43-1
   status CHECK domain), so the resolver's pinned arm never sees a non-active grant. This is the ONLY grant
   fetch the pinned resolver arm needs.
2. `list_tool_connection_grants(company_id, connection_id) -> StoreResult<Vec<ConnectionGrantRow>>` — all rows
   for the connection (any status), `ORDER BY created_at ASC, id ASC` (house `list_tool_connections` order,
   `lib.rs:11503-11515`; upstream loads with NO `orderBy` and preserves DB order into candidates — recorded
   equivalence: both preserve insertion order; RS makes it explicit). Consumer this phase: the legacyShared
   determination (E43-5 needs "does ANY grant row exist for this connection, pre-filter") and tests. Status
   filtering is the caller's (upstream filters `status='active'` inside `canBrowseProjectRepositoryGrant`,
   `project-repositories.ts:8-18`, not at load).
3. `list_connection_grant_members(company_id, grant_ids: &[String]) -> StoreResult<Vec<ConnectionGrantMemberRow>>`
   — audience rows for the given grants in one query (`company_id=? AND grant_id IN (...)`, empty input →
   empty vec without SQL). Consumer: org-grant audience evaluation (E43-10). Per-grant single-fetch variants
   are REJECTED (the pinned arm needs members only for an org grant; a future enumeration arm needs them for
   all allowed grants — one batched op serves both).

DELETIONS/UPDATES: NONE. The resolver is read-only — it needs no revoke/update/delete op (revocation writes
belong to a future grant-CRUD surface, §7). The refresh write-back op (`update grant credential_secret_refs +
provider_tenant`) is NOT created because refresh is deferred (E43-8) — creating it now would be an unwired
write path. Store tests mutate `status` via raw UPDATE (the `phase41_store` decoy precedent).

## 3. Resolver grant arm (SVC lane)

### E43-4 Descriptor extension to triples (PINNED)

`CandidateDescriptor::Connection(Uuid)` becomes a struct variant (R3 minimal pin, adopted):

```rust
pub enum CandidateDescriptor {
    Connection { connection_id: Uuid, grant_id: Option<String> },
    Anonymous,
}
```

`grant_id: Option<String>` (not `Uuid`): grants have TEXT PKs (E43-1), and `ResolvedReader.grant_id` /
`HttpGitHubRead.grant_id` are already `Option<String>` (`skill_github_auth.rs:108`, `skill_github_http.rs:149-158`)
— no conversion layer. Add `grant_id(&self) -> Option<&str>` beside `connection_id()` (`:456-463`, semantics
unchanged: `Some(id)` for Connection, `None` for Anonymous). `PartialEq/Eq` derive stays (tests compare
descriptor vecs). Downstream NO-change set (verified bodies): `ResolvedReader`, `HttpGitHubRead` +
`new_with_shared`, `ActiveScanGuard`/`with_scan` permit matching (permits key on limiter+company+caller ONLY,
`skill_github_http.rs:468-472` — grant triples must NOT enter permit identity; the comment at `:432-438` already
pins this), `scan_with_fallback` return triple, `SkillScanFallback`, `resolve_github_readers` eager wrapper
signature (both pin params stay). Mechanical test-constructor updates `Connection(id)` →
`Connection{connection_id: id, grant_id: None}` are in-lane (SVC).

### E43-5 Candidate algorithm (PINNED; verbatim from R1 bodies)

`resolve_candidate_descriptors(store, caller, actor, pinned_connection_id, pinned_grant_id)` keeps its exact
signature (`skill_github_auth.rs:544-550`). Arm order PINNED (each step cites its upstream body):

1. `Actor::None` → `Err(reconnect_error())` (`:551-553`, unchanged).
2. Agent + pinned connection → `Err(ScanError::Unprocessable(PRIVATE_AGENT_MESSAGE))` (`:556-558`, GAP-FIX F6,
   unchanged and FIRST among pin arms — upstream agent `headers()` throws the private message for any pinned
   connection; B3 run credentials would replace this arm, E43-12). Agent + grant-only pin (`pinned_connection_id
   = None`, `pinned_grant_id = Some`) does NOT hit this arm; step 4 yields fail-closed empty for agents (below).
3. Viewer fence (`board_is_viewer`, `:565`, unchanged — `load_authorization_inputs` active+viewer,
   `LocalImplicit`/nil-board pass): pinned (connection Some) → `Err("GitHub access requires an active company
   member.")`; unpinned → `vec![Anonymous]`. The fence precedes the grant arm (upstream
   `gitHubReadGrantAccess` rejects the viewer before any grant evaluation, `tool-access.ts:721-722` modulo the
   `localTrusted` bypass — RS divergence recorded in E43-10: RS `board_is_viewer` already encodes the
   LocalImplicit/nil pass upstream performs via `localTrusted`).
4. PINNED-GRANT ARM (replaces the zero arm `:559-561`, DELETED): when `pinned_grant_id.is_some()`:
   - both pins present → `vec![Connection{connection_id, grant_id: Some(grant)}]` — exactly one descriptor,
     NO `Anonymous` fallback appended (upstream pinned path skips the 403-swallowing enumeration, so an
     ineligible pinned grant propagates 403 with no downgrade; RS maps ineligibility to candidate-local skip at
     resolve time → exhaustion reconnect, E43-6 — same fail-closed outcome, RS error surface; recorded).
   - grant-only pin (no connection) → `Ok(vec![])` fail-closed (a grant id without its connection cannot be
     fenced; upstream `githubReadGrantIds` is always called with a connection id in hand). For agent actors
     this arm is reached only when unpinned-connection (step 2 didn't fire) and yields empty → exhaustion —
     agents never resolve board grants (B3, E43-12).
   - The descriptor is EMITTED without touching grant rows (enumeration stays decrypt-free per Phase 41 lazy
     pin); all grant eligibility (status fence is in SQL op 1; gate/policy/audience/ownership) evaluates at
     `resolve_descriptor` time, candidate-locally.
5. Pinned connection only → `vec![Connection{connection_id, grant_id: None}]` (`:573-575`, unchanged).
6. Agent unpinned → `vec![Anonymous]` (`:562-564`, unchanged; B3).
7. Unpinned board → existing enumeration (`:576-593`, unchanged): `passes_github_gate && credential_policy ==
   'shared'`, `updated_at DESC, id DESC` (matches upstream `githubReadConnectionIds` `desc(updatedAt)`,
   `tool-access.ts:4692-4706` — connection ORDER is newest-first at the access layer too), each row →
   `Connection{id, grant_id: None}`, `Anonymous` appended LAST. Grant triples are NOT emitted unpinned this
   phase (recorded divergence + rationale in E43-12/§10 judgment calls): upstream `candidates()` loops
   `githubReadGrantIds` per connection and would emit default/first grants plus the ambiguous-multi-grant 403
   (`githubReadHeaders`: >1 allowed + no grantId → 403 `'Choose an active GitHub authorization you can use.'`).
   RS has no ambiguous-grant error carrier in the fallback loop and no unpinned-grant consumer yet; the pinned
   population (worker bindings/sources, the rows Phase 42 stamps fail-closed) is the blocked set this phase
   unblocks. `legacyShared` in RS terms is EXACTLY today's unpinned-shared yield: `!grants.length &&
   credentialPolicy==='shared'` (upstream access-fn definition, `tool-access.ts:739`) — a shared connection
   with zero grant rows (op 2 empty) serves `grant_id: None` descriptors; a shared connection WITH any grant row
   serves no shared descriptor, pinned or not (corrected in §11; the first text of this pin said otherwise). The second upstream `legacyShared` definition
   (`listGitHubRepositories`, `tool-access.ts:4801-4804`, with the membership conjunct + viewer-counts-as-member
   divergence) governs only the repository-listing path, which has no RS counterpart (no catalog enumeration
   route) — recorded, not ported.

`rotate_candidate_first` widening PINNED in E43-9 (chosen becomes a `(connection, grant)` pair).

### E43-6 Per-grant header minting at resolve time (PINNED)

`resolve_descriptor` (`:600-631`) Connection arm destructures `{connection_id, grant_id}` and forwards the
grant to `resolve_connection_reader(..., connection_id, grant_id: Option<&str>)` (new trailing param). The
board-only + viewer recheck (`:606-608`, `Ok(None)` skip) is unchanged and precedes any grant fetch.
`resolve_connection_reader` forks AFTER the connection fetch (`get_tool_connection_in_company`, `:327-336`):

- `grant_id = None` → today's path byte-identical (gate + `credential_policy == "shared"`, bindings,
  `select_binding`, fence, decrypt, audit, `build_reader` with `None` grant).
- `grant_id = Some(g)` → grant arm, in this exact order. Steps 1–5 failures are candidate-local
  `Ok(None)` SKIPS: no decrypt, no access event, no error — the grant is silently excluded (upstream swallow
  of `grant_credential_invalid` at `tool-access.ts:732-737` is the ONLY swallowed validation class; RS maps
  the whole eligibility set to skip→exhaustion-reconnect, recorded mapping in §10):
  1. `get_tool_connection_grant_in_company(company, connection, g)` (op 1, SQL `status='active'` fence) →
     `None` ⇒ skip (revoked/expired/needs-re-auth/unknown/cross-company/cross-connection indistinguishable —
     deliberately: no oracle for grant existence across fences).
  2. `passes_github_gate(row)` (`:134-147`) ⇒ skip. (Upstream connection conjuncts: `!connection || !enabled
     || status!=='active' || sourceTemplateKey!=='github'` → 403 at access; RS gate fail is skip — same
     candidate-local posture as today's shared path.)
  3. Kind/policy compatibility (replaces the `== "shared"` conjunct `:334` FOR THIS ARM ONLY), verbatim from
     the upstream candidate filter (`tool-access.ts:725-727`): skip iff
     `grant.kind == 'organization' && row.credential_policy IN ('per_user','per_agent')`. Consequences PINNED:
     org grants resolve under `shared` and `per_user_with_fallback`; user grants resolve under EVERY policy
     (the exclusion conjunct names org only); agent-kind grants pass this step for board actors and are
     excluded at step 4. (B2 auto-selection stays blocked — this is pinned-triple eligibility only, E43-12.)
  4. Audience (`canBrowseProjectRepositoryGrant`, `project-repositories.ts:8-18`, E43-10 for the membership
     derivation): `kind='user'` ⇒ require acting user `Some(u)`, `active_member`, and `grant.subject_user_id
     == u` (audience IGNORED for user grants); `kind='organization'` ⇒ `isConnectionGrantAudienceAllowed`
     (empty audience ⇒ open incl. nil-board; non-empty ⇒ acting user non-null, `active_member`, and in the
     member set); any other kind (`'agent'`) ⇒ skip for board actors (agent-kind grants are consumed only by
     B3 run credentials — no board path exists upstream either: `canBrowse...` returns `false`).
  5. Secret-ref selection: parse `grant.credential_secret_refs` TEXT as JSON in the AUTH service (lenient;
     malformed/non-array ⇒ skip), project each entry through the EXISTING `binding_projection`/
     `select_binding` (`:230-265`) verbatim — first ref in array order with `configPath == 'oauth.access_token'`
     OR matching case-insensitive `authorization|token|api_key` (upstream `find` predicate, `tool-access.ts:730`;
     RS `select_binding` is already the single-pass faithful shape per its GAP-FIX comment). No matching ref ⇒
     skip (upstream access-time silent skip; the stricter header-time 422 `'Reconnect GitHub to read repository
     files.'` has no separate phase in RS's lazy single-pass model — recorded equivalence, §10). No
     `secretId` ⇒ skip.
  6. Ownership validation (port of `connection-credentials.ts:146-153`, assertions verbatim): fetch the secret
     (`get_secret`, unfenced `lib.rs:9492-9501` — caller fences, existing posture) and assert ALL of:
     `grant.company_id == row.company_id` (already SQL-fenced; re-asserted for parity), `grant.connection_id
     == row.id` (SQL-fenced; re-asserted), secret exists with `secret.company_id == caller.company_id`, and
     (kind `'user'` ⇒ `grant.subject_user_id` non-null `AND secret.scope == 'user' AND secret.owner_user_id ==
     subject_user_id AND secret.user_secret_definition_id` non-null; otherwise `secret.scope == 'company'`).
     Any failure ⇒ skip (this is upstream's `422 grant_credential_invalid`, swallowed as exclusion ONLY here;
     upstream THROWS it at execution resolve — RS has no execution-resolve surface separate from candidate
     resolution, so exclusion is the only mapping; recorded). Substrate exists: `company_secrets` (`0003`) +
     `user_secret_definitions` (`0039`) — no new secret tables.
  7. Fence + version + decrypt IDENTICAL to the shared path (`:351-433`): company match; scope match per kind
     (user secrets `scope='user'` — the shared path's `scope=='company'` conjunct is kind-conditional in this
     arm); `deleted_at IS NULL`; `status='active'`; `version_selector == 'latest'` (an absent or null
     `versionSelector` means `latest`, as upstream's `?? "latest"`; any other explicit value ⇒ one
     `version_missing` event + skip, corrected in §11); ONE access event per attempt (see audit pin below);
     `provider.decrypt(company, ciphertext)` — user secrets decrypt through the same injected provider (the
     RS provider is the company master-key substrate; upstream dispatches to `resolveUserSecretValue` by
     definition — SVC verifies the landed RS user-secret decrypt helper at landing and uses it if present,
     else the shared `decrypt` call after the fence; record the pick in §10); decrypt error ⇒
     `Err(provider_abort())` (abort-class, today's posture); `strip_credential_prefix` empty ⇒ failure event +
     skip (`:407-421` GAP-FIX posture).
  8. `build_reader(base_url, Some(value), Some(connection_id), caller, shared, grant_id: Some(g.to_string()))`
     (E43-9) → `HttpGitHubRead` Bearer (`skill_github_http.rs:509`) / git raw token (`:569`) carry the grant
     credential; `ResolvedReader.grant_id = Some(g)` flows to `scan_with_fallback`'s return and the publish
     stamp (E43-9).

Audit pin (grant arm): exactly one `secret_access_events` row per resolve attempt that reaches the fence
(pre-fence skips 1–5 record NOTHING — upstream records no per-candidate event for excluded grants; fence/
version/decrypt/strip outcomes record `success`/`provider_error`/`version_missing` per today's `AuditOutcome`
`:172-186`). The shared `access_event` builder hardcodes company-scope attribution (`:202,207-210` all `None`);
the grant arm needs scope-aware attribution — SVC generalizes the builder with explicit params (no behavior
change for the shared caller): `secret_scope` from the fetched secret; for user-kind grants
`responsible_user_id = subject_user_id`, `credential_subject_type = 'user'`, `credential_subject_id =
subject_user_id`, `credential_owner_user_id = secret.owner_user_id`; for org grants responsible/subject stay
`None` (upstream passes `responsibleUserId: grant.subjectUserId` — null for org grants — and audit detail
beyond that is a GAP-FIX-owned surface; SVC records the exact fields in §10). `consumer_type='tool_connection'`,
`consumer_id=connection_id` unchanged.

### E43-7 401 interaction with the fallback loop (PINNED)

NO token exchange on 401 this phase (refresh deferred, E43-8). The landed denied-retry-once
(`scan_with_fallback`, board+connection re-resolve fresh once, `skill_github_auth.rs:754-761` per R3) applies
to grant descriptors unchanged: a 401 (or 403) denial re-resolves the SAME descriptor once — re-fetching the
grant row and re-decrypting fresh (no caching anywhere in the lazy model) — and a second denial exhausts the
candidate → next candidate or reconnect exhaustion. Probe loops (worker checkCommit, managed import) follow
their existing fallthrough predicate (Phase 41 E41-8 interim, unchanged). Upstream's OTHER 401 path —
gateway MCP dispatch force-refresh → `409 oauth_refreshed_retry_required` WITHOUT replay
(`tool-gateway.ts:8894-8934`) — governs MCP tool dispatch, NOT skill scan (R2: the skill-scan path forwards
caller `forceRefresh` only; `githubReadHeaders` itself never refreshes on 401 except the `github.code`
pre-refresh, E43-8). RS pins the scan-side semantics only; no 409 carrier is introduced. Double-exchange on
retry is impossible this phase (there is no exchange); when refresh lands (Phase 44 head), the re-resolve must
stay idempotent via the expiry gate (recorded forward pin, §10).

## 4. OAuth refresh — DEFERRED BLOCKED (PINNED deferral, fail-closed)

### E43-8 Decision: refresh NOT in Phase 43; stale-token fail-closed pinned by test (PINNED)

Sized honestly from the opened bodies (R2): full refresh = `grant-refresh.ts` 733 lines (two arms: managed
cloud-connector + direct OAuth, lease CAS, secret rotation, ref rebuild, scope provenance, org-grant config
mirroring, reauthorization failure handling) + `refresh-leases.ts` 322 lines (120s JSON lease, 30s poll,
singleFlight map) + `credential-store.ts` 212 lines + the cloud-connector client (UNOPENED — HTTP contract
unknown). That is a phase-sized body set, not an add-on to B1 read resolution. DEFERRED behind three exact
carriers, each named so Phase 44 can open them in order:

1. **PaperclipCloudConnector HTTP carrier** — the managed arm delegates token exchange to
   `currentCloudConnector().refresh({subject, companyId, profile, refreshToken})` (`grant-refresh.ts:172-177`).
   RS has no cloud-connector client and its endpoint/auth/payload contract was NOT opened (R2 unresolved).
   The `github.code` read path refreshes ONLY through this carrier (`tool-access.ts:4720-4722`:
   `connectorProfile === 'github.code'` ⇒ `refreshOAuthGrantCredentials` before ref lookup; managed-profile
   resolution `client-settings.ts:222-248`). Without the carrier, `github.code` refresh cannot be ported —
   not approximated.
2. **Lease/singleFlight substrate** — 120s lease in `provider_tenant.oauth.refreshLease` with CAS updates,
   30s wait/poll (25ms), `oauth_refresh_in_progress`/`oauth_refresh_outcome_unknown`/`oauth_refresh_superseded`
   conflicts, singleFlight per grant (`refresh-leases.ts:189-318`, `grant-refresh.ts:125,313`). Needs a SQLite
   `BEGIN IMMEDIATE` + CAS design (the `0056` worker-tx discipline is the precedent, but the lease-in-JSON +
   poll semantics are new substrate, not a port).
3. **Direct-arm bodies** — `exchangeOAuthToken` (`oauth/client.ts`), `oauthClientForConnection`, and
   `resolveGrantedOauthScopes` scope provenance (`oauth/metadata.ts`) were NOT opened (R2 unresolved), plus
   `syncCredentialBindings`/health notifications. The direct arm also has different gates (expiry ≤ now+60s;
   `!tokenUrl || !provider` ⇒ unchanged) from the managed arm (expiry ≤ now+60min OR 30d rotation; non-finite
   expiry ⇒ unchanged — the non-expiring `ghu_` case).

Fail-closed consequence PINNED (and test-pinned, §9): resolve has NO expiry gate (upstream
`resolveConnectionGrantSecret` serves stale tokens; expiry is handled only by refresh gates / provider 401 —
R2 body). RS mirrors this: an expired `github.code`-shaped grant resolves its stored access token, GitHub
answers 401, E43-7 re-resolves once, exhaustion stamps the reconnect error — never silent success, never a
downgrade to the shared credential. Non-expiring `ghu_` grants work fully on the read arm. Direct-OAuth
(non-`github.code`) GitHub grants likewise read without refresh, matching `githubReadHeaders` which refreshes
only `github.code`. Legacy connection-level refresh (`maybeRefreshOAuthCredentials`, shared path) is equally
deferred — the shared path today does not refresh either (Phase 41 posture, unchanged).

Triggers recorded for Phase 44 (verbatim, bodies opened): managed — `accessTokenExpiresAt <= now+60min`
(`grant-refresh.ts:116-117`), rotation `refreshedAt <= now-30d` with a refresh-token ref (`:104-115`),
non-finite expiry ⇒ never; direct — expiry `<= now+60s` (`:306-311`), null expiry ⇒ never. Rotation persists
new access (and refresh iff returned) secrets + `provider_tenant.oauth` updates under lease CAS + singleFlight;
reauthorization failure drops refs and sets `needs_reauthorization` (`:408-431`). `provider_tenant.github{}`
is written by NEITHER arm (continuity-owned, `github-grant-continuity.ts` — deferred with refresh; the read
path reads NO `github{}` fields, R2).

## 5. Worker + routes consumption (SVC lane; route wire unchanged)

### E43-9 Stamps already carry chosen ids — verified, no publish change (PINNED)

Verified against bodies (no change needed): `skill_publish.rs:611-629` builds `PublishSourceStamp{
connection_id: scan.connection_id, refresh_grant_id: chosen_grant_id}` (Phase 42 C-F6: the scan carries its
chosen connection via `reader.connection_id()`; the grant rides the service input). Worker Insert already
stamps `refresh_grant_id: chosen_grant_id.clone()` (`skill_source_worker.rs:790`); due-source unchanged-stamp
already passes `reader.grant ?? snapshot grant` (E42-13). The ONLY missing link was upstream of the stamp:
`build_reader` hardcodes `grant_id: None` (`skill_github_auth.rs:299,306`). SVC widens `build_reader` with a
`grant_id: Option<String>` param (`new_with_shared` grant arg `:299`; `ResolvedReader.grant_id` `:306`);
callers: grant arm passes `Some(g)` (E43-6 step 8), shared arm passes `None`, Anonymous passes `None`
(`:623-629` unchanged shape). `resolve_connection_reader` gains the trailing `grant_id: Option<&str>` param
(E43-6); its sole prod caller is `resolve_descriptor` (`:609`). `scan_with_fallback` already returns
`(scan, connection_id, grant_id)` — unchanged. `refresh_grant_id` write-back on publish/link/unchanged-stamp
is therefore automatic the moment a grant descriptor serves: stamp = chosen grant; on exhaustion no publish
occurs (grant-pinned rows stamp the reconnect error through the existing N3/N6 paths, lease cleared,
`failure_count+1`, `next_sync_at = retryAt` — Phase 42 E42-5 shape, now reachable only for INELIGIBLE grants).

### E43-10 Rotate/probe widening + routes (PINNED)

Connection-only rotation is ambiguous once two grants share a connection (R3). PINNED widenings (SVC lane owns
both services and the two route-internal call sites; NO route signature or wire shape changes):

- `rotate_candidate_first(descriptors, chosen: Option<(Option<String>, Option<String>)>)` — chosen is the
  `(connection_id, grant_id)` pair the serving reader reported; `Anonymous` chosen = `Some((None, None))`;
  match requires BOTH components equal (connection `None` matches only Anonymous/grant-None descriptors —
  preserving today's `None`-selects-anonymous semantics). No match ⇒ order unchanged (today's posture).
- Worker checkCommit probe (`skill_source_worker.rs` probe loop, `probe_chosen: Option<Option<String>>` →
  `Option<(Option<String>, Option<String>)>`) and its `rotate_candidate_first` call (`:1240-1243`): probe and
  scan must share the IDENTICAL triple (Phase 41 E41-4 parity), now pair-exact.
- Managed import (`routes_skills.rs` `managed_scan` `chosen_first`, probe `probe_chosen`): same widening.
- Routes `resolve_candidates` (`routes_skill_sources.rs:133-154`) KEEPS its signature and its hardcoded
  `pinned_grant = None` (`:150`): no route accepts a grant pin this phase (create pins a connection only;
  managed import is unpinned by design; no stored-source refresh route passes a grant — R3 grep). Because
  `resolve_candidate_descriptors` keeps both pin params, routes compile UNCHANGED. This is the "WIRE-if-needed"
  verdict: NOT needed (§8).

Worker probe permit divergence (R3 observed): the checkCommit probe calls `resolve_descriptor` WITHOUT an
`acquire_attempt` permit (vs routes probes which acquire). With refresh deferred there is no permit-gated
exchange to protect, so the divergence is PINNED AS-IS this phase and recorded for the refresh phase (Phase 44
head: probe refresh must acquire or be permit-gated).

## 6. Audience/membership + B2/B3 blocked pins

### E43-11 Audience derivation (PINNED)

Upstream derivation (`gitHubReadGrantAccess`, `tool-access.ts:716-742`): membership row = active user
membership for `(company, userId)`; viewer rejected unless `localTrusted`;
`activeMember = localTrusted || Boolean(membership)`; audience per grant = member rows' `subjectId`s (no
subject-type/status filter on the members load — the table CHECK restricts `subject_type='user'` anyway);
`canBrowseProjectRepositoryGrant` (`project-repositories.ts:8-18`): status must be `active` (SQL-fenced here,
op 1); user-kind ⇒ `userId && activeMember && subjectUserId === userId` (audience ignored); org-kind ⇒
`isConnectionGrantAudienceAllowed(audience, userId, activeMember)` (`tool-gateway.ts:334-344`): non-null user
without `activeMember` ⇒ false; empty audience ⇒ true (any caller incl. null user); else user must be listed.
RS mapping PINNED (all values from `load_authorization_inputs`, the landed `board_is_viewer` source `:509-522`):

- acting user: `Actor::Board{user_id}` with non-nil id ⇒ `Some(user_id.to_string())`; nil board ⇒ `None`
  (upstream `userId ?? null`); LocalImplicit ⇒ `Some` only when the id is non-nil (trusted local board carries
  a nil or synthetic id in worker projections — E42-10; the nil rule below then applies).
- `active_member`: LocalImplicit ⇒ `true` (`localTrusted` bypass — the whole viewer gate is skipped upstream,
  and `activeMember` is true even with no membership row); nil board ⇒ `false` as a MEMBER, but the nil-user
  org-open rule (empty audience) and the non-null-user hard reject compose to upstream's outcome: nil user +
  empty audience ⇒ allowed; nil user + non-empty audience ⇒ denied; nil user + user-grant ⇒ denied (no subject
  match). Non-nil board ⇒ membership row exists AND `status == 'active'` (any role — the viewer-role reject
  already fired at the fence (E43-5 step 3) for non-trusted board users, so reaching audience evaluation with
  a viewer role implies trusted, matching upstream's `localTrusted` bypass).
- Store failure loading inputs ⇒ `Err(provider_abort())` (fail-closed, never decrypts on uncertainty — the
  `board_is_viewer` posture `:496-497`). SVC loads inputs ONCE per resolve (the viewer recheck in
  `resolve_descriptor` `:606` already loads; the grant arm reuses that load's membership rather than querying
  twice — SVC structures the load to serve both checks; record the shape in §10).

Divergence recorded: upstream `listGitHubRepositories` counts a VIEWER as `activeMember` (no role filter);
the access path (this phase) rejects viewers. RS ports the access path only.

### E43-12 B2/B3 stay BLOCKED — exact fail-closed behavior (PINNED)

- **B2 (`per_user`/`per_agent` policies)**: policy-driven AUTO-selection among grants without a pin stays
  blocked. Concretely: unpinned enumeration emits only `grant_id: None` shared descriptors (E43-5 step 7) —
  a `per_user`/`per_agent` connection yields NO unpinned candidates (existing `credential_policy == 'shared'`
  filter), and an org grant on such a connection is excluded even when pinned (E43-6 step 3 — upstream filter,
  not substrate absence). A USER grant pinned by id on a `per_user` connection DOES resolve (upstream filter
  excludes org-kind only) — that is B1 pinned eligibility, not B2 selection; §9 pins both halves. The upstream
  ambiguous-multi-grant behaviors (`>1 allowed + no grantId` → 403; gateway `409 ambiguous_personal_grant` via
  delegations) have no RS surface and are NOT introduced.
- **B3 (agent run credentials)**: agent actors never resolve board grants. Pinned-connection agent →
  private-run `Err` (E43-5 step 2, F6 precedence over the grant arm); unpinned agent → `Anonymous` only;
  agent-kind grants resolve for NOBODY this phase (board: E43-6 step 4 skip; agent: no run-credential
  resolution exists — `resolveGitHubOperationCredentials` has no RS counterpart). Worker agent setups present
  as BOARD projections (E42-10 `stored_http_actor`): authorize passes with connection+grant (E42-11 source
  arm), then resolve evaluates as board — an agent-KIND grant or a user grant whose subject ≠ the setup's
  board user fails audience → reconnect stamp, zero hits (test-pinned, §9 — authorize-pass ≠ scannable until
  B3). Delegations table NOT created (E43-2) because its only consumer is this B3 arm.

## 7. Non-goals (explicit)

OAuth refresh both arms + lease/singleFlight substrate + cloud-connector client (E43-8, Phase 44 head);
unpinned grant enumeration + ambiguous-multi-grant selection (E43-5 step 7 divergence); `listGitHubRepositories`
catalog path (no RS route); B2 policy auto-selection; B3 agent run credentials + delegations (E43-12); grant
CRUD routes (create/revoke/delete endpoints — `routes_tool_connections.rs` grant surface unported; tests seed
via raw INSERT); `external_credential` + delegations tables (E43-2); `github{}` continuity writes
(`github-grant-continuity.ts`); repository-visibility helper (`github.repositories[]` private flags); gateway
MCP-dispatch grant resolution (`resolveCredentialHeaders` pinned arm, `409` retry-required carrier — MCP
surface untouched); new `decide()` actions; `ScanError` extension (E41-8 blocked stands); publish op changes
(C-F6 stamp reused as-is, E43-9); route wire changes (no grant pin accepted on any route, E43-10); UI; new
dependencies (std + landed serde_json/sqlx/tokio only).

## 8. Lanes (disjoint files, sequenced DB → SVC; WIRE not needed)

- DB (first; `paperclip-db` crate ONLY): NEW `migrations/0057_connection_grants.sql` (E43-1; number per header
  rule), `src/lib.rs` (E43-3 row types confined to the store module + three ops + `MIGRATIONS` entry at
  `:244-247`), NEW `tests/phase43_store.rs` (§9). Additive only — server compiles untouched against it.
- SVC (after DB; `paperclip-server` services + route-internal call sites): `src/services/skill_github_auth.rs`
  (E43-4 descriptor, E43-5 zero-arm deletion + pinned arm, E43-6 grant minting + ownership + audit
  generalization, `build_reader`/`resolve_connection_reader` params, `rotate_candidate_first` pair widening,
  shared fallthrough predicate UNCHANGED), `src/services/skill_source_worker.rs` (E43-10 probe pair widening
  only — flows/stamps unchanged), `src/routes_skills.rs` (E43-10 managed-import pair widening only),
  `src/routes_skill_sources.rs` UNCHANGED (compiles as-is, E43-10), mechanical descriptor-constructor updates
  in `tests/skill_github_auth.rs`, extended resolver matrix + NEW `tests/phase43_grant_e2e.rs` (§9), flipped
  arms in `tests/phase42_worker.rs` (§9). NO `main.rs`, NO `lib.rs` AppState change, NO `skill_publish.rs`
  change, NO `skill_github_http.rs` change (grant id already plumbed).
- WIRE: NONE — pinned verdict (E43-10): no spawn/AppState/route-signature change is required; inventing a WIRE
  lane would be theater. If SVC discovers a signature that forces one, it records the deviation in §10 instead
  of touching `main.rs` silently.
- Reviews after SVC: security + correctness per the standing ladder (mechanical per task, deep at milestone);
  findings fixed at root cause with mutation-proven tests, as Phase 42 §8 records.

## 9. Test plan (per lane; local fixtures only, zero external network)

Fixtures (R4-mirrored, unchanged rigs): `127.0.0.1:0` recording stub (`spawn_stub`/`github_responder`:
`/repos/{owner}/{repo}` → `{id:4242, default_branch:main}`, `/commits/{ref}` → head sha/tree, else 404);
temp-git fixture + PATH shim (`protocol.file.allow=always`); `SCAN_SERIAL` mutex; secrets via injected
`LocalEncryptedProvider::from_master_key` + `provider.encrypt` + `create_secret_wide` (never
`"fake-ciphertext"` for header cases, never `global_provider` in worker tests — the `test_provider` pattern).
Grant seeding PINNED shape (decides R4's open question): grant credential material lives in
`connection_grants.credential_secret_refs` TEXT JSON (`[{secretId, versionSelector:'latest', configPath:
'oauth.access_token'}]` — the upstream `ToolCredentialSecretRef` shape), seeded by raw `sqlx` INSERTs
(`seed_grant`/`seed_grant_member` helpers mirroring `phase42_store` raw-seed style; server tests via
`seed_grant_with_secret` reusing the `wired_connection` encrypt body). Materialized
`company_secret_bindings` rows are the SHARED path's substrate only — grant secrets are NOT seeded as
bindings (`target_id=grant` was the rejected alternative; refs-in-row is the upstream shape and the §8 DDL
column exists for it).

- DB (`tests/phase43_store.rs`, ~10 tests, `run()`/`connect_memory` style of `phase42_store`): migration_0057
  ledger row + defaults (`status='active'`, `is_default=0`, `provider_tenant='{}'`,
  `credential_secret_refs='[]'`); composite FK rejects cross-company `connection_id`; CASCADE deletes
  grants+members on connection delete; subject-XOR CHECK (user-kind without subject, agent-kind with
  `subject_user_id`, org with any subject — all rejected); `is_default` CHECK rejects default user grant;
  partial-unique rejects second default org grant per connection but allows defaults on different
  connections; `UNIQUE(connection,subject_user)` dup rejected while NULL subjects coexist (SQLite
  NULL-distinct, asserted explicitly); member `UNIQUE(grant,type,subject)` dup + `subject_type != 'user'`
  CHECK rejected; member composite FK rejects cross-company `grant_id`; ops scope (cross-company invisible
  on get/list; get returns `None` for revoked/expired/needs-re-auth rows via raw UPDATE; list returns all
  statuses in insertion order).
- SVC unit (`tests/skill_github_auth.rs` extended; 26 today, arms flipped not deleted): FLIP
  `agent_none_and_pinned_grant_arms` valid-grant arm (`:1322-1349`): board + both pins + VALID grant →
  exactly `[Connection{conn, Some(grant)}]`, scan succeeds, stub `Authorization == Bearer <grant-token>`,
  1 access event; negatives KEEP the current body verbatim (revoked/expired/needs-re-auth/unknown/
  cross-company grant → zero descriptors → reconnect `Unprocessable`, zero stub hits, zero access events).
  Agent+pinned+grant KEEPS the private-run message (`:1290-1300`, F6 precedence — PINNED pick: grant arm does
  NOT precede F6). Resolver matrix (new): (a) org default grant + board member → resolves, grant secret (not
  shared secret — BOTH seeded distinct, grant wins); (b) org grant + empty audience + nil-board → resolves;
  empty audience + non-member board user (no membership row) → audience hard-reject → skip, zero hits;
  (c) user grant subject==caller → resolves with caller's token, another user's grant on same connection NOT
  used (two user grants, distinct tokens, stub sees caller's); (d) user grant subject≠caller → skip, zero
  hits/events; (e) user-kind grant pointing at a company-scope secret → ownership skip; company-scope grant
  pointing at user-scope secret → skip (both `grant_credential_invalid` exclusions, zero events);
  (f) user grant whose secret owner ≠ subject → skip; (g) malformed `credential_secret_refs` JSON / no
  `oauth.access_token`-class ref → skip, zero hits; (h) gate-fail connection (disabled/non-github) with valid
  grant → skip (mirrors `gate_and_policy_skip_never_downgrade` rows); (i) policy matrix: org grant under
  `per_user` → skip; user grant under `per_user` → resolves (E43-6 step 3 both halves); same `per_user`
  connection UNPINNED → no candidates (B2 pin); (j) viewer-role member + valid grant → pinned
  `Err` viewer message, unpinned `Anonymous`-only (fence precedes grant arm); (k) agent-kind grant + board
  actor → skip zero hits (B3 pin); (l) expired-token grant (E43-8): stub answers 401 for the stale token →
  exactly one denied-retry (≤2 decrypt events), exhaustion reconnect, NO shared-credential downgrade (shared
  secret seeded distinct; the pinned vec carries no shared descriptor — assert recorded auths are the grant
  token only, never the shared token).
- SVC e2e (NEW `tests/phase43_grant_e2e.rs`, rig copied from `phase41_grant_routes`): true pinned-grant
  happy — member + shared-policy github connection + user grant (subject=member) + grant secret in refs +
  BOTH secrets seeded (shared binding token distinct) → route refresh or `tick_once` with stub+shim →
  CREATED/ready, EVERY stub `Authorization == Bearer <grant-token>` (never the shared token), probe+scan share
  the triple (pair-rotate), published row `refresh_grant_id == grant.id AND connection_id == conn`, entries
  ≥1, `secret_access_events == 1` (consumer `tool_connection`, subject fields per E43-6 audit pin).
- SVC worker (`tests/phase42_worker.rs` extended; 17 today): FLIP `grant_pinned_binding_and_source_
  fail_closed_without_provider_hits` (`:908-970`) into succeed-with-valid-grants (seed valid grants for both
  rows' pins): `imported=1/checked=1`, binding ready + lease NULL, source published (revision+1 or unchanged
  fast-path stamp keeps the grant), stamp connection+grant = pins, stub hits >0 all grant Bearer, 1 access
  event per row arm; KEEP a renamed revoked-grant twin asserting the CURRENT body byte-for-byte (reconnect
  stamp, lease NULL, failure+1, zero hits, no publish). Sibling to `due_agent_setup_without_grant_denied_at_
  authorize` (`:1103-1130`, UNCHANGED — still denies at authorize): agent source + connection + agent-KIND
  valid grant → authorize PASSES, resolve fails closed (board-projection audience: agent-kind ⇒ skip) →
  N6 reconnect stamp, zero hits (E43-12 pin: authorize-pass ≠ scannable until B3).
- MUST STAY GREEN untouched (R4 counts): `phase41_grant_routes` 7/7 (incl. `create_pinned_...` asserting
  `refresh_grant_id IS NULL` `:566-573` — shared, no-grant-pin = legacyShared regression), `phase41_store` 2,
  `phase42_store` 21, `phase42_worker` non-flipped 16 arms, `skill_github_auth` unpinned
  newest-first-anonymous-last + gate/policy-skip rows (the `per_user` row stays skipped UNPINNED), managed
  import + pinned-secret happy path asserting stamp grant `None` (`phase42_worker :663` — connection-only pin,
  grant-None descriptor). Every lane: `CARGO_HOME=/tmp/pl-cargo-home CARGO_INCREMENTAL=0 cargo clippy -p
  paperclip-server -p paperclip-db --all-targets -- -D warnings` + `cargo fmt --check`; targeted `-p` tests
  only. Enumeration/catalog unchanged (no route added).

## 10. Close-out (landed in checkpoint/0.1.45)

- **DB:** migration 0057 as reserved. Operations: `get_tool_connection_grant_in_company`,
  `get_tool_connection_grant_with_audience`, `list_tool_connection_grants`, `list_connection_grant_members`,
  `is_user_secret_declared`.
- **SVC:** descriptor triples, the pinned-grant arm, ownership and audience checks, pair rotation, and
  grant-pinned worker rows that scan. No new route; the catalog is unchanged.
- **Reviews, gates and numbers:** `docs/reviews/2026-12-09-phase43-review.md`.
- **Deviations as landed:** unpinned grant enumeration deferred (E43-5 step 7); access-time skip instead of the
  header-time 422 (E43-6 step 5); ownership failure excludes instead of throwing (E43-6 step 6); user secrets
  decrypt through the one injected provider after the definition and declaration checks (E43-6 step 7); audit
  fields generalized (E43-6); one inputs load per resolve (E43-11); worker probe permit (E43-10); second
  `legacyShared` definition not ported (E43-5 step 7). Numbered secret versions are refused even when the number
  is the current version, because this port keeps no version history.
- **Still blocked:** OAuth refresh carriers (1) to (3) (E43-8), B2 auto-selection, B3 run credentials, the E41-8
  status carrier, E42-11 403-deactivation.

## 11. Corrections from the Phase 43 reviews

These replace the pins above where they differ.

1. **User grants need a declared, active definition.** Upstream resolves a personal grant through
   `resolveUserSecretValue`. The port now requires a live `active` definition and a declaration for exactly
   (company, definition, `tool_connection`, connection, config path), and a value that is not deleted. A refusal
   happens before decryption and records no access event. `required: false` changes nothing: upstream returns null
   and `resolveConnectionGrantSecret` then refuses.
2. **Membership has no administrator exception.** Upstream `gitHubReadGrantAccess` (`tool-access.ts:721-722`)
   requires an active, non-viewer membership for everyone except the trusted local board. An instance
   administrator who is not a member gets anonymous reads when unpinned and a refusal when pinned.
3. **Explicit version selectors fail closed.** Only absent or null means `latest`. A number, a string other than
   `latest`, or any other JSON type records one `version_missing` event and never decrypts.
4. **The grant and its audience are one read.** No audience rows means "open to every member", so a grant deleted
   between two reads could look open. One statement returns both.
5. **A grant id without a connection id is refused first**, for every actor, before the viewer check.
6. **Publishing and linking a project import are one transaction.** The binding's lease token, `active` flag and
   expiry are checked in the transaction that inserts the source, so a replaced, expired or deactivated claim
   publishes nothing.
7. **Re-import uses upstream's permissions.** Saving the selection on an existing source needs `skills.edit`,
   rewriting an installed skill needs `skills.update`, and a new skill needs `skills.import`. A source whose stored
   repository id differs from the scanned one is refused inside the publish transaction.
8. **Company sources re-check who set them up.** A refresh stops when the stored user is missing or no longer an
   active member, or the stored agent is missing, terminated or from another company.

Next on this substrate, after Phase 44 (issue tree control): OAuth grant refresh. (1) open the PaperclipCloudConnector HTTP contract
(`refresh({subject, companyId, profile, refreshToken})` endpoint/auth/payload) and port the managed arm incl.
the `github.code` pre-refresh gate (`tool-access.ts:4720-4722`); (2) SQLite lease/singleFlight substrate
(120s `provider_tenant.oauth.refreshLease` CAS + 30s poll, `BEGIN IMMEDIATE` precedent `0056`) + grant
write-back op (`credential_secret_refs` + `provider_tenant.oauth` rotation, refs rebuilt dropping superseded
access/refresh refs); (3) direct-arm bodies (`exchangeOAuthToken`, scope provenance, binding sync) + legacy
`maybeRefreshOAuthCredentials`; (4) worker probe permit gating for refresh (E43-10 divergence) + retry-once
idempotence via expiry gates (E43-7 forward pin); (5) reauthorization-failure path (`needs_reauthorization`
status writes already representable — op 1's SQL fence then hides the grant exactly as upstream).
Unpinned grant enumeration + ambiguous-selection (E43-5 step 7) and grant CRUD routes (§7) queue behind
refresh unless the owner reprioritizes.



