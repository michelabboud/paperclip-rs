# Phase 38 contract — DL-B publish transaction (slice PUB) + HASH pin

Status: PINNED for implementation. E37-10 disposition: PINNED
(byte order, section 4) — no longer BLOCKED.
Inputs opened: upstream `skill-sources.ts:127-228,229-355`,
`skill-snapshot.ts:7-23`, `company-skills.ts:1967-1977,3522,3809-3927`,
`skill-package-store.ts:23-25,563-573`, shared
`agent-url-key.ts:10-18`, `types/skill-source.ts:14-34`;
Rust `skill_scan.rs:12-17,209-306,492-547`,
`paperclip-db/src/lib.rs:5346,7051,14183,14530,17845,17874,24339-24491,24513,24611,24846,26931`,
migrations `0048,0050,0051,0055`; phase-37 contract E37-10.
Golden vectors executed 2026-12-09: node v24.20.0 on upstream
`server/dist/services/skill-snapshot.js` (body identical to
src `:18`) + independent python `hashlib` recompute; byte-order
values below matched node wherever the two orders coincide.
Scripts: `/tmp/pl-e38-vectors.py`, `/tmp/pl-e38-vectors.mjs`.
Standing: fake fixtures only; in-memory SQLite only; no
destructive ops; `CARGO_HOME=/tmp/pl-cargo-home`; each lane
runs `cargo clippy --workspace --all-targets -- -D warnings`
on touched crates before handing back.

## 1. Slice PUB — what lands

One atomic publish of an already-completed scan
(`ScannedSkillSource`, `skill_scan.rs:282-300`) into
`company_skill_sources` (stamp), `company_skills` +
`company_skill_versions` (inline inventory), and
`company_skill_source_entries`, plus one in-tx activity row.
Storage-disabled inline scope only: versions carry full
`file_inventory_json`; the 0055 snapshot columns stay NULL;
no package store, no snapshots table (section 8).

Tx boundary (upstream parity): upstream `publish(tx,...)`
opens no tx (`skill-sources.ts:127`); callers own it
(create `:244`, refresh `:333`, with row lock + lease/revision
check at `:336-337`). Rust has no caller-held tx, so the ONE
db op owns the tx and performs the guard itself (E38-3).
`preparePackages` stays pre-tx upstream (`:242,331`); in
DL-B it is an empty map by definition (storage disabled,
`skill-package-store.ts:23`) and is NOT an input at all.
Post-commit activity flush (`publishCommittedActivity`,
`:260,344`) is DL-C caller concern; the op returns ids/counts.

## 2. Exact step order (inside the tx, upstream order)

0. `SET CONSTRAINTS ... DEFERRED` (`:128`): PG-only; SQLite
   no-op (skip when `sqlite`, pin E38-2).
1. Repository-mode empty-package reject (`:130-131`):
   mode=repository, skills>0, and repo-package error or no
   repository files -> unprocessable, verbatim message.
2. Repository hash + snapshot compat-writer (`:133-144`):
   DL-B divergence — compat writer SKIPPED (no snapshots
   table); `repositorySnapshotId` stays NULL (E38-22). The
   repository HASH is still computed (server-side, E38-9)
   when any selected non-error candidate exists (`:134`).
3. Load previous entries for company+source (`:145`).
4. Warnings seed: dedup(scan.warnings + repoPackage.warnings)
   (`:147`); per-candidate pushes appended in loop (E38-19).
5. Selected-not-found validation (`:151-153`): any chosen
   path neither scanned nor previously entered ->
   unprocessable verbatim.
6. Per candidate, in scan order (`:154-209`): selection
   derivation (server, E38-6); skill match by prev-entry
   `skillId` only (`:155,158-159`, E38-7); selected+no-error
   branch: hash, skill write-or-skip, version mint iff
   changed (`:160-196`, E38-9..E38-15); else metadata-state
   patch on linked skill (`:197-200`, E38-18); warnings
   pushes (`:201-205`); entries upsert-overwrite (`:206-208`,
   E38-16).
7. Removed reconcile (`:210-216`, E38-17): prev-not-scanned
   entries -> `present=false`, selection selected|excluded,
   `error=null`; linked skill state `removed`. Entries are
   never deleted.
8. `bindRestore` loop (`:217-220`): SKIPPED in DL-B
   (prepared empty; E38-22).
9. Source stamp (`:222-225`, E38-20), revision+1.
10. Audit insert in-tx (`:226`, E38-21); return counts.
Any throw rolls back EVERYTHING above (no partial entries,
skills, versions, stamp, or activity). Refresh error-row
write (upstream `:349-352`, separate tx) is DL-C, not here.

## 3. Operation placement (db op vs server service)

Rejected: composing existing pool ops server-side (all are
autocommit: `upsert_skill_source_entry lib.rs:24435`,
`set_skill_version_package :24484`, `log_activity :5373` —
cannot join one tx), and `_on` variants + server-held tx
(no exposed tx handle; splits atomicity). Pinned split:

- DB lane: ONE `Store` op owns the tx and all SQL:
  `publish_skill_source_scan(company_id, input)`.
  It does NO policy: no hash, no selection derivation, no
  key minting. It DOES do in-tx read-modify-write: source
  guard/insert, prev load, validations (steps 1,5), skill
  match + changed decision, metadata merge, ref/access
  resolution, version mint, entries overwrite, removed
  reconcile, stamp, activity. Inputs are db-native types
  (no `skill_scan` import — db cannot depend on server).
- Server lane: `services/skill_publish.rs` —
  `publish_skill_source_scan(store, PublishServiceInput)`
  maps `ScannedSkillSource` + prev entries (pre-read via
  `list_skill_source_entries lib.rs:24339`) to the db input:
  selections, hashes, keys/slugs, overlays, trust, markdown,
  serialized inventory/inspection, warnings pre-dedup vec.
  Error mapping: db `InvalidData("selectedPaths"|"repositoryPackage", msg)`
  -> `PublishServiceError::Unprocessable(msg)`; `Conflict`
  -> `Conflict(msg)`; `NotFound` -> `NotFound(msg)`; other
  `StoreError` -> `Store(String)` (DL-C maps to HTTP).

DB types (all in `paperclip-db`, near `NewSkillSourceEntry`
`lib.rs:17874`):

```rust
pub enum PublishSourceTarget {
  Insert(NewSkillSourceForPublish), // create path (:247-250)
  Existing { expected_revision: i64,
             expected_lease_token: Option<String> }, // refresh (:336-337)
}
pub struct NewSkillSourceForPublish {
  pub id: Uuid, pub repository_id: Option<String>,
  pub repository_url: String, pub full_name: String,
  pub package_mode: String, pub tracking_ref: String,
  pub connection_id: Option<String>, pub access_scope: String,
  pub import_new_skills: bool, pub refresh_user_id: Option<String>,
  pub refresh_agent_id: Option<String>,
  pub refresh_local_trusted: bool, pub refresh_grant_id: Option<String>,
}
pub struct PublishSourceStamp { // server from scan+caller params
  pub repository_id: String, pub repository_url: String,
  pub full_name: String, pub package_mode: String, // skills|repository
  pub repository_package_json: Option<String>, // null when absent (:223)
  pub tracking_ref: String, pub excluded_folders_json: String,
  pub commit_sha: String, pub tree_sha: Option<String>,
  pub repository_package_invalid: Option<String>, // step-1 verbatim msg
}
pub struct PublishCandidateInput {
  pub path: String, pub name: String,
  pub description: Option<String>, pub error: Option<String>,
  pub selection: String, // server-derived (E38-6)
  pub inspection_json: Option<String>,
  // selected&&!error only (else None):
  pub hash: Option<String>, pub new_skill_key: Option<String>,
  pub slug: Option<String>, pub markdown: Option<String>,
  pub file_inventory: Option<Value>, // serialized array (E38-11)
  pub metadata_overlay: Option<Value>, // synced-branch keys (E38-13)
  pub trust_level: Option<String>,
  pub access_from_source: bool, // stored access_scope == 'projects'
}
pub enum PublishActor { Agent(Uuid), User(String), System }
pub struct PublishSkillSourceScanInput {
  pub target: PublishSourceTarget, pub stamp: PublishSourceStamp,
  pub candidates: Vec<PublishCandidateInput>, // scan order
  pub selected_paths: Vec<String>,
  pub actor: PublishActor,
  pub audit_actor_type: String, pub audit_actor_id: String,
  pub warning_count_pre_dedup: usize, // E38-19
}
pub struct PublishSkillSourceScanOutcome {
  pub imported: Vec<Uuid>, pub updated: Vec<Uuid>,
  pub unchanged: usize,
  pub per_candidate: Vec<PublishCandidateOutcome>, // scan order
}
pub struct PublishCandidateOutcome {
  pub path: String, pub skill_id: Option<Uuid>,
  // Imported | Updated | Unchanged | NotSyncing | UpdateFailed | NoSkill
  pub outcome: PublishCandidateKind,
}
```

Invariants the op enforces fail-loud (`InvalidData`):
selected-without-hash/markdown/inventory/overlay/key ->
`InvalidData("candidate", ...)`; invalid stored
`source_metadata_json` (unparseable/non-object) ->
`InvalidData("metadata", ...)` rollback (mirrors
`opt_json_or_null` projection loudness, `lib.rs:26953`).
Server guarantees shape; DB lane tests feed literals.
Gap-fix pre-write caps (before the tx): candidates
<=10000; per candidate markdown <=100 MiB, file_inventory
array <=10000 files with summed content <=100 MiB
(anything else `InvalidData`), mirroring sibling
`publish_skill_file_version` and upstream
`skill-snapshot.ts:4-5`.

Input mapping (server, per `skill-sources.ts:160-175,187-193,222-225`):
`stamp.*` <- scan fields verbatim (`package_mode` =
`scan.packageMode ?? 'skills'`); `tracking_ref` HEAD rule is
DB-side against the stored row (E38-20). Per candidate:
`name/description/error/path` verbatim; `inspection_json` =
serde of `SkillPackageInspection` with upstream keys
`{commitSha?(omit None), files[{path,kind,sizeBytes,encoding,
executable}], requirements|null, references[{fromPath,target,
resolvedPath,kind}], warnings}` (`types/skill-source.ts:14-34`);
`hash` per E38-9; `new_skill_key` per E38-8 (server passes
`source_revision_for_key`: stored revision, 0 on insert path
matching upstream inserted-row revision); `slug` =
`normalize(name) || 'skill'`; `markdown` = content of first
file with path exactly `SKILL.md` (`:170`, E38-14);
`file_inventory` = omit-rule serialization (E38-11);
`metadata_overlay` keys `{sourceKind:'github',
hostname:'github.com', owner, repo, trackingRef, repoSkillDir,
skillSourceId, skillSourcePath, skillSourceState:'synced',
snapshotHash, packageMode, trustLevel}` (`:165-168`, owner/repo
= `fullName.split('/')` `[0]/[1]`, repoSkillDir = posix dirname
or `''`); `trust_level` from candidate files in skills mode,
repository files in repository mode (`:169,174`):
any kind=script|executable -> `scripts_executables`, else any
kind=asset|other -> `assets`, else `markdown_only`.
`access_from_source` <- pre-read source `access_scope`.

## 4. HASH decision (E37-10 PINNED: byte order)

Algorithm (upstream `skill-snapshot.ts:16-23`, port verbatim
except sort): sha256 hex lowercase; files sorted by `path`;
per file append `JSON.stringify([path, Boolean(executable),
byteLen])` as utf8, then raw `skillFileBytes` (base64 decode
iff `encoding==='base64'` else utf8 bytes, `:7-9`). No
separator; `kind` excluded. Rust home: `skill_snapshot_hash`
in `skill_scan.rs` beside `skill_file_bytes:516-524` (reuses
it); header via `serde_json::to_string(&(path, executable,
len))` — compact, matches JS incl. quote/unicode (V5/V6 pin
it). `sha2` already a server dep (`Cargo.toml:38`); db never
hashes. Repository mode: `repoHash = skill_snapshot_hash(
repositoryFiles)`, per-skill `hash = sha256hex(repoHash +
':' + path)` (`skill-sources.ts:135,161`, V11).

DECISION: BYTE order (Rust `str` Ord = UTF-8 byte order;
stable sort, input-order-insensitive incl. duplicate paths).
Rejected: pure-Rust en-US ICU-subset collator — large,
still diverges on non-ASCII/composed/dup paths and ICU
version drift (upstream itself is input-order-dependent when
`localeCompare==0`, e.g. composed vs decomposed é). Precedent:
scan root sort already byte order (`skill_scan.rs:12,1850`).
Recorded divergence (MEDIUM, accepted): hashes differ from
TS whenever byte != locale order — in practice any skill
mixing `SKILL.md` with lowercase files (V9). Internally
consistent (Rust compares Rust stamps). BLOCKER only if a DB
is ever shared with/migrated to upstream TS: TS would see
`changed` every refresh (spurious mints, V11 snapshot lookup
misses). Revisit trigger: shared-DB requirement appears.
Fingerprint: NONE exists upstream (no fingerprint field);
the sole change detector is `metadata.snapshotHash`
equality (`:176`). `snapshotHash` lives ONLY in
`source_metadata_json` under key `snapshotHash` (E38-13);
there is no hash column and no fingerprint column to add.
Known LOW divergence kept: invalid base64 decodes empty in
Rust (`skill_scan.rs:520`) vs JS lenient-ignore; unreachable
for scan-produced files.

Golden vectors (Rust MUST produce the byte column; locale
column is upstream-observed divergence evidence, node24):

| id | files (path, content, flags) | byte (PINNED) | locale (observed) |
|---|---|---|---|
| V0 | _empty_ | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` | same |
| V1 | SKILL.md=`hello\n` | `383df325b6e43c83be69a4e3baf45b4f09a6590226d961a617334242a037e643` | same |
| V2a | a.txt=`x` | `17b1fcbb35e80a7050e160b931b0500cc7a0651c370ad9727f3c808ddb4927e4` | same |
| V2b | a.txt=`x` exec | `98417a91d83bec5f1f7153d19fcd94c1cf97a8a8a16b9da34b808fe5cfefd7a3` | same |
| V3 | a.txt=`hello` utf8 = base64(`hello`) = kind=script | `0d73467c3395db1f3767a4c43f80bb801ab065c60d9df6b8aaf3ee33aafc37c9` | same |
| V4 | a.txt=empty | `5410dc2b79d0b2aae1e9c16dc9fc1fdb8e009a2809914527dd3c49cd14ecc039` | same |
| V5 | `we"ird.md`=`q` | `0f68d56f730d47aa425847ffff53233a55906b0813cb739261fd1aa4bb676000` | same |
| V6 | ünïcode.md=`héllo` | `8cdc1324c9290baafe2b6a759c4d43328b34eeec4f1e00be113e116770cd38eb` | same |
| V7 | SKILL.md=`# A\n`, scripts/run.sh=`echo hi\n` exec | `d45b70e960ab13b6b2d63d1c46988fb271e04c9ed21939bbe0be1266b3d02b78` | `e0b8f60a670af60c97dca1f2aead905806179cdb6a3df837ab502203c91c6edd` |
| V8 | A.md=`A`, Z.md=`Z`, a.md=`a` (any input order) | `cc5d4fcd4a25aba6d7c7181314227fa23de79cef1fbaa21939ebebc1bf3e6f99` | `8d1616f9eb23f254fd54875fd4042e936f245084fb97f9a326ef3be23a9823b0` |
| V9 | SKILL.md=`s`, a.txt=`t` | `4ceee58a45ee4808d866437f79e3b14a9d83bbda092270ecb43a515004f66568` | `3dc682842df82cc131dea0c56e8fe9fcef29f7f183e6289bcdf6adcfa72ac63d` |
| V10 | bin.dat=base64(00 01 02) | `8809efa890c515b016fc2d8e10fed48617334f530bfa63d035b733799912cbc4` | same |
| V11 | repoHash over V9 files; skill `skills/a/SKILL.md` | repo=`4ceee58a…f66568`; skill=`7488ab3023203475ae3d9dabc1b84b62c065c8a3a04181fe116f1d08eaeb696d` | repo=`3dc68284…df6adcfa72ac63d`; skill=`39ef54abf879e4f47673a4ca81b69ab0d345d67d4be65e62578d0b7ccec45b0e` |

## 5. Pins E38-*

- E38-1 TX: single `BEGIN IMMEDIATE` (sqlite) / deferred +
  `pg_advisory_xact_lock(hashtext('publish_skill_source_scan:
  {company}:{source}'))` (PG, sealed) tx wraps steps 1-10;
  any error -> rollback, zero partial writes incl. activity.
  Mirrors `import_legacy_company_skill lib.rs:14197-14206` /
  `begin_skill_source_worker_tx :15327`. No migration needed
  (0048+0050+0051+0055 carry every column).
- E38-2 CONSTRAINTS: step 0 PG-only; sqlite skip. No-op note
  in code comment at the site.
- E38-3 SOURCE GUARD/INSERT: `Existing` re-reads row in tx;
  `expected_revision` mismatch, lease token mismatch, or
  lease expired -> `Conflict('Source refresh expired or
  changed. Try again.')` verbatim (`:337`); absent source ->
  `NotFound('Skill source not found.')`. `Insert` INSERTs
  (:247-250 values; `last_attempt_at=now`, revision 0);
  unique clash -> `Conflict('This repository and branch are
  already in Sources. Manage its skills there.')` (`:251`).
- E38-4 STEP ORDER: section 2 verbatim; validations in-tx;
  entries written per candidate in scan order.
- E38-5 REPO-EMPTY: `stamp.repository_package_invalid=Some`
  -> `InvalidData('repositoryPackage', msg)` verbatim
  (`:131`, server sets msg = repoPackage.error ??
  'Repository package has no files. Scan it again before
  importing.'); checked only when skills>0 (server encodes
  the skills>0 condition into Some/None).
- E38-6 SELECTION (server pure, `:156-157`): selected if in
  selectedPaths; else excluded if `(selectionReviewed &&
  (prev exists || source_revision==0)) || prev.selection==
  'excluded' || excludedFolders matches (!folder ||
  path.startsWith(folder+'/'))`; else new. Create passes
  reviewed=true, refresh `Boolean(selection)` (DL-C callers).
- E38-7 SKILL MATCH: via prev entry `skillId` -> in-tx
  company-scoped skill read (`:158-159`; Rust
  `get_company_skill lib.rs:14255` shape, in-tx SQL).
  Dangling/absent -> no current (insert path). NEVER lookup
  by key/path. Existing key preserved (`:163`).
- E38-8 NEW KEY (server, `:121-125`): identity =
  sha256hex(`{repositoryId}:{sourceId}` + (`:{revision}` iff
  revision!=0) + `:{path}`)[..16]; key =
  `github/{repositoryId}/{identity}/{normalize(name)||'skill'}`.
  `normalizeAgentUrlKey` port (`agent-url-key.ts:10-18`):
  trim, lowercase, runs of non-`[a-z0-9]` -> `-`, trim `-`,
  empty -> None. Test vectors in section 7.
- E38-9 HASH: section 4. Server computes per selected
  non-error candidate; repo mode second-level (V11).
- E38-10 CHANGED/MINT (`:176,186-196`): `changed =
  current==null || current.currentVersionId==null ||
  stored.metadata.snapshotHash != hash`. Mint iff changed.
  `imported` iff no prior current skill row, `updated` iff
  current existed and changed, else `unchanged++`.
- E38-11 VERSION VALUES (`company-skills.ts:3888-3921`
  storage-disabled arm `:3853,3902,3909`): label =
  `GitHub {commit_sha[..8]}`; revision = MAX+1 per skill;
  `file_inventory_json` = `p10_encode` of server array
  [{path,kind,content,encoding?(iff Some),executable?(iff
  true)}] in candidate order (`:1967-1977`); author:
  Agent->author_agent_id, User->author_user_id, System->
  both NULL (`:3910-3911`); `migration_at=now` RFC3339;
  `repository_snapshot_id/repository_skill_path/
  package_snapshot_id/package_file_map = NULL`; flip
  `current_version_id` + skill `updated_at=now` same tx.
  No retention/notify side effects in DL-B (DL-D).
- E38-12 SKILL WRITE (`:170-184`): changed+current -> full
  UPDATE {name, description, markdown, access_source_id
  (E38-15), source_type='github', source_locator=
  repository_url, metadata=merged (E38-13), updated_at=now};
  no current -> INSERT {+company_id, key=E38-8, slug,
  categories '[]', sharing 'company', created/updated=now};
  unchanged+current -> metadata/trust patch ONLY iff stored
  state != 'synced' or stored trust != new trust (no
  updated_at bump); else NO skill write. DIVERGENCE:
  upstream `installCount=1` (`:179`) and skill-level
  `fileInventory[{path,kind}]` (`:173`) have NO Rust columns
  — dropped loud; versions carry inventory.
- E38-13 METADATA: stored JSON object merged with overlay
  (upstream spread `:165`); unknown keys preserved.
  `snapshotHash`, `sourceRef`, `trustLevel` live INSIDE
  `source_metadata_json` (no trust_level/source_ref columns
  in Rust — 0048 header records the omission). DIVERGENCE
  loud. DB resolves `ref`+`sourceRef` in-tx: retained iff
  stored.snapshotHash==hash && stored.current_version_id
  non-null, else `commit_sha` (`:166,172`); writes both
  `metadata.ref` and `metadata.sourceRef`.
- E38-14 MARKDOWN: first file path exactly `SKILL.md`
  (`:170`); missing on selected non-error -> server error
  `Unprocessable` pre-tx (scan guarantees; fail loud).
- E38-15 ACCESS: `access_from_source` -> source.id; else
  current.access_source_id ?? NULL (`:171`, DB-side in-tx).
- E38-16 ENTRIES OVERWRITE (`:206-208`): in-tx INSERT ...
  ON CONFLICT(source_id,path) DO UPDATE SET
  name/description/inspection_json/skill_id/selection/
  present/error VERBATIM. The written skill_id is the
  upstream `skillId` variable (`:158` seeded from the prev
  entry, replaced only by a newly created skill `:180`):
  a dangling prev id with no resolved current is RETAINED
  on the error/not-selected arms; NULL only when no prev
  entry and no skill resolved. NOT pool
  `upsert_skill_source_entry` COALESCE semantics
  (`lib.rs:24418-24419`) — publish must overwrite.
  AMENDED (gap-fix): the original pin ("may clear to
  NULL") misread `:158`; code+tests now follow upstream.
- E38-17 REMOVED (`:210-216`): in-tx prev-not-scanned ->
  present=0, selection = selected if in selected_paths else
  excluded (never new), error=NULL; linked skill metadata
  merge {skillSourceId, skillSourcePath, 'removed'}.
- E38-18 NON-SYNCED STATES (`:197-200`): selected-not-error
  false branch with current skill -> metadata merge
  {skillSourceId, skillSourcePath, skillSourceState:
  'not_syncing' if selection!=selected else 'update_failed'};
  no other skill field touched, no updated_at bump.
- E38-19 WARNINGS: server vec = dedup(scan.warnings +
  repoPackage.warnings) then per selected candidate in scan
  order: error push `'{path}: {error}'` iff error&&selected
  (`:201`); inspection warnings containing 'not included'
  or 'couldn’t be included' (`:203`); references as
  `'{resolvedPath} — Referenced by {path}; not included.'`
  (`:204`). Audit `warningCount` = len BEFORE final dedup
  (`:226`); service return = dedup-preserve-first (`:227`).
- E38-20 STAMP (`:222-225`, overwrite all): repository_id/
  url, full_name, package_mode, repository_package_json,
  tracking_ref (stored 'HEAD' preserved else stamp value),
  excluded_folders (PARAM value), last_success_at=now,
  last_scan_commit, last_scan_tree_sha ?? NULL, last_error=
  NULL, revision=stored+1, lease_token/lease_expires_at=
  NULL, failure_count=0, next_sync_at=now+5m. Columns exist
  (`0051:41-52`); raw SQL in-tx (DetailRow projection
  widening NOT in DL-B). Refresh-only extra stamp (`:339-341`)
  excluded (DL-C).
- E38-21 ACTIVITY: in-tx INSERT activity_log mirroring
  `lib.rs:14585-14601`: entity_type='company_skill_source',
  entity_id=source_id, action='company.skill_source_refreshed',
  details={commit, importedCount, updatedCount, unchanged,
  warningCount} redacted (`:226`; entity via
  `routes/company-skills.ts:366-369`), actor from input.
- E38-22 REPOSITORY MODE (DL-B): SUPPORTED inline — per-skill
  candidate.files inventory + V11 hash; snapshot cols NULL;
  compat-writer (`:136-144`) and bindRestore (`:217-220`)
  skipped; packageFileMap skipped. DIVERGENCE: repo files
  outside skill folders not persisted. Storage-disabled
  makes prepared/bindRestore no-ops upstream too (`:42`).
- E38-23 REPLAY: republish same scan+selections -> all
  unchanged (no new versions), entries re-upserted verbatim,
  stamp still advances (revision+1, times), audit appended.
  NOT a no-op publish (upstream parity). Replay requires
  fresh expected_revision (E38-3).
- E38-24 RETURN: outcome ids/counts per candidate in scan
  order (Imported includes formerly-dangling skillId
  replacements); server attaches deduped warnings (E38-19).
- E38-25 ERRORS verbatim: selected-not-found 'A selected
  skill was not found in this repository scan.' (`:152`);
  repo-empty per E38-5; key clash -> Conflict (company,key
  unique) rollback.
No BLOCKED pins. E37-10 resolved by section 4 decision.

## 6. Lanes (disjoint; DB alone first)

- Lane DB38 (FIRST, alone): `crates/paperclip-db/src/lib.rs`
  ONLY (section-3 types + `publish_skill_source_scan`),
  `crates/paperclip-db/tests/phase38_store.rs` (new; copy
  phase37 harness `phase37_store.rs:1-118`: memory store,
  raw source seed). No server files, no migration.
- Lane SVC38 (AFTER DB38 green): 
  `crates/paperclip-server/src/services/skill_publish.rs`
  (new: service fn, selection, newSkillKey+normalize port,
  mapping, warnings, inline tests),
  `services/skill_scan.rs` (`skill_snapshot_hash` + golden
  vector tests; `#[cfg(test)] pub(crate)` visibility bump
  for fakes `skill_scan.rs:2443+` ONLY if a composition test
  needs the rig — same lane owns the file),
  `services/mod.rs` (one registration line). No db files,
  no new deps (`sha2`+`serde_json` present both crates).
Coordinator runs DB38 tests green before dispatching SVC38.

## 7. Test plan

DB38 (`phase38_store.rs`, literal inputs, fake hash strings;
reads via `list_skill_source_entries lib.rs:24339`,
`list_skill_versions :24297`, `get_company_skill :14255`,
raw source SELECT for stamp cols):
1. Round-trip create (Insert target): 2 selected candidates
   -> skills+versions(rev1, label, null snapshot cols,
   migration_at set, inventory verbatim), entries present,
   source rev1 + stamp fields, activity row counts.
2. Republish no-change (Existing, same hashes): unchanged
   count, NO new versions, current_version_id stable,
   entries re-upserted, source rev+1, second audit row.
3. Changed hash on one: rev2 minted+flipped, other unchanged;
   sourceRef retained iff hash equal (both arms asserted via
   metadata.sourceRef); unknown metadata keys preserved.
4. Unchanged-but-state/trust patch: seed state=not_syncing,
   republish same hash -> metadata synced, no new version,
   updated_at untouched by patch (assert vs full branch).
5. Selection outcomes via entries: deselected linked skill
   -> not_syncing; selected+error -> update_failed + error
   recorded; new/no-link candidate -> NoSkill, no skill row.
6. Removal reconcile: prev skill dropped from scan ->
   present=0, selection excluded (and selected-arm via
   selected_paths), error NULL, skill state=removed; entry
   row retained.
7. Rollback: candidate 2 key clash (pre-seeded skill owning
   candidate 2's new_skill_key) -> Conflict; assert ZERO
   writes from candidate 1, stamp, entries, activity.
   Selected-not-found -> InvalidData + zero writes.
   Revision/lease guard mismatch -> Conflict + zero writes.
8. Insert-target clash (dup url/ref) -> Conflict verbatim;
   cross-company source id -> NotFound.
9. Entry overwrite retains dangling skill_id (prev
   linked, now dangling/no-current + error candidate, and
   not-selected arm) verbatim per upstream `:158`;
   selected non-error create replaces it with the new
   skill id (E38-16 as amended).
10. Stamp details: HEAD tracking preserved; tree_sha null
    arm; failure_count reset from seeded 3; lease cleared;
    next_sync_at = last_success_at+5m (parse both).

SVC38 (inline `#[cfg(test)]` in `skill_publish.rs` +
`skill_scan.rs` golden tests; construct
`DiscoveredSkill`/`ScannedSkillSource` literals; store =
`connect_memory`):
1. HASH vectors V0-V11 byte column verbatim (incl. V3
   utf8==base64==kind, V8 input-order permutations, V11
   second-level). Failing-without: V8/V9 byte-vs-locale.
2. Selection matrix E38-6: each arm (selected; reviewed+
   prev; reviewed+rev0 no-prev; prev excluded sticky;
   folder match incl. empty-folder-matches-all; new).
3. newSkillKey vectors: rev0 (no `:revision` segment),
   rev>0 segment, slug normalize edges ('My Skill!' ->
   'my-skill'; '!!!' -> 'skill' fallback; trim/case/delims).
4. Mapping: trust arms (script/exec > asset/other >
   markdown_only; repo-mode trust from repositoryFiles);
   markdown missing on selected -> Unprocessable;
   inspection_json key shape; inventory omit-rules
   (encoding None omitted, executable false omitted).
5. Warnings E38-19: seed dedup, error push, not-included
   filter (both spellings), reference format, final dedup
   order in service return; audit warningCount pre-dedup
   (read activity details).
6. End-to-end: literal scan -> publish (SVC fn) -> assert
   skills/versions/entries rows (create, no-change replay,
   changed mint, removal) mirroring DB38 1-3/6 through the
   real mapping. Optional rig composition (scan->publish)
   only if fake extraction stays in-lane trivial.
7. Repo mode: V11 hash stamped in metadata.snapshotHash;
   version snapshot cols NULL; repo-empty -> Unprocessable.

Gates: `cargo test` touched crates green; clippy
`-D warnings` clean; fmt clean; memory SQLite only; zero
network/git/process in tests (fakes/literals only).

## 8. Non-goals (binding, DL-C/DL-D)

Package store (`preparePackages`/`bindRestore`/manifests);
snapshots table + version FKs + compat-writer; repository
`packageFileMap` derivation; real GitHubRead/git-snapshot
adapters + audit delegate; create/importFromUrl/preview/
discover/refresh route+worker wiring and refresh error-row
(E38-3 guard inputs exist; callers are DL-C); delivery-work
notify + committed-activity flush; retention sweeps;
project-binding publish arms; `install_count`/skill-level
`fileInventory`/`trust_level`/`source_ref` columns (E38-12/13
divergences stand until a widening migration phase);
PG mirror (sealed per 0055 precedent).

## 9. Dispositions

- E37-10 CLOSED by section 4 (byte order + V0-V11 fixtures).
- trustLevel/sourceRef: metadata keys (E38-13), not columns.
- Repository mode: supported inline (E38-22), not rejected.
- newSkillKey + normalize: server `skill_publish.rs` (E38-8).

## 10. Close-out dispositions (coordinator, 0.1.40)

- **PUB PASS as bounded (E38-1..E38-25).** One DB op
  (`publish_skill_source_scan`) owns the transaction in
  exact upstream step order (guard → repo-empty →
  selected-found → per-candidate mint/skip → patches →
  verbatim entries overwrite → removed reconcile → stamp →
  in-tx activity); rollback is tx abort with zero partial
  writes (mutation-proven). Server `skill_publish.rs` owns
  selection derivation, keys/slugs, hash, inventory
  omit-rules, overlay keys, warnings. Contract snippet
  correction ratified: DB lane added `source_id` to the
  `Existing` variant (snippet was unaddressable).
- **HASH PINNED byte-order (E38-9/§4) — E37-10 CLOSED.**
  ICU-subset rejected; divergent vectors V7/V8/V9/V11
  recorded with byte values asserted. `snapshotHash` lives
  only in `source_metadata_json.snapshotHash`; no upstream
  fingerprint exists. WARNING standing: never point this
  hash at a TS-shared DB (would spurious-mint every
  refresh under locale order).
- **Reviews:** 0 BLOCKER. All 3 MEDIUMs FIXED by gap-fix
  with mutation proofs: (1) pre-write size caps in the DB
  op (candidates/markdown/inventory, InvalidData fields);
  (2) dangling `skill_id` retained per upstream (contract
  E38-16 amended by gap-fix); (3) trust-patch arm test
  (synced + trust-change patches without mint).
- **Unresolved carried to DL-C (loud):** caps `InvalidData`
  fields map in `skill_publish.rs` to `Store(String)`, not
  Unprocessable — HTTP disposition is DL-C. DL-C must-fix
  guards: never accept a wire-supplied hash (DB trusts
  caller string); derive `PublishActor` from auth (agent
  author not company-verified today).
- **Carried LOWs loud:** invalid-base64 hashes as empty
  (direct-caller only); kind excluded from hash (upstream
  parity); removal UPDATE by id only (safe by scoped
  construction); lease None/>now boundary pin; empty-string
  skill error unreachable via scan; removed-reconcile
  HashMap order; PG branch sealed untested; fullName-null
  overlay; markdown/key-clash messages unpinned (variants
  pinned).
- **Gates (0.1.40):** fmt clean; enumeration exactly
  1502; full workspace 1502 passed / 0 failed; clippy
  clean; audit 1 allowed chrono; catalog unchanged
  285/373 exact (no routes/migration); both smokes PASS;
  scenarios 10/10 (both binaries built). Disk: hygiene
  hold honored — coordinator gates ran only after disk
  recovered past 50G free (68G at gate start, pre-gate
  `cargo clean` per standing lesson).
- Standing: DL-C create/importFromUrl wiring (+ caps→422
  mapping, wire-hash ban, actor-from-auth), DL-D real
  adapters (GitHubRead HTTP, git snapshot subprocess,
  limiter wiring, audit delegate E37-9), snapshots
  table + package store, Blockers A–D, D1, D6, OAuth-AS,
  PG proof 0006–0055.




