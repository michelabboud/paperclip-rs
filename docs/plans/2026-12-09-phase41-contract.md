# Phase 41 contract — per-connection grant resolution: trait company/caller channel (E40-13 unblock), grant-scoped credential resolution + reader selection, wire `connectionId` company-scoping (DB → SVC → GLUE)

Status: PINNED for implementation. Blocked pins: E41-10 grant substrate + per-user/per-agent
policy resolution + agent run credentials (fail-closed interim); E41-15 worker swap-in
DEFERRED to Phase 42 head (exact missing ops there). Inputs opened: research results 1–4
(upstream `skill-source-github-access.ts:1-146` re-opened here; `tool-access.ts:716-742,
4692-4727`, `credential-access.ts:182-325`, `skill-source-sync.ts`, `skill-sources.ts:222-354`,
`skill-source-retry.ts:2-9`, `github-operation-credentials.ts`, `git-credentials.ts` per R1/R2);
Rust `skill_scan.rs:43-64,119-160,229-268,387-414,1419-1513`, `skill_github_http.rs:45-48,
67-120,445-505`, `skill_source_worker.rs:68-164`, `authorization.rs:50-101`,
`skill_publish.rs:117-145`, `auth.rs:82-118`, `lib.rs:64-107`, `main.rs:134-143`,
`routes_skill_sources.rs:719-883`, `routes_skills.rs:3001-3305` (per R3),
`paperclip-db/lib.rs:7145-7168,7394-7410,9353-9362,11364-11397,22782-22797`, migrations
`0052:12`, `0054:58-59`. Standing: fake/local fixtures only; zero external network
(`127.0.0.1:0` stubs + temp local git allowed; never bind 3100/10000);
`CARGO_HOME=/tmp/pl-cargo-home`, `CARGO_INCREMENTAL=0`; targeted `-p` only; each lane runs
`cargo clippy -p paperclip-server -p paperclip-db --all-targets -- -D warnings` +
`cargo fmt --check`. No commit inside lanes.

Substrate already landed (DL-A..DL-D, reused verbatim): `GitHubRead`/`GitSkillSnapshot`/
`SkillAudit` + pure limiter `acquire(company_id, caller_id)` (`skill_scan.rs:137-160,
1419-1464`); `ScanOptions`/`OpenSnapshotInput` carry NO company/caller (`:120-124,398-403`);
`HttpGitHubRead` deployment-token singleton, sentinel keys (`skill_github_http.rs:47-48,
67-73,115-120`); `AppState.skill_scan` slot from `PAPERCLIP_GITHUB_*` config (`lib.rs:74,
93-97`); `SkillScanReaders::deferred()` for tests (`skill_scan.rs:237-242`); publish tx
lease guard (R2); link-only worker (`skill_source_worker.rs:68,153`). Phase 41 changes the
reader-construction channel + adds credential resolution; NO scan-core/publish/worker change.

## 1. Trait company/caller channel + limiter keys

### E41-1 Channel shape: bind at reader construction, no trait signature change (PINNED)

Bound into a per-operation `HttpGitHubRead` at construction — NOT via `ScanOptions`
(`:398-403`), `OpenSnapshotInput`, or a `with_scan` signature change (`:154-159`). Rejected
(R3 seam A): trait-breaking for `DeferredGitHubRead` (`:249-268`), `FakeGitHubRead` (R3),
`HttpGitHubRead`, zero gain — `scan_github_skills` (`:1470-1478`) already wraps in
`with_scan`; options are the wrong identity carrier (fallback clone `:1495-1498`). Pinned
(R3 seam B, verified live): stored fields `limiter_company_id`, `limiter_caller_id`,
`connection_id: Option<String>`, `grant_id: Option<String>`; getters return stored values
(defaults `None` `:148-153` stay for other impls); `with_scan` + standalone `open_snapshot`
acquire with stored keys; `api_path`/`open_snapshot` signatures unchanged; scan-core stamp
(R3 `:1709`→`:367`) then stamps the RESOLVED connection, no scan-core edit. Caveat
(accepted): `active_permit` (`skill_github_http.rs:72,450-453,478-492`) serializes per
INSTANCE; per-operation instances make the SHARED limiter (E41-2) the concurrency bound —
upstream shape (singleton limiter, per-reader lease, `:10,120-126`).

### E41-2 Shared client + limiter; sentinel retirement (PINNED)

New `pub fn new_with_shared(base_url, token, connection_id, grant_id, limiter_company_id,
limiter_caller_id, shared: SharedGitHubDeps) -> Self` with `pub struct SharedGitHubDeps {
pub client: reqwest::Client, pub limiter: Arc<SkillSourceScanLimiter<LimiterClock>> }`
built ONCE by `production_skill_scan_readers` (`:497-505`) and cloned per-operation —
`new()` (`:91-113`) builds fresh Client+limiter per call (confirmed `:100-112`), which would
fragment counts per request (R3). Factory gains a sibling returning the deps (name SVC's
choice, recorded; slot type `SkillScanReaders{github,audit}` `:229-232` UNCHANGED — a new
field breaks struct-literal test sites, R3). Sentinels (`:47-48`) + `acquire_sentinel`
(`:115-120`) REMOVED: legacy `new()` delegates with keys `("", "board:deployment")`, empty
ids, OWN fresh deps (slot/tests only). Rationale: upstream fallback `board:{userId ??
source}` (`:119`); singleton has no user → `board:deployment` honest bucket; empty company
bucket never binds first (caps 2/60 vs 1/30, `skill_scan.rs:1430-1433`) — same effective
caps, no fake company in any key. Resolved readers NEVER use empty-company keys.
`OwnedPermitSnapshot`/`ActiveScanGuard` (`:301-388` per R3) as-is.

### E41-3 True limiter keys per company + caller (PINNED)

`limiter_company_id` = the company UUID string (route path company). `limiter_caller_id` =
upstream `:119` verbatim: `agent:{agent_id}` for `Actor::Agent`, else
`board:{user_id}` for a session board user, else `board:{source}` (source strings per
`auth.rs` `BoardSource`, e.g. `local-board` precedent `skill_publish.rs:126-130`:
`Uuid::nil()` user → `board:local-board` shape — SVC lane pins the exact source spelling
from `BoardSource::as_str`, `auth.rs:75-77` window, and records it). Derivation helper lives
in the resolver service (E41-11), shared by routes; worker derivation is Phase 42 (E41-15).
Anonymous candidate readers carry the SAME keys (upstream wraps the whole `authorized` op
incl. anonymous fallthrough in `withScan`, `:56-91,121-126` — limiter is actor-keyed, not
credential-keyed). Standalone `open_snapshot` without `with_scan` acquires under the same
stored keys (upstream `:127-142` owns-lease arm). Test discharge in §7 (two companies do not
block each other; two callers in one company serialize at caller cap 1).

### E41-4 Probe parity (PINNED)

Every `api_path` probe a route makes for a scan (managed-import ref-probe loop,
`routes_skills.rs:3076-3080` per R3) MUST go through the SAME per-operation reader as the
scan that follows. Upstream probes ride the authorized reader (`skill-source-github-access.ts:92-118`);
a slot-reader probe would diverge token source between probe and scan (R3 unresolved, called
out here as pinned duty). Probe outcomes never fall through candidates (E41-8 fallthrough
wraps the SCAN operation; the probe is pre-scan route logic and its errors keep today's
mapping).

## 2. Credential resolution (board shared path; grants substrate BLOCKED)

### E41-5 DB lane op list — EXACT, two new read ops, no migration (PINNED)

New ops in `paperclip-db` (signatures pinned; house `StoreResult` style):

1. `pub async fn get_tool_connection_in_company(&self, company_id: Uuid, id: Uuid) ->
   StoreResult<Option<ToolConnectionRow>>` — `WHERE company_id = ? AND id = ?`, explicit
   `TOOL_CONNECTION_COLUMNS` (`lib.rs:7172-7176`). Existing `get_tool_connection_by_id`
   (`:11383-11397`, id-only, NOT company-scoped — verified) stays untouched for its current
   callers; the resolver MUST NOT use it (a cross-company id would otherwise resolve).
2. `pub async fn list_tool_connection_secret_bindings(&self, company_id: Uuid,
   connection_id: Uuid) -> StoreResult<Vec<Value>>` — mirrors `list_secret_bindings`
   (`:22782-22797`, returns `Vec<Value>` via `secret_binding_from`) but selected by target:
   `WHERE company_id = ? AND target_type = 'tool_connection' AND target_id = ? ORDER BY
   created_at DESC, id DESC`. No `list_tool_connection_bindings` exists today (R3, verified
   by search window); `list_secret_bindings` is secret-keyed and cannot enumerate a
   connection's refs.

No migration (through 0055). Reused verbatim, no others added: `list_tool_connections`
(`:11364-11376`, E41-6), `get_secret(id)` (`:9353-9362`, id-only incl. soft-deleted — service
fences `company_id` + `deleted_at IS NULL`, E41-7; precedent `routes_secrets.rs:353-368`
per R3), `record_secret_access_event` (`lib.rs:22832` per R3), server funnel
`global_provider`/`SecretProvider::decrypt(company_id, ciphertext)` (AAD=company,
`secrets.rs:59-197` per R3; Store never decrypts). `apply_connection_credential_bindings`
(`:11062`) is write-time only, NOT called by the resolver.

### E41-6 Candidate enumeration (PINNED, board only)

Mirrors `skill-source-github-access.ts:42-55` + `tool-access.ts:4692-4711` (R1 evidence (1),
re-opened `:42-55` here), restricted to what the landed substrate can answer:

- Pinned `connectionId` present (wire create, managed import): candidate ids = `[pinned]`
  ONLY (upstream `:44`). The pinned connection MUST pass the company fence (E41-5 op 1) and
  the GitHub-connection gate below, else resolution fails closed BEFORE any scan (E41-12) —
  upstream `gitHubReadGrantAccess` 403s a wrong-company/disabled/non-github connection
  (`tool-access.ts:717-720` per R1).
- Unpinned board: `list_tool_connections`, resolver re-sorts `updated_at` DESC (id DESC
  tiebreak; RS list is `created_at ASC`, `lib.rs:11370` — no DB order change), gate-filtered.
  Upstream keeps only `gitHubReadGrantAccess`-passing ids, skips ONLY 403s (`:4700-4703`
  per R1); RS: gate/resolution failure skips to next candidate (E41-8), decrypt/provider
  errors surface, never skip.
- GitHub gate (`ToolConnectionRow` `:7145-7168`): `enabled`, `status == "active"`, `config`
  JSON `sourceTemplateKey == "github"` (upstream `:4696` per R1; RS `config` verbatim TEXT,
  lenient parse — malformed/missing = gate FAIL skip, never panic). `transport`/`purpose`
  NOT gated (upstream doesn't on this path; recorded).
- Grants per connection: none exist (E41-10) → exactly one candidate `{connectionId,
  grantId: null}` iff `credential_policy == "shared"` (`0054:58-59`, `:7156`). Upstream
  legacyShared = zero grants && shared, no fallback if grants ineligible (`:739-740` per
  R1) — vacuous here by construction (recorded).
- Anonymous candidate `{connectionId: null}` appended LAST only when unpinned (upstream
  `:53`). Pinned requests NEVER fall back to anonymous or to the deployment token silently:
  upstream pinned board candidates are exactly `[pinned]` (`:44`) and agent pinned fail-closed
  is `:25,35`; RS pinned failure surfaces the reconnect 403 (E41-8 exhaustion arm).

### E41-7 Secret selection, decrypt, audit (PINNED)

Convention (pinned — free-form today, `lib.rs:6892-6902` per R3): refs come from
MATERIALIZED bindings (E41-5 op 2; `secret_id`/`config_path`/`version_selector`, `:22788`
columns), NOT re-parsing `credential_refs` JSON — bindings are the write-time
materialization carrying normalized `config_path` (`:11062-11352` per R3). First hit wins
(mirrors R1 (2) `tool-access.ts:4723`):

1. binding with `config_path == "oauth.access_token"` (upstream managed-OAuth exact path,
   `git-credentials.ts:605` per R1; also the `resolveCredentialHeaders` Bearer fallback key,
   `credential-access.ts:290-305` per R1);
2. binding whose `config_path` matches case-insensitive `authorization|token|api_key`
   (upstream grant-ref regex, `:4723` per R1) — placement is not stored on RS bindings, so
   the header-placement filter upstream applies to `credentialRefs` (`credential-access.ts:235-236`
   per R1) is vacuous here (recorded divergence);
3. no binding matches → credential resolution FAILS for this candidate (fallthrough-eligible,
   E41-8; upstream 422-on-grant-path `:4724` per R1 — RS keeps it candidate-local, see E41-8).

Value resolution per selected binding: `get_secret(secret_id)` → fence
(`company_id` match && `deleted_at IS NULL`, E41-5) → `global_provider.decrypt(company_id,
ciphertext)`. `version_selector` other than `'latest'` is NOT decryptable today
(`plugin_host.rs:780-791` deviation, R3): such a binding fails candidate resolution
(fallthrough-eligible) — recorded, not silently decrypted at latest. Plaintext use: strip an
existing `Bearer `/`token ` prefix (case-insensitive), reject empty/whitespace (candidate
resolution failure), reader token = `Bearer <value>` for HTTP and raw value for git snapshot
(same plaintext serves both, `skill_github_http.rs:463` + `skill_git_snapshot.rs:993-997`
per R3). EVERY decrypt attempt records ONE `secret_access_events` row via the existing
funnel with `consumer_type = "tool_connection"` (new value; field + `NewSecretAccessEvent`
at `lib.rs:6581-6602` per R3), `consumer_id` = connection id, `config_path` = selected
binding's path, fixed error-code subset only (`provider_error` / `version_missing` precedents,
`secrets.rs:183-197` per R3); plaintext/ciphertext NEVER in event fields, logs, or errors.
Fence failure (wrong company / soft-deleted) records an event with the fixed subset and
fails the candidate — it MUST NOT decrypt.

### E41-8 Fallthrough + force-refresh (PINNED interim predicate; faithful status BLOCKED)

Candidate loop wraps the whole scan operation (upstream `authorized()` `:56-91`, re-opened
here): `chosen` (connection/grant actually used) is set ONLY on success (`:76`), and the
scan stamp reads `chosen` (E41-14). Next candidate iff credential resolution failed for the
current candidate OR the operation error is fallthrough-class; abort never falls through
(`:57,64-66,79,86`). Exhaustion → last error, else 403 reconnect ("Reconnect an active
GitHub authorization to read this repository.", `:90` verbatim) as `ScanError::Unprocessable`.

RS has NO provider-status carrier: `ScanError` (`skill_scan.rs:43-64`, re-opened) is
`Unprocessable(String)` / `NotFound` / `TooManyRequests` / `Provider` / `Cancelled` / … with
no `details.status` (upstream `providerStatus` `:13-15`). Faithful status-keyed fallthrough
is therefore BLOCKED on a `ScanError` status extension (missing fact: whether DL-A's
variant+message assertions, `:40-41`, permit adding a status field — SVC lane MUST NOT
change `ScanError` this phase). PINNED interim predicate, keyed on (variant, message) using
the `skill_github_http.rs` consts (`:35-43`) and E40-12 git-snapshot messages:

| RS outcome | upstream status | verdict |
|---|---|---|
| credential resolution failed (pre-scan) | — | next candidate |
| `NotFound(_)` | 404 | next candidate |
| `Unprocessable(MSG_DENIED)` | 401 or 403 (collapsed, E40-4) | next candidate; force-refresh arm below |
| `Unprocessable(MSG_REF_UNAVAILABLE)` / 422 generic | 422 | ABORT (throw) |
| `TooManyRequests{..}` | 429 / limited 403 | ABORT (throw) |
| `Unprocessable` other / `Provider` | 5xx / transport (non-status) | ABORT (throw) |
| `Cancelled` | abort signal | ABORT always |

(Upstream table: `:80-88` — next iff `!operationStarted || status ∈ [401,403,404]`; 429/422/5xx
abort; tests `skill-source-github-access.test.ts:146-174` per R1.) Recorded divergences:
(i) RS collapses 401+403 into the denied message (E40-4), so the force-refresh trigger below
fires on 403s too where upstream checks `status === 401` exactly (`:73`); (ii) git-snapshot
denials carry the same denied text (E40-12) and fall through identically — matching upstream,
where snapshot reads ride `authorized()` (`:131-136`).

Force-refresh (PINNED, narrow): exactly once per candidate, on the denied arm, ONLY when
actor is board AND candidate `connectionId` is non-null: re-resolve credentials with
`force = true` and retry the operation once (upstream `:71-75`). There is no OAuth refresh
substrate in RS (E41-10), and upstream's legacy branch ignores `force`
(`tool-access.ts:4716-4717` per R1 — retry re-resolves the secret). RS pinned behavior is
therefore: re-run E41-7 selection+decrypt fresh (new access event row), no token-endpoint
call. Agent and anonymous candidates NEVER force-refresh (upstream `:73`, confirmed).

### E41-9 Agent actors: fail-closed (PINNED interim; run credentials BLOCKED)

`Actor::Agent{agent_id, company_id, run_id: Option<Uuid>, ..}` (`auth.rs:102-116`, re-opened:
`run_id` is `Some` ONLY via the verified run-token path, `:106-110`). Upstream agent arm
(`:23-37`): missing run/agent/company mismatch → pinned ? 403
"Private GitHub skills require an authenticated agent run." : anonymous `{}`; valid run →
`resolveGitHubOperationCredentials` (trust gate, installation-scoped selection, refresh —
`github-operation-credentials.ts:183-194,656-706`, `git-credentials.ts:373-610` per R1) with
NO candidate enumeration, NO 401 force-refresh, and NO company-secret/deployment fallback.

RS has no run-credential resolver (no trust-gate/installation substrate opened). PINNED
interim, mirroring upstream's fail-closed shape exactly:

- Agent + pinned `connectionId`, OR agent without `run_id`: if pinned → resolution fails
  closed with the upstream 403 message verbatim BEFORE any credential read or scan; if
  unpinned → anonymous candidate only.
- Agent + `run_id` present + unpinned: anonymous only (run credentials BLOCKED, B3). NEVER
  board grant / company secret / deployment token for agents (upstream `:182` per R1, adopted).
- Agent candidate enumeration is always the single `[pinned]` or `[anonymous]` (upstream
  `:43` non-board early return, re-opened). Board grant audiences exclude agent-kind grants
  entirely upstream (`tool-access.ts:716-742` per R1) — vacuous until E41-10, recorded.

`Actor::None` never reaches the resolver (route auth rejects first); if handed one, SVC
returns the 403 reconnect exhaustion error, never anonymous-with-board-keys.

### E41-10 Grant substrate + non-shared policies (BLOCKED pins, fail-closed interim)

BLOCKED (missing facts, fail-closed behavior pinned so nothing silently widens):

- **B1 `connection_grants`.** No table/ops: `0052:12-13` defers it (re-opened), `0054`
  widens connections only, migrations end 0055, `WorkerBindingAuth` has NO
  `refresh_grant_id` (`lib.rs:7390-7391`, re-opened). Upstream machinery (`githubReadGrantIds`
  `:4708-4711`, audience `:716-742`, grant refs `:4718-4727`, OAuth refresh `:4720-4722` —
  R1) has no RS counterpart. Interim: all candidates `grantId = null`; any non-null pinned
  grant id FAILS CLOSED (403 reconnect) — never ignored-and-shared. Missing fact: table
  shape + audience port (`tool-access.ts:716-742`, `project-repositories.ts:8-18` per R1) +
  CRUD routes. Phase 42 candidate (with E41-15).
- **B2 `per_user` / `per_user_with_fallback` / `per_agent` policies.** Column + enum exist
  (`0054:58-59`, re-opened) but no code reads `credential_policy` for resolution (R3).
  Upstream excludes org grants on per-user/per-agent policies (`:725` per R1) and resolves
  user grants via `resolveUserSecretValue` (`connection-credentials.ts:156-180` per R1); RS
  has `get_user_secret_value(company, owner, definition)` (`lib.rs:10447-10467` per R3) but
  the definition-binding shape for a connection ref is NOT pinned by any opened body.
  PINNED interim: non-`shared` policy on a board candidate → credential resolution fails for
  that candidate (fallthrough-eligible; pinned-connection requests exhaust to 403). Missing
  fact: secret-ref → user-secret-definition mapping. Never resolve another user's secret,
  never downgrade a per-user connection to its shared/company secret.
- **B3 Agent run credentials.** See E41-9. Missing fact: RS substrate for run-scoped
  installation selection + trust gate (`github-operation-credentials.ts:56-140,656-706` per R1).
- `decide()` gains NO connection-use action this phase: `DecideAction` is exactly
  `ProjectRead | SkillConfigUpdate` (`authorization.rs:50-62`, re-opened) and the existing
  `skills.import` gate (`assert_skill_import_authorized` pre-scan, `routes_skill_sources.rs:813-820`
  re-opened) authorizes the IMPORT, not credential use (R3). Grant authorization beyond the
  E41-6 gate + E41-7 ownership fence is B1/B2 territory; recording, not improvising a new arm.

## 3. Reader construction + route glue

### E41-11 Resolver service shape (PINNED)

New module `src/services/skill_github_auth.rs` (SVC lane) — handler-local resolution, NOT a
new `AppState` field (R3 seam (i) adopted; seam (ii) sidecar field rejected because
`AppState.skill_scan` slot tests assign fakes by field mutation, `lib.rs:74` + R3 test sites,
and the slot type stays untouched per E41-2). Pinned surface (names may vary slightly in-lane;
record final names in close-out):

- `pub struct SkillScanCaller { pub company_id: Uuid, pub caller_id: String }` — derived per
  E41-3 from `(&Actor, company_id)` (helper `scan_caller(actor, company_id)`,
  `publish_actor` precedent `skill_publish.rs:117-145`, re-opened).
- `pub async fn resolve_github_readers(store: &Store, shared: &SharedGitHubDeps,
  base_url: &str, caller: &SkillScanCaller, actor: &Actor, pinned_connection_id:
  Option<Uuid>, pinned_grant_id: Option<&str>) -> Result<Vec<ResolvedReader>, ScanError>`
  where `ResolvedReader { reader: Arc<dyn GitHubRead>, connection_id: Option<String>,
  grant_id: Option<String> }` is a per-operation `HttpGitHubRead` (E41-1/E41-2) in candidate
  order (E41-6). Resolution failures per candidate are DATA (skip + record reason class for
  the E41-8 loop), not early `Err` — only provider/decrypt infrastructure errors abort.
  Agent rows follow E41-9; non-null `pinned_grant_id` follows E41-10/B1 (single fail-closed
  candidate whose resolution error is the 403 reconnect — never a shared reader).
- `pub async fn scan_with_fallback(...)` — the E41-8 loop: for each `ResolvedReader`, run the
  scan closure; on fallthrough-class error continue (force-refresh once on the denied arm,
  board + non-null connection only); on success return `(scan, chosen_connection_id,
  chosen_grant_id)`; on abort-class error return it immediately; on exhaustion return the
  last error or the 403 reconnect. Routes pass their existing `ScanInput`/`ScanOptions`
  unchanged — `ScanOptions::default()` call sites (`routes_skill_sources.rs:833`, re-opened)
  gain NO new fields.

Slot fallback: when the resolver is not wired (fake-injecting tests, deferred readers),
routes keep today's slot path exactly (`:823-836` shape) — slot = fallback reader list of
one. Decision mechanism is GLUE lane's choice within this pin; production MUST be
resolver-first and fake-assignment tests MUST pass unmodified (§7).

### E41-12 Create route wiring + `connectionId` company-scoping (PINNED — Phase 39 LOW fix)

`create_skill_source` (`routes_skill_sources.rs:719-883`, re-opened) today: validates
`connectionId` uuid-or-null (`:794-801`), scans via slot with `ScanOptions::default()`
(`:823-836`), stamps `scan.connection_id.or(body_connection_id)` (`:874-877`) and
`refresh_grant_id = slot.grant_id()` (`:883`) — the wire claim is persisted UNVERIFIED
(Phase 39 LOW, carried through Phase 40 §3). Pinned replacement, in order:

1. Pre-scan authorize unchanged (`assert_skill_import_authorized` `:813-820`).
2. `body_connection_id` present → fence via E41-5 op 1 BEFORE scanning: absent/cross-company
   → `ApiError::validation` 422 naming `connectionId`, zero requests, zero rows. Gate
   failure (E41-6) → same 422. (Upstream stamp is unchecked, `skill-sources.ts:248` per R1,
   but its reader was grant-authorized, `tool-access.ts:717-720` 403s wrong-company ids;
   RS 422 = route-layer equivalent. Divergence 422-vs-403 recorded; GLUE confirms mapping.)
3. Resolve candidates (E41-11) with `pinned = body_connection_id`, scan via E41-8 loop.
   `connectionId: null` (or absent) → board enumeration + anonymous-last (E41-6).
4. Stamp (E41-14): `connection_id = chosen.connection_id` (scan-stamped), falling back to
   the validated `body_connection_id` ONLY if a pinned candidate succeeded while its reader
   reported `None` (defensive arm, unreachable with E41-1 readers — kept so the stamp never
   silently nulls a validated pin). Pinned requests never produce an anonymous chosen
   (E41-6), and a cross-company or nonexistent wire id can NEVER reach the stamp (step 2
   rejects it before scanning).
5. `refresh_grant_id`: Phase-41 readers carry `grant_id = None` (E41-10/B1); stamp from the
   CHOSEN reader (`chosen.grant_id`), not the slot (`:883` replaced). Stored non-null grant
   pins are B1 fail-closed at resolution (E41-11), never stamped through.

Test discharge: §7 create-route cases (cross-company 422 with zero stub hits; pinned-valid
scans with the connection secret's Authorization at the stub; null → enumeration/anonymous).

### E41-13 Managed-import wiring (PINNED)

`import_managed_github` (`routes_skills.rs:3001+` per R3; board-gated at `:3378` per R3)
today probes + scans via the slot and discovers `pref_connection_id` only post-scan
(`:3147-3156,3248` per R3). Pinned: resolve ONCE before the ref-probe loop (candidates per
E41-6 with the route's pinned connection if the request carries one, else enumeration);
probe via the FIRST candidate reader (E41-4 parity); scan via the E41-8 loop over the same
candidate list; publish `Existing{expected_revision, expected_lease_token: None}` unchanged
(`:3223-3227` per R2) with stamp from the chosen reader (E41-14). Probe failure mapping
unchanged (E40-12: `api_path` errors only, snapshot never `NotFound`). Slot-fallback rule
of E41-11 applies identically (fake-injected tests unmodified).

### E41-14 Stamp rules (PINNED)

Single rule for create (E41-12), managed import (E41-13), and (Phase 42) worker publish:
`connection_id = chosen.connection_id ?? validated_pinned_id`, `refresh_grant_id =
chosen.grant_id` (null this phase). Mirrors upstream getters (`:143-144`, re-opened: chosen
candidate's ids, set only on success `:76`) and publish write-back (`skill-sources.ts:248,250,
298,339-341` per R1: scan/reader id wins, stored id is fallback, grant backfill only when
stored null — RS create has no stored row, so fallback arm = E41-12 step 4 defensive pin).
A candidate that fails credential resolution or falls through NEVER stamps (E41-8 `chosen`
set-on-success-only). Snapshot `cacheScope` (upstream `:135` includes company/actor/
connection/grant) is OUT (non-goal §5; RS snapshot is uncached v1, E40-7).

## 4. Worker

### E41-15 Worker publish swap-in DEFERRED to Phase 42 head (PINNED deferral)

Swap-in (E39-24) is NOT in Phase 41: R2 shows existing ops do NOT cover lease/stamps —
(a) no binding lease-claim (upstream mint+10min guarded claim incl. `connection_id`+
`refresh_grant_id`, `skill-source-sync.ts:195-200` per R2); (b) no source lease-claim
(token+10min+`last_attempt_at`, revision-CAS; publish tx already validates `Some(token)`);
(c) no fail-stamps with `skillSourceRetryAt` backoff (`skill-source-retry.ts:2-9` per R2) —
`write_skill_source_binding_error` is fixed-`+5min`, wrong shape; (d) link update lacks
`lease_token = token` guard; (e) no due-source selection (`sync.ts:256-302` per R2);
(f) no checkCommit stamp (`skill-sources.ts:280-303` per R2); (g) `WorkerBindingAuth` has
no `refresh_grant_id` (`lib.rs:7390-7391`, re-opened); (h) tick/spawn take only `&Store`
(`skill_source_worker.rs:68,153`, re-opened), `main.rs:137-142` spawns pre-`AppState`
(re-opened) — needs spawn-site reorder (R2 seam 1); (i) budget reserve/settle bodies never
opened (R2 unresolved) — Phase 42 MUST open `skill-source-import-budget.ts` /
`-refresh-budget.ts` and pin port-or-defer BEFORE worker code. Authorize-binding must move
OUTSIDE any tx to a pre-scan async step (sync closure in-tx today, `:80-84` + R2). Phase 41
does NOT modify worker/`main.rs`/worker DB ops; link-only ticker stands (header `:7-26`).

Phase 42 head: open budget bodies → DB lane (a–g, exact signatures) → SVC (worker caller
`board:{refresh_user_id}` per R1 (5)/`:119`; resolver with stored pins, B1 fail-closed) →
GLUE (`tick_once(&Store, readers/resolver)` + `main.rs` reorder-before-spawn).

## 5. Non-goals (explicit)

Snapshot cache (E40-7 stands); connection-grants substrate + CRUD routes (B1); OAuth token
refresh calls (E41-8 re-resolve only); per-user/per-agent resolution (B2); agent run
credentials (B3/E41-9); worker publish swap-in + due-source arm (E41-15); branches
lister, discovery/preview/refresh/disconnect routes; UI; remote-settings routes; new
`decide()` actions (E41-10); `ScanError` shape change (E41-8); migration (E41-5); new
dependencies (std + existing reqwest/tokio only; decrypt via existing `global_provider`).

## 6. Lanes (disjoint files, sequenced DB → SVC → GLUE)

- DB (first; `paperclip-db` crate): `src/lib.rs` ONLY (E41-5 ops 1–2 + unit tests in
  `tests/phase36_store.rs`-style new DB test file `tests/phase41_store.rs`). No migration.
- SVC (after DB; `paperclip-server` services): NEW `src/services/skill_github_auth.rs`
  (E41-3 caller derivation, E41-6 enumeration, E41-7 selection/decrypt/audit, E41-8 loop,
  E41-9 agent arm, E41-11 surface), `src/services/skill_github_http.rs` (E41-1 stored
  fields, E41-2 `new_with_shared`/`SharedGitHubDeps`/factory, sentinel removal),
  `src/services/mod.rs` (register module), NEW `tests/skill_github_auth.rs` (resolver +
  limiter-key + fallthrough unit/integration cases, §7). NO route edits, NO `lib.rs`
  `AppState` shape change (factory addition only if needed — GLUE owns `lib.rs`).
- GLUE (after SVC): `src/routes_skill_sources.rs` (E41-12), `src/routes_skills.rs` (E41-13),
  `src/lib.rs` (only if SVC factory must be installed — slot readers gain shared deps;
  `AppState` fields unchanged), NEW tests appended in existing
  `tests/routes_skill_sources_create.rs` + `tests/routes_skills_import.rs` (or new
  `tests/phase41_grant_routes.rs` if appends collide — coordinator picks at landing).
  Worker files untouched (E41-15). Sequence: DB → SVC → GLUE, strictly (GLUE compiles
  against SVC names; SVC compiles against DB ops).

## 7. Test plan (per lane; local fixtures only, zero external network)

Fixtures (R4): `127.0.0.1:0` recording stub (`skill_github_http.rs:80`, asserts `:149-208`);
decryptable secrets via `provider.encrypt` + `create_secret_wide` (`heartbeat.rs:1951,2099`
per R4 — `"fake-ciphertext"` does NOT decrypt, never reuse for header cases); connections
with materialized bindings (`:11276-11335` per R3). Header cases assert the RECORDED stub
`authorization` per candidate (`Some("Bearer …")`/absent, R4 `:205-208`) + persisted stamp.

- DB (`tests/phase41_store.rs`): op 1 returns row in-company, `None` cross-company/unknown;
  op 2 returns only `target_type='tool_connection'` rows for that connection+company
  (other-company binding invisible), newest-first; empty → empty vec.
- SVC (`tests/skill_github_auth.rs`): candidate order (pinned-only; newest-first + anonymous
  last; agent arms E41-9 verbatim); gate skips (disabled/non-active/non-github/malformed
  config); `credential_policy != shared` → resolution failure (B2), never downgrade; secret
  selection (exact path beats regex beats none→skip; non-`latest` selector → skip); fence
  (cross-company/soft-deleted → skip + event, NO decrypt); audit (one row,
  `consumer_type='tool_connection'`, no plaintext anywhere); limiter true keys (A in flight
  ≠ B blocked; same-caller 2nd concurrent → `TooManyRequests`; slot under
  `board:deployment`; grep-assert `dl-d-sentinel` absent); fallthrough E41-8 row-by-row vs
  stub statuses (404→next, denied→force-once-board→next, 422/429/cancel→abort); agent
  never force-refreshes; pinned grant → fail-closed 403, zero stub hits (B1).
- GLUE (create-route style per R4): cross-company `connectionId` → 422, ZERO stub hits,
  zero rows; pinned valid → connection secret `Bearer` at stub, stamp = connection,
  `refresh_grant_id` null; pinned + missing ref → exhaustion, zero publish; null →
  newest-first enumeration, anonymous (no header) when absent; DL-C slot-fake tests green
  unmodified. Managed import: probe+scan SAME recorded `authorization` (E41-4).
- Every lane: `CARGO_HOME=/tmp/pl-cargo-home CARGO_INCREMENTAL=0 cargo clippy -p
  paperclip-server -p paperclip-db --all-targets -- -D warnings` + `cargo fmt --check`;
  targeted test runs only (no full workspace suite inside lanes). Enumeration/catalog
  unchanged (1578 tests + new cases; catalog 286/375 — no route added).

## 8. Close-out (coordinator fills at landing)

Outcomes per lane: DB landed exactly the 2 pinned read ops
(`get_tool_connection_in_company` db:11405,
`list_tool_connection_secret_bindings` db:22831), no
migration (through 0055), phase41_store 2 tests. SVC landed
`services/skill_github_auth.rs` (resolver + fallthrough
scan loop, caller derivation), shared-deps reader
construction in `skill_github_http.rs`
(`SharedGitHubDeps`, `new_with_shared`, sentinel consts
removed — grep-clean), `BoardSource` spellings via as_str
(nil board => `board:local_implicit`). GLUE landed AppState
`skill_scan_shared` built once + `production_skill_scan`
identity Arc (recorded deviation from the E41-11 no-new-
field wording: per-request deps would fragment limiter
counts; slot type unchanged), production-path `ptr_eq`
slot decision, E41-12 fence 422 pre-scan naming
`connectionId`, probe parity, chosen-id stamps. GAP-FIX
then superseded pins F1/F2/F3/F5 toward upstream (addendum
below) with 10 mutation proofs; targeted final 91 server +
2 db tests green.

Parallel hexe DL-D audit (subscription `ari-sol`, exit 20
ESCALATE: lane sandbox denied `TcpListener::bind`, so its
13 HTTP + 2 wiring tests were unrun there) harvested by
coordinator after workflow terminal: clean subset applied
(config Debug no longer prints the raw base URL, audit
scanners one-pass + JS whitespace/UTF-16 parity, git
runner owns pipes/process-group through cleanup, scan
summary path quoting, HTTP tests) and `skill_github_http.rs`
hand-merged (validated base URL: HTTPS required with a
token except literal loopback, invalid base fails closed
as provider error; sensitive Authorization header;
task-local permit scoping replacing the per-instance slot,
compatible with the gap-fix probe acquire; saturating
retry arithmetic and `time`-crate IMF parsing replacing
hand-rolled civil math; pre-extend body-cap check). All
formerly sandbox-blocked HTTP suites pass in the main tree.
Coordinator merge fixes: `set_path` unit-return compile
shape, task-local doc-to-plain-comment clippy fix.

Confirmations: worker untouched (E41-15, diff empty),
migrations through 0055, catalog 286/375 (no routes added),
zero external network in tests (127.0.0.1:0 stubs + temp
local git only), sentinel string absent. Carried
divergences: E41-8 message-keyed predicate (faithful
status BLOCKED on `ScanError` extension), B1/B2/B3
fail-closed interims, E41-12 422-vs-upstream-403 mapping,
credential-probing oracle LOW (upstream parity, bounded by
limiter + audit trail). Gates at 0.1.43: enumeration
exactly 1616; full workspace 1616 passed / 0 failed;
fmt clean; targeted clippy server+db `-D warnings` clean
(gap-fix lane clippy also clean); audit 1 allowed chrono;
both smokes PASS; scenarios 10/10 first run. Next: Phase
42 head = E41-15 worker swap-in (open budget bodies first)
+ E41-10/B1 grants substrate decision.

## GAP-FIX addendum (post-review fixes, upstream-faithful)

Review findings F1–F7 + security MEDIUM/LOWs were fixed in code (not merely
recorded), superseding the earlier contract pins where noted:

- **Lazy resolution (F2/MEDIUM):** candidates are now `CandidateDescriptor`s
  resolved per attempt inside `scan_with_fallback`/the probe loop; a scan
  decrypts only attempted candidates, and a corrupt/empty decrypt is a
  candidate-local skip (last error remembered) instead of aborting resolution.
  `resolve_github_readers` remains as the eager Vec builder with the same skip
  semantics.
- **Probe fallthrough (F1):** the managed-import ref probe tries every
  candidate per ref length (denied/resolution-failure → next candidate;
  404-last → next ref; else abort), and the successful candidate rotates first
  for the scan.
- **Rescan order (F5):** `rotate_candidate_first` moves the previously chosen
  reader to the front for the rescan (upstream `candidates()` chosen-first).
- **Selection (F3):** single-pass newest-first `find(exact || regex)` per
  upstream `tool-access.ts`, replacing exact-path-across-list priority.
- **Audit integrity (F4 + fence LOW):** empty-after-strip records
  failure/provider_error (never success); cross-company/soft-deleted fence
  events carry caller-company defaults + secret-id fallback only (no foreign
  scope/version/provider/owner copy).
- **Agent/grant ordering (F6):** agent+pinned answers the private-run message
  before the pinned-grant empty arm.
- **Viewer fence (F7):** an active viewer-role board member resolves
  anonymous-only (unpinned) / viewer refusal (pinned); local-implicit and nil
  board users keep the route-fenced behaviour.
- **Slot stamp:** the fake-assigned slot path never stamps the unverified wire
  `connectionId` (resolved path keeps chosen ?? validated pin).
- **Probe limiter:** standalone `api_path` probes acquire under stored true
  keys when no `with_scan` lease is held.
- **Error disclosure:** provider-init failure logs detail server-side and
  returns a static 500 message value.
- Carried as accepted upstream parity (not fixed): candidate-order credential
  probing by an authorized board user (bounded by limiter caps + full decrypt
  audit trail), matching upstream `authorized()`.


