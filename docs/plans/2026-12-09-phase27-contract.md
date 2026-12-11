# Phase 27 contract — path-segment log redaction + skills provenance substrate (0.1.29)

Smaller chunk per owner direction (2 slices). L2 extends the
Phase-26 log sweep to secret-bearing PATH segments (board-
claim `{token}` path route, invite-style path tokens).
P1 lands the E25-2 provenance substrate (access_source_id +
skill-source tables) and the gate's provenance half on the
board-actor visibility bound; producers (import-from-source
granting) and project decideReads visibility defer loud.

Base: `checkpoint/0.1.28` (1287 tests enumerated, catalog 279
distinct paths / 364 ops — HANDOFF.md:3-9, opened). Migrations
through 0049. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- L1: `request_log_uri` (server `lib.rs:389-430` region,
  Phase 26) — query-pair redaction `{token, code}` +
  path-only predicates (preview, live-ws). Path-segment
  token routes in Rust: board-claim `Path(token)`
  (`routes_auth.rs:54,643-649`, Phase-26 review evidence),
  invite accept path shapes — V-lane enumerates EVERY Rust
  route whose path carries a secret segment by opening
  handlers (token-bearing path params, not ids).
- P1 upstream: `assertLocalImportSourceAllowed` provenance
  half (`company-skills.ts:3068-3086`, Phase-25 §1 opened):
  restricted skills = `accessSourceId IS NOT NULL` +
  sourceType local_path/catalog; protected roots =
  `<managed>/__versions__/<skillId>`, runtime-materialized
  path, `normalizeSourceLocatorDirectory(sourceLocator)`;
  overlap ⇒ `visibility().assertSkill` then 422
  `Project-derived skill files cannot be imported as a
  company-wide local source. Fork the installed skill to
  retain project access.` code
  `skill_project_provenance_required`. Visibility
  (`skill-access.ts:43-53`, opened this contract):
  `assertSkill` = row visible under condition
  (`accessSourceId IS NULL` OR in visibleSourceIds);
  visibleSourceIds for board actor w/o actor context =
  company-scope sources + project-permitted sources.
- Rust: NO `access_source_id` column, NO skill-source
  tables (grep opened, Phase 25). Gate site:
  `assert_local_import_source_allowed` (`routes_skills.rs:2654`
  region) + in-code deferral record `:2652`. Skills reads
  substrate: `company_skill_from` projection (db `lib.rs`,
  Phase-24 widened) for the restricted-row scan.

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| L2 | L-SRV | Extend `request_log_uri`: redact secret path segments on V-lane-pinned route shapes (segment replacement, no marker unless §12 pins one) | cross-cutting log hygiene (E26-2 carry) | GO per §5.1 pins |
| P1 | L-DB then L-SRV (sequential) | Migration 0050 (`access_source_id` + `company_skill_sources` + `project_skill_sources`) + restricted-row read + gate provenance scan w/ board-scope visibility | skills-import-install — provenance (E25-2) | GO per §5.2 pins; decideReads + producers deferred loud |

## 3. Store ops

### 3.1 L2 — zero ops/migrations.

### 3.2 P1 — 0050 + bounded reads

- `0050_skill_provenance.sql`: `company_skills.access_source_id
  TEXT` (nullable, FK-ish plain TEXT per house TEXT-mirror
  pattern — V-lane pins upstream column types from
  `@paperclipai/db` schema); `company_skill_sources`
  (id, company_id, access_scope, timestamps per upstream);
  `project_skill_sources` (company_id, source_id, project_id,
  uniques per upstream). Exact DDL pinned by V-lane against
  upstream schema bodies.
- Read op(s): restricted-row scan for the gate
  (`list_restricted_company_skills(company_id)` →
  id/key/slug/source_type/source_locator/access_source_id
  where access_source_id IS NOT NULL) + source-scope lookup
  for visibility (`list_company_skill_sources(company_id)`).
  Projection: `accessSourceId` added to `company_skill_from`
  (NULL legacy ⇒ null) + feeding SELECTs widened — flips
  class = E24-7-style projection asserts, authorized here.
- Board visibility bound (pinned): actor is board (gate
  already board-only) ⇒ visible iff access_source_id IS
  NULL (n/a — scan is restricted-only) OR source's
  access_scope == company. Project-permitted sources
  (decideReads) DEFERRED LOUD: treat as invisible (fail
  closed: assertSkill 404-equivalent ⇒ gate 422 provenance
  verbatim fires on overlap for project-scoped sources).
  Divergence recorded loud in §13.

## 4. Routes

### 4.1 L2 — logging only, zero route changes

Segment redaction applies inside `request_log_uri` for the
V-lane-pinned path shapes (exact segment-position matches,
not substring guesses): replace the secret segment with
nothing (collapse) or a pinned marker per §12. Query
redaction (Phase 26) composes unchanged. Unknown shapes
stay verbatim (deferred loud list in §13).

### 4.2 P1 — gate provenance half inside existing import

In `assert_local_import_source_allowed`, after roots check:
scan restricted rows; per skill compute protected roots
(managed `__versions__/<id>`, source-locator directory —
runtime-materialized path only if Rust substrate resolves
it, else §12-bound deferral for that root); overlap both
directions (as upstream); on overlap: board visibility
check (§3.2 bound) — visible ⇒ still 422 provenance
verbatim (upstream throws after assert passes; assert
failure surface = 404 `Skill not found` — pin: board actor
+ company-scope source always passes, so 404 unreachable on
this path; project-scoped ⇒ invisible ⇒ ??? upstream
assert throws notFound BEFORE the 422 — pin exact surface
from body: gate caller maps assertSkill notFound how? V-lane
opens caller `:6637` context + error mapping). No other
import behavior changes.

## 5. Tests

- L2 unit tests: each pinned shape redacts (board-claim,
  invite-style); ids/uuids in same positions on OTHER routes
  untouched; query redaction composes; existing Phase-26
  tests green.
- P1 store tests (new `phase27_store.rs`): 0050 round-trip,
  restricted scan filtering, source-scope lookup, company
  isolation, projection accessSourceId null-on-legacy.
- P1 route tests (extend `routes_skills_import.rs`): seeded
  restricted skill (local_path + locator under a temp root)
  + import from overlapping path ⇒ 422 provenance verbatim;
  non-overlap restricted skill ⇒ import proceeds (gate
  roots permitting); company-scope source visibility case;
  project-scope source case per §4.2 pin.
- Enumeration: 1287 + new − 0 flips outside §12-authorized
  projection class. 0049→0050 ledger flips (3 files) are
  §12-authorized by this contract §3.2 (named here).

## 6. Deferred loud / owner gates

- decideReads project visibility; access_source_id
  producers (source-granting import arms); runtime-materialized
  root if substrate absent (§12 bound).
- Standing: shared-tx (E24-2/E25-11), connection arm
  (E24-8), Blockers A–D, D1, D6, OAuth-AS, PG proof
  0006–0050, skills remote arms (SSRF), chat remainder.

## 7. Inventory block (verbatim append to phase11-inventory §24)

### 24. Phase 27 addendum (2026-12-09-phase27-contract)

| Slice id | Routes | Phase-27 classification |
|---|---|---|
| cross-cutting — path-segment log redaction (L2) | 0 new | PRESENT DIVERGENT-BOUNDED (request_log_uri redacts secret path segments on pinned route shapes; query redaction composes; unpinned shapes verbatim deferred loud; E26-2 path-segment carry discharged for pinned shapes) |
| skills-import-install — provenance (P1) | 0 new (inside import gate) | PRESENT DIVERGENT-BOUNDED (0050 access_source_id + company_skill_sources + project_skill_sources; gate provenance scan over restricted rows with protected roots + 422 verbatim; board-scope visibility bound — project decideReads visibility ABSENT-FEASIBLE deferred loud fail-closed; producers ABSENT-FEASIBLE deferred loud (rows never populated by routes yet); E25-2 discharged for gate+substrate) |

## 8. Acceptance gates (normative, Phase 27)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1287 tests enumerated, 0
   failed**. Final = 1287 + new (§5) − flips in §5-authorized
   classes only.
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes; audit 1 allowed chrono.
5. Both smokes PASS; scenarios 10/10 at 0.1.29.
6. Catalog unchanged 279/364 (INT recount).

### 8.1 Pins

Projection-class flips + 0050 ledger flips authorized by
§5; anything else = BLOCKED → §12 amendment first.

## 9. Coordinator defaults (stand unless §12 amends)

- E27-1: L2 segment form = drop segment (collapse `//`) —
  §12 may pin marker instead with rationale.
- E27-2: P1 visibility = board bound of §3.2 (company-scope
  visible; project-scope invisible fail-closed).
- E27-3: no producers shipped; substrate+gate only.
- E27-4: runtime-materialized root only if Rust resolves it
  today; else §12-bound loud omission for that root.

## 10. Research-lane obligations

V1 (L2): enumerate secret-segment routes (open handlers);
upstream log shapes if any. V2 (P1): upstream schema DDL
for the 3 objects (`@paperclipai/db` — find schema file),
`normalizeSourceLocatorDirectory` body, gate caller error
mapping for assertSkill-notFound, Rust runtime-materialized
path resolution existence. Contradiction = BLOCKED.

## 11. Amendment protocol (binding until close-out)

As Phase-26 §11.

## 12. Coordinator amendment (recorded pre-lane, 0.1.29)

Dated 2026-12-09 (architect lane). V1/V2 evidence
re-verified against opened bodies this session (Rust
`request_log_uri` + tests, board-claim/invite handlers,
gate + helpers, `company_skill_from` + feeders,
migrations 0047/0048; upstream `company_skills.ts`,
`company_skill_sources.ts`, gate `:3068-3086`,
`skill-access.ts:35-53`). Where §§1/3.2/4.2/5 conflict
with this block, this block governs. No §11 BLOCKED
fires: the L2 shape set is bounded (6), 0050 is inside
§3.2's own scope, and every flip is listed here BEFORE
lanes start (§8.1 route). Two contract errors corrected:
§3.2's assert-failure surface (E27-2) and §4.1's
"segment-position" wording (E27-1).

### E27-1 — CONFIRMED drop; exact-template pin (supersedes §4.1 position wording)

Segment form: drop the secret segment entirely, collapse
(no `//`, no marker — query-pair drop precedent,
`lib.rs:404-412`). Position-only pinning is WRONG twice:
segment 3 on `/api/companies/{cid}/…` is a company UUID
and on `/api/invites/{inviteId}/revoke` an invite UUID
(`routes_access.rs:117`, `path_uuid` + `get_invite_by_id`
`:1392-1397`, opened). Pin = exact templates on the raw
path (method-blind — `request_log_uri` sees only the
`Uri`; wrong-method hits on a pinned shape over-redact
log text only, no functional effect):

| # | Template (raw path) | Logged path |
|---|---|---|
| 1 | `/api/board-claim/{seg}` | `/api/board-claim` |
| 2 | `/api/board-claim/{seg}/claim` | `/api/board-claim/claim` |
| 3 | `/api/invites/{seg}` | `/api/invites` |
| 4 | `/api/invites/{seg}/accept` | `/api/invites/accept` |
| 5 | `/api/invites/{seg}/onboarding` | `/api/invites/onboarding` |
| 6 | `/api/invites/{seg}/onboarding.txt` | `/api/invites/onboarding.txt` |

`{seg}` = one non-empty raw segment (`[^/]+`): no
trailing-slash tolerance, empty segment no match,
deeper/unknown shapes verbatim. Raw `%2F` is not `/`,
so an encoded-slash token still drops whole. Handler
basis (all opened; segment is the credential — stored
only as `sha256_hex`, log replay = live capability):
1–2 `routes_auth.rs:54-55` routes, `sha256_hex` store
`:629`, `get_board_claim` `:643-654`, `claim_board_claim`
`:696-713`; 3–6 `routes_access.rs:118-119,178,182`,
`hash_token` lookup `:1448,:1702,:3814-3818`. Every
other `Path(` param in the server enumerated is an
id/lookup key (V1; re-verified spot bodies this session:
revoke above, board-claim pair). Composition: apply
segment redaction to the path first, then existing
logic unchanged (path-only predicates
`lib.rs:393,454-468` never match pinned shapes; query
`{token,code}` drop composes on the redacted path —
e.g. `/api/board-claim/abc?code=SECRET&next=/home` →
`/api/board-claim?next=/home`). Sole caller (TraceLayer,
pre-routing, `lib.rs:195-205`) unchanged.

AUTHORIZED FLIPS (§8.1-listed here; no other existing
assertion flips): (a) `request_log_uri_redacts_code_param`
(`lib.rs:2126-2133`, opened) — both asserts drop `abc`:
→ `/api/board-claim?next=/home` and `/api/board-claim`.
(b) `request_log_uri_redacts_token_on_arbitrary_paths`
(`lib.rs:2100-2103`, opened) — `/api/invites/pending`
now matches template 3: → `/api/invites` (its other
asserts unchanged). Untouched pins: live-events/preview
tests, `/api/cli-auth/challenges/<uuid>?token=` (query
drops, UUID segment stays verbatim), non-secret verbatim.

New L2 tests (§5 extended): all 6 templates redact, with
and without query (query composes); untouched verbatim:
`/api/invites/<uuid>/revoke`, `/api/companies/<cid>/events/ws`,
`/api/board-claim/<seg>/` (trailing slash),
`/api/board-claim/a/b`, `/api/invites/<seg>/skills/index`
(advertised-unregistered — deferred loud, §13 carry).
EXCLUDED by design (segment is not a credential;
handlers opened by V1): join-requests claim-api-key
(body secret), cli-auth trio (UUID + query/body secret),
routine-triggers publicId (HMAC headers), chat-webhooks
publicId+provider, runner connect UUID, plugin
wildcard, `agents/me/secrets/{key}` (secret NAME,
judgement EXCLUDED), `board-api-keys/{keyId}`.

### E27-2 — AMENDED: visibility bound stands, surface order corrected (supersedes §3.2 last sentence + §4.2 hedge)

Upstream body (`company-skills.ts:3081-3083`, opened):
on overlap `await visibility().assertSkill(...)` runs
FIRST and throws before the 422 line; caller `:6637`
has no catch, so the global handler maps verbatim.
§3.2's "404-equivalent ⇒ 422 fires" is therefore wrong
and is replaced: **invisible ⇒ 404
`{error:"Skill not found"}`; visible ⇒ 422 provenance
verbatim** (below). The §3.2 board bound still computes
visibility: visible iff a same-company source row exists
with `access_scope == 'company'`; project-scope,
orphaned (no source row — fail-closed parity,
upstream `company_skills.ts:43` comment), or
cross-company `access_source_id` ⇒ invisible
(decideReads deferred loud). §1's "board actor w/o
actor context = company+project-permitted" is
corrected: upstream `!actor ⇒ null ⇒ everything
visible` (`skill-access.ts:37,46-47`, opened) does NOT
apply — the Rust gate is board-only
(`require_company_board`, `routes_skills.rs:2728`) under
the §3.2 bound; divergence recorded loud. Consequence:
§5's project-scope route case expects 404, not 422.

### E27-3 — CONFIRMED: no producers

Substrate + gate only (§3.2/§9 stand). No writer ops;
tests seed rows via raw SQL on `store.pool()` (public,
`paperclip-db lib.rs:638`; precedent
`routes_skills_import.rs:80`, `phase26_store.rs:215`).

### E27-4 — RESOLVED INCLUDE: runtime root ships; NO root omissions

All three protected roots ship (upstream `:3075-3076`,
opened): `<managed>/__versions__/<id>` (`managed_skills_root`
`routes_skills.rs:2568-2572`, opened); runtime-materialized
`<managed>/__runtime__/<name>`, name = slug iff key
starts `paperclipai/paperclip/` else
`{slug}--{sha256(key)[0:10]}` (`:6055-6058` + `:653-656`
+ `:601-603`, opened; Rust `sha256_hex_first10`
`:2282-2287`, sha2 already a dep — no `__runtime__`
materialization needed, derivation only); source-locator
via `normalizeSourceLocatorDirectory` (`:2426-2430`,
opened) = `absolute_lexical` (`routes_skills.rs:2358`,
`path.resolve` parity) + basename `skill.md`
(case-insens) ⇒ dirname, only when `source_type ∈
{local_path, catalog}`. Root-omission loud list: EMPTY
(omissions are the §13 items under E27-2/E27-5).

### E27-5 — 0050 DDL pinned (bounded subset; supersedes §3.2 "uniques per upstream" + "timestamps")

`0050_skill_provenance.sql`, registered after 0049
(`MIGRATIONS` tail `lib.rs:215-218` pattern), house TEXT
style (0047 precedent), header records divergences loud:

```sql
ALTER TABLE company_skills ADD COLUMN access_source_id TEXT;
CREATE TABLE IF NOT EXISTS company_skill_sources (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  access_scope TEXT NOT NULL DEFAULT 'company' CHECK (access_scope IN ('company', 'projects')),
  created_at TEXT NOT NULL,
  UNIQUE (company_id, id)
);
CREATE TABLE IF NOT EXISTS project_skill_sources (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  source_id TEXT REFERENCES company_skill_sources (id) ON DELETE SET NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS project_skill_sources_source_project_idx
  ON project_skill_sources (company_id, source_id, project_id);
```

Header pins (upstream bodies opened:
`company_skills.ts:44` plain nullable uuid, NO FK —
orphan fail-closed is parity; `company_skill_sources.ts:9-47,50-75`):
(a) NO FK on `access_source_id`; (b) upstream partial
uniques NOT ported — they need
`repository_url/repository_id/tracking_ref/removed_at`
(company) and `workspace_id/repository_url/tracking_ref`
(project), all omitted with the producer columns
(deferred loud; `project_skill_sources` unread this
phase — E27-2 reads company sources only); (c) single
`created_at`, no `updated_at` (upstream has none —
§3.2 plural corrected); (d) `access_scope` CHECK is
house hardening over upstream's un-checked `$type`
(0047 CHECK precedent); (e) `UNIQUE (company_id, id)`
mirrors 0047. FK targets exist (`0001:29,109`); PG-sealed
deferred like 0047/0048 (§6 standing).

### E27-6 — Store ops pinned (L-DB lane; supersedes §3.2 signature prose)

House precedent: typed row + `*_from` helper
(`list_project_workspace_roots`, `lib.rs:3010-3023`,
struct `:6490-6502`, `text/opt_text/parse_uuid`
`:270-284`, opened). Exactly two new read ops, no writers:

- `pub async fn list_restricted_company_skills(&self, company_id: Uuid) -> StoreResult<Vec<RestrictedCompanySkillRow>>`
  — `pub id: Uuid, key: String, slug: String,
  source_type: Option<String>, source_locator: Option<String>,
  access_source_id: String` (String: `IS NOT NULL` in
  WHERE; `source_type` Option: 0048 column is nullable
  TEXT with no default, unlike upstream NOT NULL).
  SQL: `SELECT id,key,slug,source_type,source_locator,access_source_id
  FROM company_skills WHERE company_id = ? AND access_source_id
  IS NOT NULL ORDER BY id ASC` (upstream select+predicate
  `:3070-3072`; ORDER BY id pinned for determinism —
  upstream unordered).
- `pub async fn list_company_skill_sources(&self, company_id: Uuid) -> StoreResult<Vec<CompanySkillSourceRow>>`
  — `pub id: Uuid, access_scope: String`. SQL:
  `SELECT id,access_scope FROM company_skill_sources
  WHERE company_id = ? ORDER BY id ASC`.

Projection: add `"accessSourceId": opt_text(row, "access_source_id")?`
to `company_skill_from` (`lib.rs:23090-23116`, opened;
NULL legacy ⇒ null) and widen EVERY feeding SELECT —
confirmed unwidened today: `:12187` (list), `:12309`
(import re-read), `:12323` (get), `:12379` + `:12389`
(by-ref ×2), `:21435` (delete-guarded pre-delete).
DB lane MUST trace every remaining `company_skill_from`
call site (incl. `:21739` feeder and the narrow SELECTs
`:20773/:20944/:21513/:21681`) and widen each feeder —
`opt_text` on a missing column errors loud
(`InvalidData`, `:279-282`), so an unwidened feeder
fails tests, never silently nulls. Existing INSERTs
(`insert_company_skill`, `import_legacy_company_skill`)
omit the column ⇒ NULL, unchanged. Ledger flips
AUTHORIZED (§5 class, files pinned):
`crates/paperclip-db/tests/store.rs` (`:964` fn name →
`fresh_migrate_applies_0001_through_0050`, `:995-999`
latest → `0050_skill_provenance`),
`crates/paperclip-db/tests/phase13_store.rs` (`:271` fn
name, `:297` `versions[49]` → `0050_skill_provenance`),
`crates/paperclip-db/tests/phase19_store.rs` (`:163-176`
count 49→50 + latest). No other ledger assert exists
(opened grep this session).

### E27-7 — Gate provenance scan pinned (L-SRV/P1 lane; resolves §4.2)

In `assert_local_import_source_allowed`
(`routes_skills.rs:2654-2713`, opened), after the
approved-roots check (`:2705-2711` `Ok(())` site;
replace deferral doc `:2652-2653`): fetch restricted
rows + company sources ONCE via E27-6 ops; visible set =
ids with `access_scope == 'company'`. Per restricted
skill (id order = first-overlap-wins, upstream loop
`:3073-3086`): protected roots per E27-4; each root
`canonicalize(absolute_lexical(root))`, skip on error
(upstream realpath-catch-null `:3078`); overlap both
directions (`source_real == canon ||
source_real.starts_with(canon) || canon.starts_with(source_real)`
— component-wise `Path::starts_with` ≡ upstream
sep-suffixed compare; gate precedent `:2673,:2707`).
On overlap, surface order per E27-2: invisible ⇒
`Err(ApiError::not_found("Skill not found").into_response())`
(404 `{error:"Skill not found"}`, `error.rs:33,86-102`,
opened — this fn returns `Result<(), Response>` so NO
remap to 422, ever); visible ⇒ new
`provenance_response()` beside `:2491-2526`:
`gate_error_response(422, {"error":"Project-derived
skill files cannot be imported as a company-wide local
source. Fork the installed skill to retain project
access.","code":"skill_project_provenance_required","details":{"code":"skill_project_provenance_required"}})`
(verbatim `:3082-3083` + error-handler details shape).
Non-overlap restricted rows fall through to today's
`Ok(())` unchanged; cache/roots behavior untouched.
Route tests (§5 + pins): company-scope overlap ⇒ 422
verbatim; project-scope overlap ⇒ 404 `Skill not found`;
orphan-source overlap ⇒ 404; `__versions__` and
`__runtime__` overlap cases; non-overlap restricted ⇒
proceeds. Store tests (`phase27_store.rs` per §5):
0050 round-trip (raw-SQL seed), restricted filtering,
source lookup, company isolation, `accessSourceId`
null-on-legacy + populated projection.

## 13. Close-out dispositions (coordinator, 0.1.29)

- **L2 PASS exact (E27-1).** Six exact templates drop the
  secret segment (board-claim ×2, invites ×4); method-blind;
  position-only pinning rejected (UUID traps). E26-2
  path-segment carry discharged for pinned shapes.
- **P1 PASS substrate+gate (E27-2/E27-4/E27-6/E27-7).**
  0050 (access_source_id no-FK + 2 source tables; upstream
  partial uniques/producer columns omitted loud E27-5) +
  2 read ops + projection + gate provenance scan (3 roots,
  both-direction overlap, first-wins). Surface order per
  E27-2: invisible ⇒ 404 `Skill not found`; visible ⇒ 422
  provenance verbatim. No producers (E27-3): column NULL in
  production; decideReads visibility deferred loud
  fail-closed. E25-2 discharged for gate+substrate.
- **Reviews COMPLIANT both lanes; gap-fix zero edits**
  (all LOW; four §12-bound STOPs correctly not touched).
- **Carried LOWs loud:** non-canonical shapes (trailing
  slash/double-slash/dot-segments/encoded variants) log
  verbatim — 404-only shapes, §12 pin; advertised
  unregistered `/api/invites/{token}/skills/index` logs
  token — MUST gain a 7th template if ever registered
  (flagged loud); NULL source_type skips locator root
  (unreachable w/o producers); canonicalize-fail roots
  skipped (fail-closed); unsanitized slug in runtime root
  (false-deny only); `/`-canonicalizing root over-denies;
  fork INSERT omits access_source_id (latent); hashed
  runtime-name branch untested e2e; case-sensitive TEXT
  visibility compare (fail-closed); to_string_lossy root
  skip. Standing: shared-tx, connection arm, Blockers A–D,
  D1, D6, OAuth-AS, PG proof 0006–0050.
