# Phase 39 contract — DL-C wiring: manual create (MC), importFromUrl remote arm (IU), detail entries widening (ER)

Status: PINNED for implementation. Blocked pins: E39-16 (on E39-9).
Inputs opened: prior research results 1–5 (upstream create
`company-skills.ts:182-275,356-373,459-467`, `skill-sources.ts:54-93,127-258,362-409,464-505`,
`github-skill-source.ts:29-122`, shared `validators/skill-source.ts:3-20`,
`types/skill-source.ts:14-34,70-81,196-202`, `errors.ts:16-42`);
Rust `routes_skill_sources.rs:47-65,79-92,161-240,488-568`,
`routes_skills.rs:39-75,181-195,1033-1046,2064-2077,2197-2236,2887-2988`,
`services/skill_publish.rs:33-92,312-565`, `services/skill_scan.rs:43-58,125-195,251-339,1384-1419,2480-2718`,
`services/authorization.rs:46-70,747-800`, `services/skill_policy.rs:619-641,764-769`,
`services/skill_access.rs:168-198,276-290`, `services/skill_source_worker.rs:68-146`,
`lib.rs:64-91,137-177`, `auth.rs:82-182`, `error.rs:36-93`,
`paperclip-db/src/lib.rs:14437-14514,17894-18023,24255-24475,24675-24949`.
Standing: fake fixtures only; zero network/git in tests;
`CARGO_HOME=/tmp/pl-cargo-home`; each lane runs
`cargo clippy --all-targets -- -D warnings` on touched crates.

Substrate already landed (DL-A/DL-B, reused verbatim):
`scan_github_skills` / `scan_github_skills_with_package_fallback`
(`skill_scan.rs:1384,1396`), `publish_skill_source_scan` service
(`skill_publish.rs:312`) over the one-tx db op
(`paperclip-db/lib.rs:24675`), `list_skill_source_entries`
(`lib.rs:24459`, `ORDER BY path`), `list_nonremoved_company_skill_sources`,
`get_company_skill_source_any_scope` (`lib.rs:14437`),
`get_company_skill` (`lib.rs:14255`). DL-C is route/service glue
only; the single permitted scan-core amendment is E39-9.

## 1. Shared core (CORE lane, lands first)

### E39-1 Reader injection — AppState slot (PINNED)

`AppState` gains one field:
`pub skill_scan: std::sync::Arc<SkillScanReaders>` where
`SkillScanReaders { pub github: Arc<dyn GitHubRead>, pub audit: Arc<dyn SkillAudit> }`
(new pub struct in `services/skill_scan.rs`).
Decision: AppState slot, NOT a service parameter — handlers
receive only `State<AppState>`; per-request construction would
still need an injection point for tests, and per-connection
reader selection is DL-D grant resolution anyway.
`AppState::new` (`lib.rs:74`) installs `SkillScanReaders::deferred()`:
`DeferredGitHubRead` (new, `skill_scan.rs`) answers every
`api_path`/`open_snapshot` with
`ScanError::Provider("GitHub skill source reading is deferred pending DL-D")`;
`with_scan` default pass-through. Deferred audit is an
empty-findings impl — unreachable in production until DL-D
wires a real reader, because the deferred reader fails every
scan before audit matters; DL-D MUST wire reader+audit together.
Tests assign fakes by mutating the pub field after
`AppState::new` (precedent: `state.decision_signing_secret=`,
`tests/routes_decisions_cancel_tree.rs:128`), then
`.with_state(state)` on the sub-router (precedent:
`tests/routes_skill_sources.rs:51`).
Handlers thread `&*state.skill_scan.github` / `&*state.skill_scan.audit`
into scan calls. `connectionId` never selects the reader in
DL-C (slot reader only); it is validated and threaded as a
stamp fallback only (E39-12/E39-22). Cancellation: fresh
`ScanOptions::default()` per request (no abort wiring in DL-C).

### E39-2 Fake promotion for integration tests (PINNED)

Today `FakeSnapshot`/`FakeGitHubRead`/`FakeAudit` + rig helpers
are private `#[cfg(test)]` (`skill_scan.rs:2480,2536,2581,2654`),
invisible to `tests/` crates. Move them to a
`pub mod test_fakes` in `skill_scan.rs` gated
`#[cfg(any(test, feature = "test-support"))]`; add feature
`test-support = []` to `paperclip-server/Cargo.toml` and a
self dev-dependency
`paperclip-server = { path = ".", features = ["test-support"] }`
(dev-deps today: tower only, `Cargo.toml:49`).
Unit tests keep working via `cfg(test)`; integration tests
import `paperclip_server::services::skill_scan::test_fakes::*`.
Missing-api-path fake behavior changes per E39-9.

### E39-3 HTTP mapping for `PublishServiceError` (PINNED)

New `impl From<PublishServiceError> for ApiError`
(`skill_publish.rs`): `Unprocessable(m) -> ApiError::validation(m)`
(422), `Conflict(m) -> conflict(m)` (409),
`NotFound(m) -> not_found(m)` (404),
`Store(_) -> internal(...)` (500, generic body per `error.rs:98-101`).

### E39-4 Caps widening in `map_store_error` (PINNED, DL-B must-fix)

`map_store_error` (`skill_publish.rs:53`) maps
`InvalidData(what, msg)` to `Unprocessable` for
`what ∈ {selectedPaths, repositoryPackage, candidates, markdown, fileInventory, candidate}`
(db caps at `lib.rs:24703,24712,24722,24728,24744,24853,24885,24919,25034`).
All other `InvalidData` stays `Store` (500). Without this,
`ApiError::from(StoreError)` answers 500 for caps
(`error.rs:84`); with E39-3+E39-4 caps answer 422.

### E39-5 HTTP mapping for `ScanError` (PINNED)

Route-glue `fn scan_api_error(err: ScanError) -> ApiError`
(shared by MC/IU, lives in CORE):
`Unprocessable(m) -> validation(m)` (422, verbatim);
`RepositoryPackageExceeds(m) -> validation(m)` (422; fallback
already retried inside scan);
`TooManyRequests{msg,..} -> too_many_requests(msg)` (429);
`NotFound(m) -> validation(m)` (422 — only reachable if the
E39-16 probe loop lets one escape; probe consumes it);
`Provider(_) -> internal(...)` (500 generic, detail logged);
`InvalidPath(_) -> internal(...)` (500; upstream parity —
plain `Error('Invalid skill file path')`, not a client 4xx);
`Cancelled -> internal(...)` (500; unreachable in DL-C, fresh token).

### E39-6 `PublishActor` derivation from authenticated `Actor` (PINNED, DL-B must-fix)

New `pub fn publish_actor(actor: &Actor, company_id: Uuid) -> Result<(PublishActor, String, String), ApiError>`
in `skill_publish.rs` (returns actor + audit type/id).
Never from wire input. Rules (upstream `skillActor`,
`company-skills.ts:182-190`, opened):
Board non-nil -> `(User(user_id), "user", user_id)`;
Board nil-UUID -> `(User("local-board"), "user", "local-board")`
(`routes_skill_sources.rs:87` precedent);
Agent with `company_id == path` ->
`(Agent(agent_id), "agent", agent_id.to_string())`;
Agent cross-company -> `not_found("company {company_id} not found")`
(`auth.rs:173` parity; defense-in-depth — the route gate
already 404s first); `None` -> `unauthorized`.
DL-C routes are board-gated (E39-7), so the Agent arm is
unreachable over HTTP this phase; it is unit-tested at fn
level and exists so a future gate relaxation cannot stamp a
wrong-company author. Hash is never wire-supplied:
`PublishServiceInput` has no hash field (`skill_publish.rs:71`);
the service computes it (`:452-453`).

### E39-7 Authorize glue — route layer, pre-publish (PINNED)

New async fn in `services/authorization.rs` (CORE):
`assert_skill_import_authorized(store, actor, company_id, action, resource) -> Result<(), ApiError>`
mirrors upstream `assertCanMutateCompanySkills`
(`company-skills.ts:232-275`, opened), in order:
(1) platform `decide(http_actor(actor), SkillConfigUpdate, Company{company_id})`
(`authorization.rs:194,773`): deny with reason outside
`{deny_no_grant, deny_missing_consent, deny_missing_grant}` ->
`forbidden(decision.explanation)` verbatim (upstream
`company-skills.ts:258`);
(2) policy `evaluate(policy, principal, action, resource)`
(`skill_policy.rs:764`; policy via `store.get_skill_policy`,
`lib.rs:26658`): not allowed ->
`forbidden("Skill action denied by company policy")` verbatim
(`company-skills.ts:273`; upstream denial-detail object is
dropped — recorded divergence, message pinned).
Principal (upstream `:192-200`): Board ->
`SkillPolicyPrincipal::board(principal_id)`; Agent ->
`SkillPolicyPrincipal::agent(agent_id, None)` (upstream
`resolveAgentPrincipal` role lookup deferred; arm unreachable
behind board gate, E39-6); None -> `unauthorized("Authentication required")`.
Route gate stays `require_company_board` (RS precedent
`routes_skill_sources.rs:79`, `routes_skills.rs:181`):
same-company agent 403 `board access required`, cross-company
404 — recorded divergence from upstream agent-capable
`assertCanMutate` (RS E31-8 stance; do not widen in DL-C).
Authorize ALWAYS runs before the publish tx (pre-scan and/or
post-scan pre-publish per slice below); a deny therefore
writes nothing — same observable atomicity as upstream's
in-tx closure. The db op and publish service gain NO hook.

### E39-8 Wire-hash ban + strict bodies (PINNED, DL-B must-fix)

MC/IU bodies are allowlist-validated (house
`write_body_object` strictness, `routes_skills.rs:1033`):
any key outside the slice allowlist — explicitly including
`snapshotHash`, `hash`, `commitHash` — answers 422
`unknown field: {key}`. Recorded divergence: upstream zod is
non-strict and strips unknown keys silently
(`validators/skill-source.ts:5-20`, no `.strict()`); RS strict
422 is the house precedent and makes the ban observable.
Client-caused validation answers `ApiError::validation` (422)
throughout DL-C (RS house style; upstream zod 400 divergence
recorded once here, not per-pin).

### E39-9 Scan-error 404 carrier (DL-A amendment, CORE) (PINNED)

Add `ScanError::NotFound(String)` (`skill_scan.rs:43`).
`GitHubRead::api_path` impls return it for HTTP 404; the
test fake's api-miss changes from `Provider` to
`NotFound("GitHub resource not found (404)")` (update DL-A
unit assertions that pinned `Provider` on miss).
`Display` prints the message. No other DL-A dispatch matches
`Provider` specifically (fallback dispatches
`RepositoryPackageExceeds` only, `:1404`), so scan behavior
is otherwise unchanged. Production status preservation is
DL-D. This pin unblocks E39-16.

## 2. Slice MC — manual create route

Upstream: `POST /companies/:companyId/skill-sources`
(`company-skills.ts:459-462`) -> `sourceOperation(create)`
(`:356-373`, opened) -> `validation -> {201, sourceOperation.result}`.

### E39-10 Route, gate, body (PINNED)

Register `post(create_skill_source)` on the existing path
`/api/companies/{companyId}/skill-sources` in
`routes_skill_sources::routes()` (`:47`). Gate:
`require_company_board` then `publish_actor` derivation
(E39-6/E39-7 order: company 404-mask, board 403, derivation).
Body allowlist (E39-8): `repositoryUrl`, `packageMode?`,
`trackingRef?`, `connectionId?`, `commitSha`, `selectedPaths`,
`excludedFolders?` (default `[]`). Validation mirrors zod
(`validators/skill-source.ts:3-20`, opened):
`repositoryUrl` trimmed, 1..2048 chars, `https://github.com/`
prefix (case-insensitive host; owner/repo/branch resolution
left to scan, which 422s verbatim — exact
`parseGitHubSkillRepositoryUrl` parity is scan-owned);
`packageMode ∈ {skills, repository}` -> `ScanInput.package_mode`;
`trackingRef` trimmed 1..255; `connectionId` uuid-or-null;
`commitSha` required, `^[a-f0-9]{40}$/i`, passed verbatim
(upstream scan shortcut trusts the pin, prior result 1);
`selectedPaths` array of repoPaths, max 10000;
`excludedFolders` array of repoPaths, max 10000, default `[]`.
RepoPath rule (`:4`): max 4096, no leading `/`, no `\`, no
NUL, no `.`/`..` segment. Every violation -> 422 validation
with a field-naming message.

### E39-11 Authorize + scan order (PINNED)

1. Pre-scan authorize (E39-7): action `skills.import`,
   resource `{sourceType: "git", sourceLocator: repositoryUrl}`
   (upstream `skill-sources.ts:230`).
2. Scan: `scan_github_skills` — PLAIN, not the package
   fallback (upstream create calls `scanGitHubSkills`;
   fallback is IU-only). `ScanInput{package_mode,
   repository_url, tracking_ref, commit_sha: Some(commitSha),
   only_skill_path: None}`, `ScanOptions::default()`, slot
   reader/audit (E39-1). Scan errors map via E39-5, verbatim
   messages pass through (bad repo / no commit / path-limit).
3. Per-skill authorize: for each selectedPath whose scan
   skill has `error.is_none()`, action `skills.import`,
   resource `{sourceType: "git", sourceLocator: skillKey}`
   where skillKey is the service-minted key — computed by
   the same `new_skill_key` (`skill_publish.rs:121`) from
   scan fields + the fresh source id... ordering problem:
   upstream authorizes per candidate inside publish
   preparation with the minted key (`:238-241`). DL-C pin:
   mint the source id up front (`Uuid::new_v4`, E39-12) so
   keys are computable pre-publish; authorize loop runs
   before `publish_skill_source_scan`; any deny -> 403,
   nothing written. Selected-not-found (path in neither
   scan skills nor prev entries — prev is empty on create)
   stays the db/service 422 (`lib.rs:24885`), not an
   authorize-stage error.

### E39-12 Insert target (PINNED)

`PublishSourceTarget::Insert(NewSkillSourceForPublish)`
(`lib.rs:17903`): `id` fresh v4 (minted E39-11 step 3);
`repository_id: Some(scan.repository_id)`;
`repository_url/full_name/package_mode/tracking_ref` from
scan stamp (`package_mode` via service mode string);
`connection_id: scan.connection_id.or(body.connectionId)`
(upstream `skill-sources.ts:248`);
`access_scope: "company"` (manual route never binds a
project — upstream `:361-365` setup; the projectBinding
branch `skill-sources.ts:252-256` is unreachable here);
`import_new_skills: true`;
`refresh_user_id: Some(principal_id)` (E39-6 board id),
`refresh_agent_id: None`,
`refresh_local_trusted: actor is Board with LocalImplicit source`,
`refresh_grant_id: reader.grant_id()` (slot reader; DL-D
resolves per-connection grants).
Duplicate: no pre-read — rely on the db unique conflict ->
`Conflict("This repository and branch are already in Sources. Manage its skills there.")`
(`lib.rs:24840`) -> 409 via E39-3 (upstream pre-check parity
is observably identical: 409, no writes).

### E39-13 Publish + 201 shape (PINNED)

`publish_skill_source_scan` service (`skill_publish.rs:312`):
`selection_reviewed: true`, `selected_paths` verbatim,
`excluded_folders` verbatim (default `[]`), actor/audit from
E39-6. Response 201:
`{source, imported, updated, unchanged, warnings}` where
`source` is the widened detail (E39-21) re-read post-publish
via `get_company_skill_source_any_scope` + entries fetch;
`imported`/`updated` are DL-B outcome id arrays stringified
(`skill_publish.rs:86-92`), `unchanged` the count,
`warnings` the deduped service warnings. Hash in stored
metadata is always the computed one (E39-6/E39-8); a wire
`snapshotHash` key 422s before scan (E39-8 test).

### E39-14 MC error passthrough (PINNED)

No route-level catch/remap beyond E39-3/E39-5/E39-7:
422 scan/caps/validation, 403 authorize/board,
404 cross-company mask, 409 duplicate, 500 store/provider.
Scan or authorize failure writes zero source rows (publish
tx never begins) — asserted in tests.

## 3. Slice IU — importFromUrl remote arm

Upstream: `POST /companies/:companyId/skills/import`
(`company-skills.ts:1590-1633`, opened). The fork is
managed-vs-legacy, NOT remote-vs-local (`:1598`):
`managedGitHub = !originalSkillsShUrl && /^https:\/\/github\.com\//.test(resolvedSource)`.
RS today collapses every non-local form into
`ImportArm::Remote` -> loud 422 (`routes_skills.rs:2071-2077,2911`).

### E39-15 Arm fork redesign (PINNED)

`classify_import_source` (`routes_skills.rs:2197`) gains a
managed arm; `ImportArm::Remote` splits:
- `ManagedGitHub { resolved, requested_slug }` — proceeds
  to E39-16 glue inside `import_skills` (board gate first,
  `:2900`, unchanged).
- `DeferredRemote` — legacy forms, answers the existing
  `REMOTE_IMPORT_DEFERRED` 422 verbatim (`:2064`):
  skills.sh URLs (2/3-seg), 3-seg `org/repo/skill` key-forms,
  non-github `https://` git hosts, single-file `.md` URLs.
  Routing these into source publish would silently change
  `sourceType`/key/tracking semantics (prior result 5) —
  they stay loud until a separately scoped legacy lane.
Managed set (after existing npx unwrap `:2159` and trim):
direct `https://github.com/o/r[/tree|blob/...]` URLs and
bare 2-seg `org/repo` key-forms (`resolvedSource` =
`https://github.com/{o}/{r}`, `originalSkillsShUrl=null`)
— the ONLY managed key-form. 3-seg key-forms are
skills.sh-shaped and stay deferred (deliberate DL-C scope
cut vs upstream legacy arm; recorded).
Normalization BEFORE the fork (upstream
`normalizeRemoteSkillImportSource`,
`company-skills.ts:883-899`): `www.github.com` -> bare host;
owner/repo lowercased, `.git` stripped; suffix case kept.
Non-https `scheme://` still 422 "Remote skill sources must
use HTTPS" (`routes_skills.rs:2228`, unchanged). DL-C adds:
URL with credentials, query, or fragment -> 422 validation
(upstream `:885-887`).

### E39-16 URL parse + longest-ref resolution — BLOCKED on E39-9

BLOCKED until CORE lands E39-9. Parse (upstream
`skill-sources.ts:464-468`): `repositoryUrl` =
`https://github.com/{parts[0]}/{parts[1] minus .git}`,
owner/repo lowercased; path segments percent-decoded
(malformed `%` -> 422 validation; do NOT replicate the
upstream one-segment/malformed-escape 500 crashes).
`parts.len() > 2 && parts[2] ∉ {tree, blob}` -> 422
`Use a GitHub repository, folder, or SKILL.md URL.`
Ref probe (upstream `:475-489`): candidates = suffix joins
of `parts[2..]`, longest first; each probes
`GET /repos/{o}/{r}/commits/{encodeURIComponent(candidate)}`
via slot reader `api_path`; continue ONLY on
`ScanError::NotFound` (E39-9); any other error aborts via
E39-5; no candidate resolves -> 422
`GitHub branch or commit was not found.`; the matched
suffix is the ref, the remaining prefix (if any) is the
selection `prefix`. Bare `o/r` (no suffix): ref probe is
skipped — scan resolves the default branch itself
(`trackingRef: None`, `commitSha: None`).

### E39-17 Dedup pre-read + connection preference (PINNED)

After the FIRST scan (fallback, E39-18), match against the
VISIBLE source list only: `list_nonremoved_company_skill_sources`
filtered by `visible_source_ids` (list-handler pattern,
`routes_skill_sources.rs:227-240`). Match iff lowercased
`repositoryUrl` equal AND (`trackingRef` equal OR
(`scan.tracking_ref == scan.default_branch` AND
source `trackingRef == "HEAD"`)).
An invisible projects-scope source never matches -> Insert
attempt -> db unique `Conflict` 409 (upstream parity).
Connection preference: first ENABLED visible source with
lower-equal `repositoryUrl` (any ref, list order) ->
`connection_id`; stamp fallback per E39-19 (reader itself
stays the slot reader, E39-1).

### E39-18 Scans + selection defaults (PINNED)

First scan: `scan_github_skills_with_package_fallback`
(upstream alias, `skill-sources.ts:17,491`) with
`ScanInput{repository_url, tracking_ref: resolved_ref,
commit_sha: None, package_mode: None}`.
Selection defaults from `scan.candidates` (file-less
`SkillCandidate{path,name,..}`, `skill_scan.rs:251`), NOT
`scan.skills` (upstream `:496-500`): keep candidate iff
(`!prefix || path == prefix || path.starts_with(prefix + "/")`)
AND (`!slug || normalize_agent_url_key(name) == slug ||
parent_segment(path) == slug`) — parent segment compared
RAW un-normalized; `slug` is the npx `--skill` slug
(normalized at unwrap, `routes_skills.rs:2181`); bare
`org/repo` has no slug unless npx supplied one.
Empty selection -> 422
`No matching SKILL.md files were found in this repository.`
Rescan rule (upstream `:493-499`): if the matched existing
source has `packageMode == "repository"` OR
`accessScope == "projects"`, rescan pinned
`{tracking_ref: scan.tracking_ref, commit_sha: scan.commit_sha,
package_mode: Repository}` (fallback again) and recompute
the selection from the SECOND scan's candidates.

### E39-19 Existing-source union + publish (PINNED)

Existing match (E39-17): `selected_paths` =
dedup-preserve-first([...prev entries with
`selection == "selected"` in entries path order...,
...new_selected from E39-18]) (upstream `:501-503`);
`excluded_folders` = existing row's parsed array
(tolerant parse, invalid -> `[]`, `detail_json` precedent
`routes_skill_sources.rs:180-183`);
target `Existing{source_id, expected_revision: row.revision,
expected_lease_token: None}` — the db op requires stored
`lease_token IS NULL` for `None` (`lib.rs:24801`), else
409 `Source refresh expired or changed. Try again.`
Upstream's 10-minute lease token is NOT fabricated; revision
CAS + advisory lock serialize (recorded equivalent).
No match: `Insert` per E39-12 fields (id fresh v4;
`connection_id = scan.connection_id ?? pref_connection_id`
from E39-17). `selection_reviewed: true` on BOTH arms.
Authorize stages (E39-7), all pre-publish:
(a) route stage before fork glue: resource from the
NORMALIZED resolved source WITH suffix,
`sourceType = git` for github https (collapse: git /
external_package / workspace per prior result 5 —
only `git` reachable in the managed arm);
(b) service stage after ref probe, before first scan:
`{sourceType: "git", sourceLocator: canonical repositoryUrl}`
(upstream `:490-491`);
(c) per-skill: each newly-selected non-error candidate,
locator = minted skillKey (revision = existing row revision
or 0; source id known pre-publish, cf. E39-11 step 3).

### E39-20 IU response shape (PINNED)

201 `{"imported": [...], "warnings": [...]}` ONLY
(upstream `:1631`, opened) — no `source`, `updated`, or
`unchanged` keys. `imported` is rebuilt POST-publish, NOT
the DL-B outcome buckets: `list_skill_source_entries` in
path order, filtered to paths in the NEW selection
(E39-18, pre-union) with `skillId.is_some() &&
error.is_none()`, each resolved via `get_company_skill`
(`lib.rs:14255`) — so an unchanged re-import is included
(upstream test pin, prior result 5). `warnings` = service
outcome warnings verbatim. No route-level activity log
(managed arm skips it upstream `:1604-1620`; db publish audit
stands); no telemetry (no RS substrate).

## 4. Slice ER — skill-source detail entries widening (E37-16)

Upstream: `detail()` (`skill-sources.ts:67-85`, opened) is
the ONE projection behind list (`:86-90`), settings return,
and `GET :sourceId` (`company-skills.ts:463-467`); entries
are the unfiltered rows `orderBy(entries.path)` (`:82`).
RS today hardcodes `"entries": []` in the sync `detail_json`
(`routes_skill_sources.rs:161,207`).

### E39-21 Shared async widening (PINNED)

`detail_json` becomes
`async fn detail_json(store: &Store, company_id: Uuid, row: &CompanySkillSourceDetailRow) -> Result<Value, ApiError>`
fetching `list_skill_source_entries(company_id, row.id)`
and emitting `"entries": <array verbatim>`; `"projects": []`
unchanged (E35-6.3, separate decision). ALL callers widen
together: list (`:237`, per visible row — N+1 accepted,
upstream per-row parity), settings PATCH return (`:568`),
MC 201 source (E39-13), GET detail (E39-22). No per-handler
projection fork. Store errors propagate as `ApiError` (500).

### E39-22 GET detail route + 404 message pair (PINNED)

Register `GET /api/companies/{companyId}/skill-sources/{sourceId}`
(gate: `require_company` only — upstream `assertCompanyAccess`,
no board gate). Order is PINNED upstream-faithful
(`detail()` asserts FIRST, `:68`, then `row()` `:62-66`) and
deliberately DIFFERS from the settings handler order
(`routes_skill_sources.rs:509-533` — do not normalize):
1. `parse_company` -> 404 `company not found`;
   `actor.require_company` (404-mask / 401 none).
2. Parse `sourceId` uuid; malformed -> 404
   `Skill source not found` (NO period; absent/invisible id
   can never be in the visible set — upstream assert outcome).
3. `assert_source_visible` (`skill_access.rs:276`, verbatim
   no-period 404) -> absent or invisible id answers HERE.
4. Row via `get_company_skill_source_any_scope`; absent ->
   404 `Skill source not found.` (period; reachable only for
   internal no-actor pass-through). Removed-but-visible
   (visible set has no removed filter, `skill_access.rs:179`
   list includes removed company-scope rows): cross-check
   `list_nonremoved_company_skill_sources` ids (settings
   precedent `:517-526`); removed -> period 404.
   `DetailRow` carries no `removed_at` (`lib.rs:7051`), so
   this cross-check is the server-only way — no DB op added.

### E39-23 Projection, ordering, visibility (PINNED)

Wire entries are the db projection verbatim
(`skill_source_entry_from`, `lib.rs:18009`): keys
`{id, companyId, sourceId, path, name, description,
inspection, skillId, selection, present, error}` —
`companyId` KEPT (upstream drizzle `select()` carries it
though the shared TS type omits it; do not trim);
`inspection` = parsed `inspection_json` or null;
`present` bool. Ordering: `path ASC` from the db op
(unique `(sourceId, path)` makes it total; no secondary key).
Visibility is SOURCE-level only: entries query filters by
`companyId + sourceId` only — `present=false`
(scan-removed) rows, `excluded`/`new` selections, error
rows, and null-skillId rows are ALL returned (upstream
`:82`; publish removed-reconcile `lib.rs:25213`). A removed
SOURCE answers 404 (E39-22) and never returns entries.
Invalid stored `inspection_json` fails loud via
`opt_json_or_null` (pre-existing DL-A behavior, not
re-litigated).

## 5. Worker + non-goals

### E39-24 Worker stays link-only (PINNED)

The skill-source worker does NOT call the publish service
in DL-C and is NOT modified. `tick_once(&Store)`
(`skill_source_worker.rs:68`) only links pending project
bindings via `process_pending_project_skill_source_bindings`
under `authorize_binding` over the STORED setup actor
(`:95-146`; zero publish calls in the file, verified).
Rationale: the worker has no `GitHubRead`/`SkillAudit`
injection (its `spawn_ticker` takes `Store` only), and
upstream's sync worker publish path needs lease protocol +
real readers. Swap-in is deferred until after DL-D wires
production readers into `AppState`; MC/IU publish paths are
HTTP-actor-driven and never reuse `stored_setup_actor`.

Non-goals (explicit): real HTTP GitHub reader / git snapshot
opener / `SkillAudit` delegate (DL-D — production scan routes
answer the deferred Provider 500 until then, E39-1);
snapshots table / package store (0055 columns stay NULL);
discovery, preview, branches, disconnect, refresh,
remote-settings routes; legacy import arm (skills.sh
key-forms, non-github git hosts, single-file `.md`) — stays
`REMOTE_IMPORT_DEFERRED` loud (E39-15); `projects[]` widening
(E35-6.3); per-connection reader/grant resolution;
route-level `skills_imported` activity log and telemetry on
the managed arm (E39-20); request-abort cancellation wiring.

## 6. Lanes (disjoint files, sequenced)

- CORE (first; server crate): `src/lib.rs` (E39-1),
  `src/services/skill_scan.rs` (E39-1 deferred impl, E39-2
  fakes move, E39-9 variant), `src/services/skill_publish.rs`
  (E39-3 From, E39-4 caps, E39-6 derivation),
  `src/services/authorization.rs` (E39-7 append only),
  `Cargo.toml` (E39-2 feature + dev-dep). Owns E39-5 glue fn
  (in `skill_publish.rs` beside E39-3).
- ER (parallel with CORE; disjoint files): 
  `src/routes_skill_sources.rs` (E39-21/E39-22/E39-23 only),
  flip entries assertion in `tests/routes_skill_sources.rs`.
- IU (after CORE; disjoint from ER/MC files):
  `src/routes_skills.rs` (E39-15/E39-16/E39-17/E39-18/
  E39-19/E39-20), `tests/routes_skills_import.rs` (split
  deferred test at `:434` — managed forms proceed, legacy
  forms keep 422 DEFERRED + zero rows).
- MC (after CORE + ER — same `routes_skill_sources.rs` as
  ER, sequenced behind it): POST handler (E39-10..E39-14)
  appended to `src/routes_skill_sources.rs`; NEW test file
  `tests/routes_skill_sources_create.rs` (disjoint from
  ER's test edits).
- DB lane: NONE. Every store op DL-C needs exists
  (section 0 list); E39-22 uses the list cross-check instead
  of a new op. No migration.
Sequence: CORE -> IU and ER in parallel -> MC. E39-16 stays
BLOCKED until CORE's E39-9 lands; IU lane starts on
E39-15/E39-17..E39-20 scaffolding against the fake
`NotFound` only after E39-9 merges (fake convention alone
was rejected — string-matching Provider messages).

## 7. Test plan (per slice; fake rigs only, zero network/git)

Harness precedents: `tests/routes_skill_sources.rs:51`
sub-router + `AppState::new` + mut-field fake assignment;
`tests/routes_skills_import.rs:37,434` import rig;
promoted fakes per E39-2 (`test_fakes::make_rig` seeds
`/repos/Owner/Repo` + commits + snapshot, `skill_scan.rs:2654`).
CORE tests: deferred reader -> scan route 500 Provider
message logged (unit: `DeferredGitHubRead.api_path` err);
`map_store_error` unit table for all six cap whats -> 422
via E39-3, unknown `InvalidData` -> 500; `publish_actor`
unit table (board/nil/agent-same/agent-cross/none);
authorize unit: deny_no_grant exempt vs other deny ->
403 explanation verbatim, policy deny -> 403 verbatim;
E39-9 fake miss -> `NotFound` (updated DL-A assertions).
MC route tests (`routes_skill_sources_create.rs`):
create 201 + source row + entries rows + stored
`snapshotHash == skill_snapshot_hash(files)` even when wire
sends bogus hash key -> 422 unknown field (E39-8);
duplicate POST -> 409 verbatim + row count unchanged;
scan-error fake (no commit) -> 422 passthrough + zero rows;
oversize selectedPaths (>10000 repoPaths pre-scan 422) and
bogus selected path -> 422 (caps/selected-not-found);
agent actor -> 403, cross-company -> 404, body hash key ->
422; invalid repoPath (`../x`) -> 422.
IU route tests (split `:434`): managed `https://github.com/o/r`
happy path persists source+skill, 201 `{imported,warnings}`
exact keys, entries rebuilt incl. unchanged on replay
(upstream slash-branch scenario); `tree/main` ref probe via
fake api 404-then-hit, longest-ref wins; folder-prefix URL
selects subset only; npx `--skill` slug filter; re-import
same URL -> same source id, union selection, no duplicate
source (HEAD-match case); legacy forms (skills.sh, 3-seg,
non-github https) -> 422 DEFERRED + zero rows; http -> 422
HTTPS verbatim; agent -> 403, cross-company -> 404;
empty-selection -> 422 verbatim.
ER tests (flip `tests/routes_skill_sources.rs:328`):
list returns exact seeded entries (order by path,
present=false row included, error row included);
settings PATCH return carries entries; GET detail happy
path 200 widened; absent id -> 404 no-period; removed
source -> 404 period; projects-scope invisible -> 404
no-period; entry `companyId` key present.
Every lane: `cargo clippy --all-targets -- -D warnings`
on `paperclip-server` (CORE also touches `skill_scan.rs`
unit tests) with `CARGO_HOME=/tmp/pl-cargo-home`.

## 8. Implementation outcomes

- CORE (landed inside the SRV-MC lane): E39-1 AppState
  `skill_scan: Arc<SkillScanReaders>` slot with loud
  `DeferredGitHubRead` default (real reader = DL-D);
  E39-2 `test_fakes` promoted behind `test-support`
  feature + self dev-dep; E39-3 `From<PublishServiceError>`
  (caps/conflict/not-found/store); E39-4 caps widening
  (six `InvalidData` whats -> 422); E39-5 `scan_api_error`
  glue; E39-6 `publish_actor` from authenticated `Actor`
  only; E39-7 async `assert_skill_import_authorized`
  (platform decide then company policy, verbatim denials);
  E39-9 `ScanError::NotFound` carrier + fake-miss update.
- MC: `POST /companies/{companyId}/skill-sources`
  (board gate, strict allowlist with wire-hash ban ->
  422 `unknown field`, pre-scan authorize `skills.import`
  on `{git, repositoryUrl}`, PLAIN scan, per-skill
  authorize against pre-minted source id, Insert target
  per E39-12, 201 `{source, imported, updated, unchanged,
  warnings}` with widened detail re-read).
- IU: managed GitHub arm inside `import_skills`
  (`ManagedGitHub`/`DeferredRemote` split; legacy forms
  keep `REMOTE_IMPORT_DEFERRED` 422 loud per E39-15);
  normalization (www host, lowercase owner/repo, `.git`
  strip, credentials/query/fragment -> 422); longest-ref
  probe continuing only on `NotFound` (E39-16); visible-
  only dedup with HEAD-match disjunct + connection
  preference (E39-17); fallback scan + package/projects
  rescan rule (E39-18); union-prev selection on Existing,
  Insert otherwise, three authorize stages pre-publish
  (E39-19); 201 `{imported, warnings}` only, imported
  rebuilt post-publish incl. unchanged (E39-20).
- ER: async `detail_json` widened at ALL callers (list,
  settings PATCH return, MC 201 source, GET detail);
  `GET /{sourceId}` with the pinned 404 pair (no-period
  invisible/absent via `assert_source_visible` FIRST,
  period for removed/absent row; removed cross-check via
  the nonremoved list, E39-21..E39-23). Worker untouched
  (E39-24).

## 9. Review findings and dispositions

- Security MEDIUM (probe path injection): decoded
  owner/repo were interpolated raw into the probe
  `api_path` before any charset check (latent behind
  `DeferredGitHubRead`). FIXED inline by coordinator:
  db-charset validation before the probe in
  `routes_skills.rs`, plus a traversal test
  (`own%2Fer`, `%2e%2e`, `re%2Fpo` -> 422, zero rows).
  DL-D's real client must re-encode/normalize.
- Catalog omission (coordinator recount gate, not a
  review lane): lanes registered POST create and GET
  detail without `ROUTE_CATALOG` rows; recount printed
  an unchanged 285/373. Fixed inline in `lib.rs`
  (collection row gains `post`; new `/{sourceId}` GET
  row) -> 286 paths / 375 ops, verified by recount.
- Recurring script flaw (Phases 33/35/36/37/39):
  review findings returned only in result notes and
  the gap-fix lane was fed partial evidence; the
  coordinator dispositioned inline again. Standing
  mitigation unchanged: read the full result index.
- Carried LOWs (loud, deferred): wire `connectionId`
  persisted unverified (DL-D must company-scope grant
  resolution — confused-deputy risk); `test-support`
  fakes are `pub` when the feature is enabled
  (binary-only crate, accepted); E39-17 HEAD-match
  disjunct, E39-18 rescan, E39-19 union-prev, and MC
  optional body fields (`packageMode`, `trackingRef`,
  `connectionId`, `excludedFolders`) are unexercised
  at route level (inspection-verified).

## 10. Coordinator gates (0.1.41)

fmt `--check` clean; enumeration exactly 1527;
full workspace 1527 passed / 0 failed; affected
rerun after the catalog edit (sources 8, create 7,
import 25) green; clippy `-D warnings` clean;
audit 0 vulnerabilities (1 allowed chrono
RUSTSEC-2026-0543); catalog 286/375 recounted;
Cargo.lock +1 edge (test-support self dev-dep),
zero new direct dependencies; no migration
(through 0055); both smokes PASS; scenarios 10/10
(both binaries built at 0.1.41). Note: a
`paperclip-server --version` probe leaked a
listening process on 3100; stopped by exact pid
after cmdline verification, port freed, scenarios
then 10/10.

Dispositions: this section. Inventory: section 36
addendum. Review: docs/reviews/2026-12-09-phase39-review.md.
Next: Phase 40 — DL-D real adapters (GitHubRead HTTP
client with probe re-encoding, git snapshot
subprocess, limiter wiring, audit delegate E37-9).



