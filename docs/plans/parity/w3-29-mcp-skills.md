# W3-29 — MCP connection skills review + agent files

Frozen from the W3-29 research workflow (12 angles + critic + synthesis; all
parts read). TS bodies named below are the authority — read them directly
before coding each step; this plan pins scope and the critic corrections.

TS sources: `server/src/routes/mcp-skills.ts` (142 lines, 5 routes),
`server/src/services/mcp-skills.ts`, `packages/shared/src/mcp-skills.ts`,
`server/src/services/tool-gateway.ts` (`readVerifiedMcpSkillFile` :6693,
`readConnectionSkillFile` :12437, `readConnectionSkillForReview` :12456,
`resolveRunContext` :2381), schema `packages/db/src/schema/tool_access.ts`
(:867, :1038), migration `0474_milky_wolf_cub.sql`, tests
`server/src/__tests__/mcp-skills.test.ts`.

There is **no** `company_mcp_skills` table. Approve creates **no**
`company_skills` row and installs nothing — it flips status bound to the
manifest digest. Delivery to agents is a per-run ephemeral bundle (W3-29c).

## Decisions

- D1 Scope (smaller chunk, standing pattern): tables + store lifecycle +
  board routes (list/content/approve/decline) + agent files route +
  verified-cache reads. LIVE MCP transport (discovery `server/discover` +
  `skills/list`, `resources/read` on cache miss, `skills/get` refresh,
  run-start bundle) is **deferred to W3-29b/c**, loudly, in the module
  header. Cache hits serve real verified bytes today.
- D2 Tables mirror TS 0474 exactly (SQLite types): `tool_mcp_skills`
  18 cols (uuid→TEXT PK, company/connection TEXT FK cascade to
  companies/tool_connections, skill_uri/name TEXT NOT NULL, description
  TEXT NOT NULL DEFAULT '', frontmatter TEXT NOT NULL JSON, manifest TEXT
  NULL JSON, manifest_digest/status_reason/approved_manifest_digest TEXT
  NULL, status TEXT NOT NULL DEFAULT 'pending_review' with **no CHECK**
  (values only in a comment, as TS), allowed_tools_approved INTEGER NOT NULL
  DEFAULT 0, reviewed_at TEXT NULL, reviewed_by_user_id TEXT NULL (not FK),
  last_seen_at/created_at/updated_at TEXT NOT NULL DEFAULT now);
  `tool_mcp_skill_files` 8 cols (id, company_id, connection_id, file_uri,
  digest, size INTEGER, content_base64, created_at; **no updated_at**).
  Unique (company_id, connection_id, skill_uri); index (company_id, status);
  unique (company_id, connection_id, file_uri, digest) on files. **No FK
  between the two tables** (TS has none; linkage is logical).
- D3 Migration number follows the current head at build time (expected
  0100). Register in `crates/paperclip-db/src/lib.rs`; bump
  `phase13_store.rs` latest-migration assertion only (other ledger test
  files remain coordinator-owned; ESCALATE if they fail).
- D4 Store split mirrors W3-28: db crate row ops in the store layer
  (copy the `public_mcp_oauth_store` pattern: row structs, insert/get/list/
  update-CAS/cache ops); lifecycle logic in server
  `services/mcp_skills.rs` (entry check, digest, apply/reconcile,
  approve/decline, list projection, verified read). No new dependencies —
  SHA-256 via the workspace's existing hasher, base64 via existing codec,
  frontmatter parse via the existing skill frontmatter parser if one
  exists (search `skill_scan`/`routes_skills` at build time; else a small
  `---` delimited YAML-subset parse for `name`/`description`/`allowed-tools`
  is NOT sufficient — deep-equal needs full parse; use what exists).
- D5 `checkMcpSkillEntry` port (shared :121, read the body): uri ≤2048;
  frontmatter name+description strings; name 1–64 lowercase/hyphen regex;
  uri last segment == frontmatter name; `resources=="dynamic"` ok;
  else manifest must include the SKILL.md file uri, every file under the
  skill root (skill uri minus `/SKILL.md` + `/`), unique uris, digest
  `^sha256:[0-9a-f]{64}$`, size safe-int ≥0, sorted by uri; >512 files or
  >16MiB total → `too_large` reason (not invalid).
- D6 `applyEntry` branches replicate TS **as corrected by the critic**:
  invalid → unavailable + reason invalid|too_large, manifest/digest null,
  name sliced 64, description sliced 1024, frontmatter verbatim record or
  `{}` fallback; dynamic → unavailable/dynamic, manifest null; unchanged
  (manifestDigest equal AND frontmatter deep-equal) && status != unavailable
  → bump lastSeenAt only, approval preserved; unchanged && unavailable &&
  verification_failed → bump only (sticky trap); **otherwise** (including
  unchanged-but-removed, which resurrects to pending_review exactly as TS)
  → pending_review, reason changed (any existing row) else new,
  approvedManifestDigest=null, allowedToolsApproved=false. Audits:
  `tool_mcp_skill.discovered` (insert), `.changed`, `.approval_revoked`
  (was approved). `reconcileListing` applies entries at one seenAt and
  **never prunes** absent skills. `markRemoved`/`markVerificationFailed`:
  unavailable + reason, clear approval fields, same audit pattern.
- D7 Manifest digest: `"sha256:" + sha256hex(JSON of [uri,digest,size]
  triples sorted by uri)` (services/mcp-skills.ts:40 — read body for exact
  serialization).
- D8 Approve replicates TS including its frontmatter-CAS tautology
  (critic falsification): guards in order — row exists (404), manifest &&
  manifestDigest present && status != unavailable else 422
  `mcp_skill_not_approvable` "This skill can't be approved."; input digest
  == row.manifestDigest else 409 `mcp_skill_manifest_changed` "This skill
  changed since you opened it. Review it again."; CAS update WHERE
  id + manifest_digest=input + status IN (pending_review, declined,
  approved) (+ frontmatter equality against the re-fetched row, i.e. a
  no-op) else same 409. Sets approvedManifestDigest=row digest,
  allowedToolsApproved = (input.allowTools===true && requestedTools
  non-empty), reviewedAt/By; audit `tool_mcp_skill.approved`. Decline:
  CAS WHERE status != unavailable else 404 "Skill not found"; clears
  approval fields; audit `tool_mcp_skill.declined`. Both are board-gated
  via assertCanReview (D9) and audit via activity log like siblings.
- D9 Guard order is load-bearing (existence-oracle order): approve/decline
  = validate body (approve only) → UUID check 404 plain `{error:"Skill not
  found"}` → `skills.get` 404 → assertCanReview → mutation. assertCanReview
  = board + company access + platform `skill_config:update` decide (fatal
  unless reason ∈ {deny_no_grant, deny_missing_consent, deny_missing_grant};
  fatal → 403 `{error: <explanation>, code:"skill_actor_restricted"}`) +
  skill-policy `skills.install` evaluate with board principal and resource
  `{skillId, sourceType:"external_package", sourceLocator:"mcp-connection:<connectionId>"}`
  (denied → 403 `{error:"Skill action denied by company policy",
  code:"skill_policy_denied", reason, remediation:"Contact a company
  administrator to change the skill policy."}`). Reuse
  `authorization::decide` + `skill_policy::evaluate` (see
  `assert_skill_import_authorized` for the pattern; it drops code/reason —
  for this surface build the coded bodies directly or extend the error
  type minimally, per house precedent in sibling route tests). List/content
  guards: board + company access only, in that order.
- D10 Response shapes: `toCompanyMcpSkill` fields exactly {id, connectionId,
  appName, name, description, skillUri, status, statusReason,
  manifestDigest, fileCount (manifest len|null), totalBytes (sum|null),
  requestedTools (frontmatter allowed-tools: list or space-separated
  string), allowedToolsApproved, nameCollision, reviewedAt ISO|null,
  lastSeenAt ISO}. List computes real appName (join applications via
  connection) and nameCollision (duplicate name among the company's MCP
  skills OR name ∈ company_skills.slug set); approve/decline responses
  replicate the TS lie: appName "" and nameCollision false. List order:
  connection name, skill name, skillUri. Headers: list/content
  `Cache-Control: no-store`; approve/decline none.
- D11 Verified read (shared by content + agent files): manifest exact
  match (strip one leading `./` from the requested relative path, then
  compare against manifest relative paths; user path never enters a URI)
  else 404 gateway-shaped `{error:"That file is not part of this skill.",
  reasonCode:"mcp_skill_file_not_listed"}`. Cache hit: base64-decode,
  re-verify size + sha256 against manifest on **every** read; SKILL.md
  additionally frontmatter-deep-equal vs stored frontmatter (BOM strip).
  Size/digest mismatch on cached bytes = cache miss (TS refetches; here
  miss → D12 deferral). Frontmatter mismatch = verification failure →
  markVerificationFailed + 409 `{error:"This skill changed in its app and
  needs to be reviewed again.", reasonCode:"mcp_skill_verification_failed"}`
  (TS also does a skills/get refresh first — deferred to W3-29b, noted).
  Cache write path (`cacheFile`: verify then insert on-conflict-do-nothing)
  is implemented in the store for W3-29b to use; no live writer yet.
- D12 Cache miss (live `resources/read` not yet built) → loud deferral:
  501 `{error:"Live MCP skill fetch is not available yet.",
  reasonCode:"mcp_transport_unsupported"}` on both content and files
  routes, after all auth/manifest checks. Module header names W3-29b.
- D13 Content route: board+company guards → UUID 404 plain → service get
  404 (`{error:"Skill not found"}`, NO reasonCode — distinct shape) →
  manifest null → 409 `{error:"This skill's content can't be checked, so
  it can't be shown.", reasonCode:"mcp_skill_not_verifiable"}` → verified
  read of SKILL.md (manifest entry whose relative path is `SKILL.md`) →
  200 `{markdown: <utf8>, manifestDigest}` with no-store. (TS review-read
  also resolves the viewer's connection grant and collapses failures to
  404 `mcp_skill_not_accessible`; with no live fetch there is no grant
  resolution on the cache-hit path — cache-hit serving needs none. Note
  the divergence in the module header; W3-29b restores grant resolution
  with the live client.)
- D14 Agent files route `GET /api/agents/me/mcp-skills/:skillId/files?path=`:
  actor must be Agent with agent_id + company_id + run_id (run-token
  `Actor::Agent.run_id`, or API-key actor + `X-Paperclip-Run-Id` header)
  else 401 plain `{error:"Active agent run authentication required"}`.
  Header present and != token run_id → 403 `{error:"Run id header does not
  match agent token", code:"run_id_mismatch"}` (note: Rust run-token auth
  already 422s JWT header mismatch upstream; the 403 arm covers API-key
  actors whose header run is then verified in D15). Non-UUID skillId OR
  query `path` missing/empty/>1024 chars → uniform 404 plain
  `{error:"File not found"}`. Success: `Cache-Control: no-store`,
  `X-Content-Type-Options: nosniff`, `Content-Type: application/octet-stream`,
  raw bytes, no Content-Disposition.
- D15 Agent service checks (gateway error shape `{error, reasonCode}`):
  run row by run_id: missing or company mismatch → 403 run_company_mismatch
  "Run does not belong to company"; agent mismatch → 403 run_agent_mismatch;
  status != "running" → 403 run_inactive (TS ACTIVE={running}; note Rust
  run-token auth accepts queued/scheduled_retry upstream — this service
  check still applies as TS). Skill: missing (incl. cross-company) or
  status != approved or approvedManifestDigest != manifestDigest → 404
  "Skill not found" mcp_skill_not_found. Connection must exist, enabled,
  status active → else same 404. Usable-for-agent gate: full
  `usableConnectionsForAgent` (policy visible tools + grant resolution,
  <500 swallow / ≥500 rethrow asymmetry) is **deferred to W3-29b**; here
  enabled+active is the gate (named in module header). Then D11 verified
  read.
- D16 Approvable-body validation (approve): strict object, manifestDigest
  required `^sha256:[0-9a-f]{64}$`, allowTools optional boolean, unknown
  keys rejected → 400 error-handler shape `{error:"Validation error",
  details:[...]}` and malformed JSON → 400 `{error:"Invalid JSON body"}`
  (mirror how sibling routes do validation; run BEFORE the UUID check).
  Decline ignores body entirely.
- D17 ROUTE_CATALOG: add the 5 routes (board ×4, agent_heartbeat ×1).
  CI lanes: db `--test mcp_skills_store`, server `--lib routes_mcp_skills`
  (follow the ci.yml lane pattern from W3-27/W3-28).
- D18 No `company_skills` writes anywhere. No run-start bundle (W3-29c).
  No discovery caller yet (W3-29b) — `apply_entry`/`reconcile_listing`
  exist with unit tests using synthetic entries.

## Steps

### S0 — migration + db store
Migration (D2/D3) + row ops (insert skill, get by company+id, list by
company, update-by-cas helpers, lastSeen bump, status updates, cached_file
lookup, cache_file insert-do-nothing, approved-for-connections probe) +
`crates/paperclip-db/tests/mcp_skills_store.rs` (round-trip, unique
(company,connection,uri), unique file digest, cascade delete from company
and connection, defaults). Bump phase13_store.rs latest assertion.
Check: `cargo test -p paperclip-db --test mcp_skills_store -- --test-threads=4`
green; `cargo test -p paperclip-db --lib` ledger failures only in
coordinator-owned files → ESCALATE names, continue.

### S1 — service lifecycle + board list/approve/decline
`services/mcp_skills.rs`: entry check (D5), digest (D7), apply_entry +
reconcile (D6), approve/decline (D8), list projection (D10).
`routes_mcp_skills.rs`: list + approve + decline (D9/D16), merged in
lib.rs. Tests in the route module: digest order-free/size-sensitive;
entry validation (invalid/too_large/dynamic); apply transitions
(new→pending_review/new, unchanged preserves approval, changed revokes +
audit, verification_failed trap, removed resurrection); approve digest
bind (stale 409, reorder keeps via same digest, unapprovable 422);
decline hides (status flip, agent-read prerequisite state); guard order
(404 before 403 on unknown skill; outsider/agent 403; cross-company 404);
list shape incl. nameCollision + mutation-lie fields.
Check: `cargo test -p paperclip-server --lib routes_mcp_skills` green.

### S2 — verified read: content + agent files
D11–D15. Tests: cache-hit exact bytes (content markdown + agent file);
unlisted/traversal path 404 mcp_skill_file_not_listed; bad UUID/query
404 "File not found"; no-run actor 401; header mismatch 403; run
missing/agent-mismatch/inactive 403 run_*; unapproved/declined/
digest-unbound skill 404 mcp_skill_not_found; cross-company 404;
frontmatter mismatch → 409 + status unavailable/verification_failed;
digest-corrupt cache row → deferral 501; manifest-less content 409
mcp_skill_not_verifiable; headers (no-store/nosniff/octet-stream).
Check: same server test lane green.

### S3 — close-out
ROUTE_CATALOG rows (D17), ci.yml lanes, `cargo fmt --check`, clippy
db+server `-D warnings`, db + server lane tests, commit + push +
`gh workflow run ci.yml --ref lane/w2-42-recovery-actions`, watch CI.
Branch `lane/w2-42-recovery-actions`; tag `checkpoint/<VERSION>` per
standing rule at landing.

## Explicitly deferred (loud, named follow-ups)

- W3-29b: live MCP client — discovery (server/discover extension check +
  skills/list pagination + ttl cache + reconcile hook in catalog
  refresh), `resources/read` live fetch on cache miss, viewer/agent grant
  resolution (`resolveConnectionGrant`, `usableConnectionsForAgent` with
  its ≥500-rethrow asymmetry), `skills/get` refresh on verification
  failure, local_stdio dead path decision (TS discovery is mcp_remote-only;
  stdio skill reads unreachable — expected: keep 501).
- W3-29c: run-start loading (`resolveConnectionSkillsForRun` 3s budget,
  skipped reasons) + ephemeral bundle rendering (`applyMcpConnectionSkills`).
- Standing residuals unchanged; coordinator ESCALATE for ledger bumps
  beyond phase13.
