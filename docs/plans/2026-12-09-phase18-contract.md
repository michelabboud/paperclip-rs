# Phase 18 contract — issues substrate columns, import goals wave

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.19` (`ea903b1`, VERSION 0.1.19, migrations end
`0043_company_secret_proposals`, 1061 tests enumerated per
`HANDOFF.md:7-8` and `BACKLOG.md:37` — opened).

Sources for every pin below: `BACKLOG.md:38` (Phase 18+ line
naming issues substrate columns (source_trust + conversation ids,
0044) toward resolve-from-comment and the import goals wave),
the Phase-17 contract (`docs/plans/2026-12-09-phase17-contract.md`
sections 6, 9 — carried rows restated in section 6 here), and
the two Phase-18 verify lanes (prior results 1 and 2, read in
full for this contract, every handoff part: result 2 = V1
verify + PIN (issues substrate: upstream conversation/trust
facts, migration 0044, stamp points, projections, recent-comments
branch, resolve-from-comment blockers A–D, verdict
SUBSTRATE-ONLY); result 1 = V2 verify + PIN (no upstream goals
portability — Rust-invented extension; manifest/include/preview/
apply pins, store extension, warnings, test matrix)). This
contract re-opened every load-bearing citation below against
the current trees (section 1); items carried from the verify
lanes without re-opening are attributed to them in place and
stay impl-time re-verification duties where noted (section 10).
One plumbing deviation from the V1 PIN is recorded loud where
it lands (section 5.1 pin 2, Z18-8): outcome-identical store
signatures chosen to confine edits to owned files.

Carried loud, not reopened (section 6): **X16-9** (assign
both-fail reports `userReason` only), **W15-1** (skills DELETE
tx-serialization window), **W15-4** (skills lease-window parity
deferred), **W15-5** (lenient cancel unreachable), **Y17-7**
(proposals quota advisory-lock absence), **D1** in both
recorded senses — webhook none mode (`BACKLOG.md:38`) and the
secrets `secrets:propose` decide-gate omission divergence
(Phase-17 contract section 6, D1 row). None is touched by
either slice here.

Hard rules (owner, all lanes, no exceptions): workspace
`/home/michel/projects/paperclip-rs`; upstream TS read-only at
`/home/michel/projects/paperclip` (never edit it); never run
destructive commands (no rm/truncate/purge/git reset/clean/stash/
history rewrite; coordinator owns cleanup); NO `git add`/commit/
tag/push (coordinator owns registrar); `CARGO_HOME=/tmp/pl-cargo-home`
always; zero new dependencies; tests are oneshot + in-memory/temp
SQLite the test itself creates only; never bind ports
(`127.0.0.1:0` if unavoidable), never touch `DATABASE_URL`, ports
3100/10000, or any existing DB; fake fixtures only, no real
provider/vendor/cloud calls. Deferred work must answer loud
422/404 (or existing deferred rows), never fake success (section 6).

## 1. Baseline verification (this contract, current tree)

- Committed HEAD is `ea903b1` (`checkpoint/0.1.19`); VERSION is
  `0.1.19` (workspace root `VERSION` file — opened). Committed
  migrations end at `0043_company_secret_proposals.sql` (verified
  by listing `crates/paperclip-db/migrations/`; registry tail at
  `crates/paperclip-db/src/lib.rs:191-194` — opened). Next free
  number is **0044 — allocated to Z1 only** (section 3). The
  fresh-migrate pins live at
  `crates/paperclip-db/tests/store.rs:964`
  (`fresh_migrate_applies_0001_through_0043`, count 43 / latest
  `0043_company_secret_proposals` at `:981-987` — opened) and its
  twin `crates/paperclip-db/tests/phase13_store.rs:271`
  (`fresh_migrate_applies_0001_through_0043_in_order`, len 43,
  `versions[42]` at `:291` — opened); Z1 advances both
  (section 8.1).
- Z1 substrate re-verified (Rust today). `issues.source_trust`
  explicitly deferred loud (`0022_trust_policy_columns.sql:4-5`
  — opened; `0029_issue_comment_trust.sql:3-4` "stays deferred"
  — opened). `issues` DDL has no `source_trust`/`conversation_*`
  column (`0001_phase1.sql:160-207` — opened);
  `issue_comments.author_type` EXISTS (`0001_phase1.sql:238` —
  opened) but no writer stamps it (below). Domain `Issue`
  (`crates/paperclip-domain/src/lib.rs:606-646` — opened)
  carries no trust/conversation field; `issue_from`
  (`crates/paperclip-db/src/lib.rs:838-861` — opened) maps none.
  `NewIssue` (`lib.rs:697-707` — opened) has no id/stamp field;
  `create_issue` mints `new_id()` itself (`lib.rs:2101-2113` —
  opened); `create_issue_in_tx` INSERT (`lib.rs:2039-2058` —
  opened) binds no `source_trust`. Private callers of
  `create_issue_in_tx`: `create_issue` (`lib.rs:2110` — opened),
  the decisions executor (`lib.rs:10060` — grep-located this
  contract), one in-file unit test (`lib.rs:21683` — grep-located).
  HTTP create: `create_issue_inner` (`routes_issues.rs:464-533`
  — opened) builds `NewIssue` with no stamp (`routes_issues.rs:516-526`
  — opened) covering both creates (`create_issue` `:535` —
  opened; `create_child_issue` `:761-771` — opened).
  `CreateIssueBody` (`routes_issues.rs:231-240` — opened) has
  no `executionPolicy`/`sourceTrust` field; `PatchIssueBody`
  (`routes_issues.rs:244-258` — opened) likewise. `issue_response`
  (`routes_issues.rs:152-156` — opened) serializes the domain
  struct (manual-insert precedent: `executionPolicy` read-back
  at `routes_issues.rs:687-700` — opened).
- Comment stamping today. Route `create_comment`
  (`routes_issues.rs:963-1033` — opened) stamps trust via
  `resolve_document_write_source_trust` (`:979-989` — opened;
  deny → 403 at `:989`). Store `create_comment`
  (`lib.rs:2278-2316` — opened) inserts `source_trust`
  (`lib.rs:2293,2304` — opened) but NO `author_type` column;
  `decision_effect_insert_comment` (`lib.rs:14668` — opened)
  INSERT (`lib.rs:14680-14682` — opened) omits `author_type`
  AND `source_trust` (author_agent NULL, decided_by user).
  Chat caller stamps quarantined trust and must stay untouched
  on the on-behalf axis (`routes_chat.rs:1258-1271` — opened).
  Projections select only
  `id, company_id, issue_id, author_agent_id, author_user_id, body, source_trust, created_at`:
  `list_comments` (`lib.rs:2318-2346` — opened),
  `get_issue_comment` (`lib.rs:2357-2383` — opened),
  `comment_value_from` (`lib.rs:5366-5379` — opened),
  `list_comments_window` both arms (`lib.rs:8913-8918,8928-8932`
  — opened). Window `human_only` predicate today:
  `(author_user_id IS NOT NULL AND author_agent_id IS NULL)`
  (`lib.rs:8917,8932` — opened; doc `:8895-8898` — opened).
  `p13_issue_summary` (`routes_issues.rs:2032-2042` — opened)
  is a 7-key diagnostic shape — unchanged by Z1.
- Trust resolver re-verified. `build_low_trust_source_trust`
  (`services/trust_preset.rs:653-665` — opened) matches the
  upstream stamp shape. `ActorSourceTrustState::stamp()`
  (`trust_preset.rs:758-763` — grep-located this contract;
  enum `:751-755`) maps Standard → None, LowTrustReview /
  UnverifiedRun → Some(stamp). `resolve_actor_source_trust_state`
  (`trust_preset.rs:835-906` — opened): no agent → Standard
  (`:840-842` — opened); issue execution policy read from DB
  (`:877-880` — opened), so a preallocated-not-yet-inserted
  issue id resolves policy None (bound note, section 5.1 pin 3).
  `IssueTrustContext` (`trust_preset.rs:772-776` — opened) has
  no policy-override field. Route mint precedent:
  `Uuid::new_v4()` (`routes_core.rs:884` — opened).
- Recent-comments today (`routes_issues.rs:3281-3360` —
  opened): non-conversation branch only (comment `:3288-3291`
  "conversation always false" — opened), returns
  `{comments, latestCommentId, hasMore}` (`:3352-3359` —
  opened), redaction via `redact_comment_values` (`:3351` —
  opened). Domain `Issue` has no `conversation_agent_id` to
  test (grep `conversation_agent_id` over `crates/**/*.rs` =
  0 hits this contract). Existing test
  `recent_comments_dedupe_latest_and_has_more`
  (`routes_phase13_issues.rs:669` — opened) pins the
  non-conversation shape.
- Resolve-from-comment blockers re-verified (full predicate
  walk: V1 carry, section 5.1 pin 6). Deferred loud today:
  unregistered, no catalog row (`crates/paperclip-server/src/lib.rs:1613-1614`
  — opened). `routes_mcp4.rs` relay evaluator is a pure port
  (`relayed_human_decision_allowed`, `routes_mcp4.rs:4023-4052`
  — opened) but the extractor always sets
  `relayed_human_user_id: None` (`auth.rs:377` in
  `agent_actor` — opened; field doc `auth.rs:111-115` —
  opened; `Actor::Agent.responsible_user_id` at
  `auth.rs:105` — opened). `governed_payload`
  (`routes_mcp4.rs:4181-4185` — opened) checks
  `toolAction`/`secretProposal` only — upstream also rejects
  `connectionAuthorization` (`confirmation-comment-resolution.ts:59`
  — opened). No `review_policy` column in Rust (grep hits are
  `review_policy_denied` only, `routes_mcp4.rs:3994` —
  grep-located this contract); grep
  `conversationSessionGeneration` over `crates/**/*.rs` = 0
  hits this contract. Upstream predicates opened:
  `assertAgentRunWriteAllowed` gate (`:40` — opened),
  active-run binding (`:45-48` — opened), comment user/after-
  card/not-`/new` (`:66-70` — opened), bound-user (`:72-75` —
  opened), generation (`:77-79` — opened).
- Upstream Z1 schema re-verified. Conversation columns
  (`issues.ts:33-37` — opened: agent FK, user text, state,
  generation NOT NULL DEFAULT 0, boundary uuid with NO FK);
  `description` plain column (`issues.ts:48` — opened);
  `sourceTrust` jsonb nullable (`issues.ts:107` — opened);
  unique `(company, convAgent, convUser)` (`issues.ts:121` —
  opened); identity CHECK (`issues.ts:122-130` — opened).
  Comments: `on_behalf_of_user_id` FK authUsers SET NULL
  (`issue_comments.ts:25` — opened), `author_type` (`:26` —
  opened), derived-author cols (`:32-34` — opened),
  `conversation_session_generation` nullable (`:36` — opened),
  `fast_response_request_id` (`:38` — opened),
  `actor_profile`/`kv_labels`/`schema_blocks`/`no_sync`
  (`:47-50` — opened). Governance: `companies.interaction_resolver_governance`
  jsonb NOT NULL DEFAULT `{}` (`companies.ts:33-36` — opened;
  grep Rust = 0 hits this contract). Upstream recent-comments:
  conversation branch desc-21/slice-20/`oldestCommentId`/
  `hasMore = len > 20` (`routes/issues.ts:18403-18412` —
  opened); non-conversation omits `oldestCommentId`
  (`routes/issues.ts:18423-18427` — opened).
- Z2 substrate re-verified (Rust today). Module header:
  "goals are a later wave" (`routes_portability.rs:8-11` —
  opened). Import include default
  `{company, agents: true; projects, issues, skills: false}`
  (`routes_portability.rs:1193-1199` — opened); legal bool
  arms `company|agents|projects` (`:1203` — opened);
  `issues|skills=true` → deferred `errors[]` (`:1209-1214` —
  opened); any other key (incl. `goals` today) →
  `unknown include field` errors[] (`:1216` — opened).
  Preview plans: agents (`:1453-1475` — opened), projects
  (`:1485-1564` — opened; skip reason `:1532`, rename via
  `unique_project_name` `:103-117` — opened, nameOverrides
  after `:1553-1564` — opened; agent-safe NEVER update
  `:1477-1483` — opened). Preview response plan
  `{companyAction, agentPlans, projectPlans, issuePlans: []}`
  (`:1607-1612` — opened). Replace refused: preview 403
  (`:1174-1177` — opened), apply 422 (`:2280-2283` — opened);
  apply validation errors → 422 zero writes (`:2293-2299` —
  opened). Export: `parse_export_request` (`:743` — opened;
  `KNOWN` `:747-757`, selection loop `:765`, include match
  `:813-827` — opened; deferred msg form `:818-820` —
  opened; unknown → 422 `:823-826` — opened); export manifest
  (`:978-999` — opened: `includes{projects:false...}`,
  `projects: []`, NO goals key). `include.goals` today:
  grep `"goals"` over `routes_portability.rs` = header only
  (`:11`); over server tests = 0 hits (this contract) — no
  existing assertion pins goals behavior.
- Z2 apply/store today. `prepare_import` project section
  (`routes_portability.rs:1956-2204` — opened): comment
  "Manifest has NO goal field: `goal_id` stays NULL"
  (`:1960-1961` — opened); lead warning form (`:2037-2044` —
  opened); **manifest plan slug is dropped** — `store_slug =
  slugify(plannedName)` (`:2005-2017` — opened) is the only
  slug pushed (`:2184-2202` — opened; fallback push
  `:2022-2028` — opened). Apply callsite
  `import_apply_atomic(company, &inputs, &project_inputs,
  &ciphertexts)` (`:2349-2358` — opened); response strips to
  `{companyId, agents, projects, warnings}` (`:2415-2420` —
  opened; strips `:2395-2414` — opened). Store:
  `import_apply_atomic(company_id, inputs, project_inputs,
  secret_ciphertexts)` (`lib.rs:1057-1063` — opened; doc
  `lib.rs:1030-1056` — opened; `goal_id` always NULL
  `:1049-1050` — opened); delegate `import_agents_atomic`
  passes `&[]` projects (`lib.rs:1014-1028` — opened, call
  `:1021`); tx begin `:1164`, commit `:1767` (grep-located);
  `projects_by_slug` from `slugify(name)` (`lib.rs:1428-1445`
  — opened); skip resolves existing in-company else abort
  (`lib.rs:1462-1477` — opened); leadWarning (`lib.rs:1735`
  — grep-located); reportsTo second pass (`lib.rs:1741-1766`
  — opened; self-skip `:1754-1756` — opened); return
  `{agents, projects}` (`lib.rs:1768-1770` — opened).
  `create_goal` omits description/status (`lib.rs:1828-1829`
  — opened) and is pool-bound — unusable in-tx. Goals domain:
  `GoalLevel`/`GoalStatus` (`domain/lib.rs:250-266` —
  opened), `Goal{id, company_id, title, description?, level,
  status, parent_id?, owner_agent_id?}` (`:563-579` —
  opened; NO slug), `Project.goal_id` single FK (`:584-599`
  — opened). `project_goals` table EXISTS
  (`0001_phase1.sql:129-137` — opened, PK `(project_id,
  goal_id)`) with ZERO store ops (grep `project_goals` over
  `lib.rs` = 0 hits this contract). Test callers of
  `import_apply_atomic`: `phase12_store.rs:1223,1278,1288,1304`
  (grep-located this contract) — enumerated flips section 8.1.
- Upstream Z2 headline re-verified: upstream portability has
  NO goals — `CompanyPortabilityInclude` =
  `{company, agents, projects, issues, skills}`
  (`company-portability.ts:8-14` — opened);
  `ProjectManifestEntry` has no goal field (`:85-100` —
  opened). Rust goals import is therefore a NEW invented
  extension (V2 carry in full, section 5.2): manifest shape
  defined Rust-side, defaulted absent for old bundles;
  preview/apply rules mirror upstream agent/project rules
  (V2 carry). Catalog rows already exist for the widened
  paths — no INT rows needed either slice:
  `imports/preview` (`lib.rs:1405` — grep-located),
  `imports/apply` (`lib.rs:1410` — grep-located),
  `recent-comments` (`lib.rs:1722` — grep-located).

## 2. Slice map (smaller chunk: two slices, DB lane first)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| Z1 | Lane I (`routes_issues.rs`) + L-DB | Issues substrate columns: migration 0044 + issue `source_trust` stamp at HTTP create + comment `author_type` stamp/backfill + `on_behalf_of_user_id` + widened projections + recent-comments conversation branch (live but untaken: no conversation writer). Resolve-from-comment NOT shipped (stays loud 404) | issues-long-tail (substrate toward resolve-from-comment) | GO substrate-only per V1 verdict (blockers A–D, section 5.1 pin 6); resolve-from-comment ships ONLY if upstream Blockers A–D all close — none does (section 1), so Lane I does NOT touch `routes_mcp4.rs` |
| Z2 | Lane G (`routes_portability.rs`) + L-DB | Import goals wave: Rust-invented `goals[]` manifest extension (no migration — `goals` + `project_goals` exist), preview `goalPlans` + apply in the same single tx (goals create → `project_goals` links + legacy `goal_id` first-link + parent pass), `include.goals` legalized on import / deferred loud on export | company portability (goals wave) | GO preview+apply incl. goals per V2 PIN; export goals stays deferred loud 422 (section 5.2) |

Execution order is binding: **L-DB implements FIRST, alone**
— migration 0044 + domain/store signatures (section 5.1 pins
1–2) AND the `import_apply_atomic` goals extension (section
5.2 pin 5) — and only then do Lane I and Lane G start, each
against landed signatures. INT merges last and is expected
to make **zero edits** (catalog rows for every widened path
already exist, section 1; resolve-from-comment stays
unregistered with no row, `lib.rs:1613-1614` — opened). A
server lane whose store ops have not landed reports
BLOCKED-BY-LDB, never invents a local stub store. Lane I and
Lane G touch disjoint server files and may run in parallel
after L-DB lands. Z2 without `include.goals` (or an old bundle
with no `goals` key) is a byte-identical no-op wave:
`goal_inputs` empty, preview `goalPlans: []`.

## 3. Migration ledger (pinned once; lanes never renumber)

**0044 is allocated to Z1 only.** Z2 ships no migration.
Fresh-migrate must apply exactly `0001`–`0044` after Z1;
both fresh pins advance 43 → 44 (section 8.1 enumerated flips).

| Slice | Migration | Why |
|---|---|---|
| Z1 | **0044 `0044_issue_conversation_trust.sql`** (NEW file, L-DB) | New columns only (section 5.1 pin 1): `issues.source_trust` (deferred since 0022, `0022:4-5` — opened), conversation identity/session columns (upstream `issues.ts:33-37` — opened), comment `conversation_session_generation` + `on_behalf_of_user_id`, `companies.interaction_resolver_governance`. Registered in `MIGRATIONS` after `0043` (`lib.rs:191-194` site — opened). `author_type` backfill UPDATEs ride in the same file (column exists since 0001, `:238` — opened; no writer ever stamped it). |
| Z2 | none | `goals` columns exist (`0001` goals table; domain `lib.rs:563-579` — opened) and `project_goals` join exists (`0001_phase1.sql:129-137` — opened). V2 forces no schema gap: the gap is store ops + route planning only. If impl-time verify proves a gap, Lane G/L-DB stop and report BLOCKED; the coordinator amends this ledger first (any Z2 migration would be 0045) — never mid-lane. |

Lanes never renumber, never shadow a number, never edit a
shipped migration. Postgres live proof extends to
`0006`–`0044` and stays DEFERRED loud (section 6).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only, sole
  owner** (Z1: 0044 registry entry + `create_issue_in_tx`
  stamp param + `create_issue_stamped` + comment INSERT
  helper/`create_comment_attributed` + projections +
  `human_only` predicate + `issue_from` fields; Z2:
  `import_apply_atomic` signature + goals section; NEW
  `crates/paperclip-db/tests/phase18_store.rs`).
  `crates/paperclip-domain/src/lib.rs`: **L-DB only** as part
  of the same first-alone landing (`Issue` six fields,
  section 5.1 pin 2; `Goal`/`Project` unchanged).
  No server lane edits either file. L-DB runs FIRST and alone
  (section 2). Enumerated test flips in `store.rs`,
  `phase13_store.rs`, `phase12_store.rs` are L-DB-owned this
  phase (section 8.1).
- Lane I: `crates/paperclip-server/src/routes_issues.rs`
  only; NEW tests
  `crates/paperclip-server/tests/routes_phase18_issues.rs`;
  additive assertion in `routes_phase13_issues.rs` per
  section 8.1 (Lane-I-owned flip). `routes_mcp4.rs` is
  touched by NO lane this phase — it is Lane-I-owned ONLY IF
  resolve-from-comment ships, and it does not ship (Z1
  substrate-only verdict, section 5.1 pin 6). Touching it
  fails the ownership audit.
- Lane G: `crates/paperclip-server/src/routes_portability.rs`
  only (its inline `#[cfg(test)]` cases live in the same file;
  wave tests at `:3542` — opened by grep this contract).
  No new Z2 test file; store-level rollback cases land in
  L-DB's `phase18_store.rs`.
- `services/trust_preset.rs`, `routes_chat.rs`,
  `routes_decisions.rs`, `routes_cases.rs`, `services/routines.rs`,
  `routes_responsibility.rs`: **no lane edits them** this
  phase. Z1 reuses the resolver as-is (section 5.1 pin 3)
  and the existing `create_comment` signature as-is
  (section 5.1 pin 2 deviation) precisely so these files stay
  byte-unchanged. Their `NewIssue` literals keep compiling
  untouched (no new `NewIssue` fields — Z18-8).
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only**. INT's expected edits: **none** (section 2). Any INT
  edit needs a coordinator amendment recorded loud first.
- `crates/paperclip-server/src/error.rs`: **no lane edits
  it** this phase (Z1/Z2 need no new variant: 403/422/404 map
  through existing `ApiError` forms, precedents `:989`,
  `:818-820` — opened).
- Shared/existing test files are edited ONLY where section 8.1
  lists a flip. No lane edits another lane's new test file.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs with
  `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 Z1 — issues substrate columns, substrate-only (Lane I; L-DB first)

**Ship gate: satisfied for substrate; NOT satisfied for
resolve-from-comment.** V1 verdict (prior result 2, carried in
substance; section 1 re-opened the load-bearing bodies):
ship migration 0044 + issue stamp + `author_type` stamp/backfill
+ projections + recent-comments conversation branch; do NOT
ship resolve-from-comment (Blockers A–D, pin 6). Upstream
facts the pins rest on: `issues.description` is a plain column
(`issues.ts:48` — opened), not a comment/document row, so the
Phase-12 residual fix is stamping `issues.source_trust` at
create; the issue stamp is server-derived at HTTP create +
child-create (V1 carry: `routes/issues.ts:13948-13980,14398-14426`;
resolver `source-trust.ts:102-189` — result-2 carry, impl-time
re-verify section 10); comment stamp precedent already in Rust
(`routes_issues.rs:979` — opened).

1. **Migration 0044 (L-DB FIRST; exact DDL).** NEW
   `crates/paperclip-db/migrations/0044_issue_conversation_trust.sql`,
   registered after `0043` (`lib.rs:191-194` — opened):
   ```sql
   ALTER TABLE issues ADD COLUMN source_trust TEXT;
   ALTER TABLE issues ADD COLUMN conversation_agent_id TEXT REFERENCES agents(id);
   ALTER TABLE issues ADD COLUMN conversation_user_id TEXT;
   ALTER TABLE issues ADD COLUMN conversation_state TEXT;
   ALTER TABLE issues ADD COLUMN conversation_session_generation INTEGER NOT NULL DEFAULT 0;
   ALTER TABLE issues ADD COLUMN conversation_boundary_comment_id TEXT;
   CREATE UNIQUE INDEX IF NOT EXISTS issues_conversation_identity_idx
     ON issues(company_id, conversation_agent_id, conversation_user_id);
   ALTER TABLE issue_comments ADD COLUMN conversation_session_generation INTEGER;
   ALTER TABLE issue_comments ADD COLUMN on_behalf_of_user_id TEXT;
   ALTER TABLE companies ADD COLUMN interaction_resolver_governance TEXT NOT NULL DEFAULT '{}';
   ```
   `conversation_boundary_comment_id` plain, NO FK (upstream
   `issues.ts:37` — opened). `on_behalf_of_user_id` plain, NO
   FK — recorded deviation (Z18-2): upstream FKs authUsers
   (`issue_comments.ts:25` — opened) but Rust has no port for
   it (board sentinel `local-board`, `routes_issues.rs:181-186`
   — opened; precedent: FK-less `author_user_id`,
   `0001_phase1.sql:237` — opened). Governance `'{}'` is the
   honest value: no Rust writer exists (grep = 0, section 1).
   Backfill (same file; rest stay NULL fail-closed):
   ```sql
   UPDATE issue_comments SET author_type='agent'
     WHERE author_type IS NULL AND author_agent_id IS NOT NULL;
   UPDATE issue_comments SET author_type='user'
     WHERE author_type IS NULL AND author_agent_id IS NULL AND author_user_id IS NOT NULL;
   ```
   No other backfill: new-column defaults (NULL/0/`'{}'`) are
   the honest values. NOT ported (named, section 6): upstream
   identity CHECK (`issues.ts:122-130` — opened; SQLite cannot
   ALTER-ADD CONSTRAINT; no conversation creator exists to
   enforce against), channel-exclusion CHECK (V1 carry;
   Rust `issues` has no `channel_id`), derived-author cols
   (`issue_comments.ts:32-34` — opened), `fast_response_request_id`
   (`:38` — opened), `actor_profile`/`kv_labels`/`schema_blocks`/
   `no_sync` (`:47-50` — opened) — no reader in this slice.
2. **Store signatures (L-DB FIRST, exact; one recorded
   deviation from V1 plumbing).** DEVIATION (Z18-8): V1 PIN
   added `id`/`source_trust` fields to `NewIssue`, breaking
   all 48 `NewIssue {` literals (grep this contract) across
   ~35 files owned by no lane. This contract pins the
   outcome-identical additive ops instead — **`NewIssue`
   (`lib.rs:697-707` — opened) is byte-unchanged**:
   - `create_issue_in_tx(conn, company_id, id, new, created_by_user_id, source_trust: Option<&Value>)`
     (private; current form `lib.rs:1934-1940` — opened).
     INSERT (`lib.rs:2039-2058` — opened) gains the
     `source_trust` column + `p10_encode` bind (precedent
     `create_comment` bind `lib.rs:2304` — opened), so stamp +
     issue are one INSERT (atomic, upstream parity). Callers
     inside the owned file only: `create_issue` passes
     `(minted id, None)`; executor (`lib.rs:10060`) passes
     `None` (decisions create unstamped, pin 3 parity); the
     in-file unit test (`lib.rs:21683`) passes `None`.
   - `pub async fn create_issue_stamped(&self, company_id: Uuid, id: Uuid, source_trust: Option<&Value>, new: &NewIssue) -> StoreResult<Issue>`
     — tx + `create_issue_in_tx(conn, company_id, id, new, None, source_trust)` + commit +
     `get_issue(id)` (mirror `create_issue`, `lib.rs:2101-2113`
     — opened). `create_issue` itself is byte-unchanged in
     signature and behavior (stamp NULL).
   - `pub async fn create_comment_attributed(&self, company_id: Uuid, issue_id: Uuid, author_agent_id: Option<Uuid>, author_user_id: Option<&str>, created_by_run_id: Option<Uuid>, body: &str, client_request_id: Option<&str>, source_trust: Option<&Value>, on_behalf_of_user_id: Option<&str>) -> StoreResult<Uuid>`
     — the attributed INSERT. Existing
     `create_comment(...)` (`lib.rs:2278-2316` — opened) keeps
     its exact signature and delegates with
     `on_behalf_of_user_id = None`, so `routes_chat.rs:1262`
     (opened) and every test caller stay untouched. Shared
     derivation inside the attributed INSERT (no caller
     change): `author_type` = `agent` if
     `author_agent_id.is_some()`, else `user` if
     `author_user_id.is_some()`, else `system` (upstream
     derivation, V1 carry `services/issues.ts:13892-13895`).
     INSERT column list gains `author_type`,
     `on_behalf_of_user_id`, `conversation_session_generation`
     (always NULL this slice — no writer stamps it, pin 3).
   - `decision_effect_insert_comment` INSERT
     (`lib.rs:14680-14682` — opened) gains
     `author_type='user'` (decided_by user actor; signature
     unchanged). No `source_trust` added there (upstream
     parity: decision comments carry no stamp — V1 carry).
3. **Write stamps (Lane I; exact points).**
   (a) Issue create stamp (NEW), in `create_issue_inner`
   (`routes_issues.rs:464-533` — opened), covering BOTH HTTP
   creates (`:535`, `:761` — opened). Before the store call:
   mint `let stamp_id = Uuid::new_v4();` (precedent
   `routes_core.rs:884` — opened); for `Actor::Agent` only,
   resolve BEFORE insert:
   `resolve_actor_source_trust_state(&state.store, &IssueTrustContext{issue_id: stamp_id, company_id, project_id}, &SourceTrustActor{agent_id: Some(*agent_id), run_id: *run_id}).await`
   (context shape `trust_preset.rs:772-776` — opened;
   resolver `:835-906` — opened), map deny → 403
   `deny.detail` (precedent `routes_issues.rs:989` — opened),
   stamp via `.stamp()` (`trust_preset.rs:758-763` —
   grep-located). Board/None actors: stamp `None`, no resolver
   call (resolver Standard→None at `:840-842` — opened is the
   same outcome). Call `create_issue_stamped(company_id,
   stamp_id, stamp.as_ref(), &NewIssue{...})` in place of
   `create_issue` (`:512-529` — opened); RS1 sync (`:530-531`
   — opened) unchanged. Known bound (record, do not fix):
   Rust resolver reads issue policy from DB
   (`trust_preset.rs:877-880` — opened) → absent prealloc row
   = None policy; identical outcome today because
   `CreateIssueBody` has no `executionPolicy` field
   (`routes_issues.rs:231-240` — opened). Client-supplied
   `sourceTrust` in the body is ignored (no field; serde
   drops unknown keys) — pinned by test (pin 7).
   (b) Internal creators stay NULL (upstream parity, V1
   carry): routines/chat/cases/decisions/responsibility
   `NewIssue` sites (grep-located this contract; chat issue
   at `routes_chat.rs:1201`), executor (`lib.rs:10060`).
   Their comment stamps already exist where upstream stamps
   (chat comment `routes_chat.rs:1258-1259` — opened).
   Z18-3 ratifies parity vs widening.
   (c) PATCH: NO re-stamp (upstream parity; V1 carry with
   impl-time re-confirm duty Z18-9). `PatchIssueBody`
   (`routes_issues.rs:244-258` — opened) gains NO
   `source_trust` field; `IssueUpdate` gains none.
   (d) Comment `on_behalf_of_user_id` (NEW), route
   `create_comment` (`routes_issues.rs:963-1033` — opened)
   only: switch its store call (`:999-1010` — opened) to
   `create_comment_attributed`, passing for Agent actors the
   actor's `responsible_user_id` (`auth.rs:105` — opened)
   trimmed-nonempty else `None`; Board → `None`. Author-type
   is store-derived (pin 2) — the route passes nothing.
   (e) `conversation_*` columns: NO writer this slice (no
   conversation creator, no `/new` reset — grep = 0,
   section 1). Columns stay NULL/0 — honest substrate.
   `finishDescription` initial-plan inheritance (V1 carry)
   needs no code: description is the plain column
   (`domain/lib.rs:617` — opened) and inherits the issue
   stamp's meaning once (a) lands.
4. **Read projections to widen (L-DB FIRST).**
   - Domain `Issue` (`domain/lib.rs:606-646` — opened): after
     `cancelled_at` (`:641` — opened) add, in this order:
     `source_trust: Option<Value>` with `#[serde(default)]`
     and NO skip (always emitted, explicit `null` when
     unstamped — upstream parity, Z18-1 ratifies);
     `conversation_agent_id: Option<Uuid>`,
     `conversation_user_id: Option<String>`,
     `conversation_state: Option<String>`,
     `conversation_boundary_comment_id: Option<Uuid>` each
     `#[serde(default, skip_serializing_if = "Option::is_none")]`
     (house style); `conversation_session_generation: i64`
     with `#[serde(default)]` (always emitted).
   - `issue_from` (`lib.rs:838-861` — opened) maps all six
     (`source_trust` via existing opt-JSON helper,
     `conversation_*` via opt-uuid/opt-text/opt-int helpers;
     generation via int — NOT NULL DEFAULT 0). Only two
     `Issue {` literal sites exist outside signatures:
     `issue_from` (`lib.rs:839` — opened) and
     `sample_issue` (`vocabulary.rs:18` — opened) — both
     L-DB-owned flips (section 8.1). `issue_response`
     (`routes_issues.rs:152-156` — opened) needs no change.
   - Comment `Value` projections add four ALWAYS-present keys
     (null when NULL; house opt-helper precedent
     `lib.rs:2340` — opened): `authorType`, `createdByRunId`,
     `conversationSessionGeneration`, `onBehalfOfUserId`.
     Sites: `list_comments` SELECT+json (`lib.rs:2320,2333-2342`
     — opened), `get_issue_comment` (`lib.rs:2359,2370-2379`
     — opened), `comment_value_from` (`lib.rs:5366-5379` —
     opened; used by `list_comments_window` `:8942` —
     opened). SELECTs gain `author_type, created_by_run_id,
     conversation_session_generation, on_behalf_of_user_id`
     at `lib.rs:2320,2359,8913-8914,8928-8929` — opened.
   - `list_comments_window` `human_only` predicate (both
     arms, `lib.rs:8917,8932` — opened): replace
     `(author_user_id IS NOT NULL AND author_agent_id IS NULL)`
     with `(author_type = 'user' OR (author_type IS NULL AND author_user_id IS NOT NULL))`,
     keeping the `? = 0 OR (...)` flag shape (upstream form
     via V1 carry `services/issues.ts:13508-13511`; doc
     `lib.rs:8895-8898` — opened — updated to match).
   - `p13_issue_summary` (`routes_issues.rs:2032-2042` —
     opened): unchanged (diagnostic shape carries no
     trust/conversation upstream).
5. **Recent-comments conversation branch (Lane I).** In
   `recent_comments` (`routes_issues.rs:3281-3360` — opened),
   FIRST branch on `issue.conversation_agent_id.is_some()`
   (new domain field): fetch
   `list_comments_window(company, id, descending=true, 21, human_only=false)`,
   take 20, answer
   `{comments, latestCommentId: first?.id ?? null, oldestCommentId: last_included?.id ?? null, hasMore: fetched.len() > 20}`
   (upstream `routes/issues.ts:18403-18412` — opened).
   Non-conversation path byte-unchanged and must NOT emit an
   `oldestCommentId` key (upstream omits it,
   `routes/issues.ts:18423-18427` — opened). Both branches
   keep `redact_comment_values(exposure)` (`:3351` — opened).
   Update the stale comment (`:3288-3291` — opened): the
   branch is live code, never taken until a conversation
   creator lands — no fake data, no seeded writer.
6. **Resolve-from-comment verdict: NOT SHIPPED (substrate-only).**
   V1 predicate walk (prior result 2 section 6, carried;
   load-bearing bodies re-opened section 1) against Rust:
   closable in-slice pieces exist (run columns, evaluator +
   relay pure port `routes_mcp4.rs:4023-4052` — opened, claim
   CAS `lib.rs:10715` — grep-located, governance column pin 1,
   comment predicates via pins 2–4) but four blockers stand:
   **A.** Conversation writers absent: nothing stamps
   `contextSnapshot.conversationSessionGeneration` (grep = 0),
   no `/new` reset, no conversation-issue creator.
   **B.** Review-restriction producer absent: no
   `issues.review_policy` column (section 1); all Rust call
   sites pass `restriction=None` (evaluator doc
   `routes_mcp4.rs:4058-4060` — opened). Pre-existing
   divergence shared with `/accept`.
   **C.** Run-write revocation substrate absent: upstream
   `assertAgentRunWriteAllowed` (`confirmation-comment-resolution.ts:40`
   — opened; cancellation/superseded markers, V1 carry) has
   no Rust equivalent (grep = 0, V1 carry).
   **D.** Atomicity: upstream one tx FOR UPDATE/SHARE
   (`:33-44` — opened); Rust check-then-CAS-claim has a TOCTOU
   window on run status/binding (claim predicates
   `status='pending'` only, `lib.rs:10715` — grep-located).
   Needs a dedicated tx store op before this security
   endpoint ships. Conclusion binding for the phase:
   `POST /api/issues/{id}/interactions/{interactionId}/resolve-from-comment`
   stays unregistered loud 404 (`lib.rs:1613-1614` — opened;
   `routes_mcp4.rs:35` header — grep-located). Re-entry =
   Blockers A–D closed in a later slice (section 6).
7. **Tests (oneshot + in-memory/temp SQLite the test itself
   creates only; NEW `phase18_store.rs` (L-DB) + NEW
   `routes_phase18_issues.rs` (Lane I); fixtures mirror
   `tests/source_trust.rs` and `routes_phase13_issues.rs`
   harnesses — impl re-opens them at build time).**
   Store: 0044 applies on memory + swap engines (existing
   harness precedent); defaults (source_trust NULL,
   generation 0, governance `'{}'`); `author_type` backfill
   (agent/user/NULL rows seeded raw); `create_issue_stamped`
   prealloc-id + stamp roundtrip via `get_issue`, and plain
   `create_issue` still stamps NULL; unique identity index
   rejects duplicate `(company, convAgent, convUser)`, allows
   multiple NULL-agent rows; `create_comment_attributed`
   derivations (agent/user/system + on-behalf roundtrip);
   decision-effect comment `author_type='user'` (executor
   harness precedent); window `human_only` includes
   backfilled `author_type='user'` AND NULL-type
   `author_user_id` rows, excludes agent rows (predicate
   flip pin 4 — this is the exhaustive recent-comments
   predicate change; no other `human_only` caller changes
   meaning beyond the upstream form).
   HTTP: low-trust agent (run-token + low-trust preset
   fixture) POST `/companies/{cid}/issues` → 201,
   `sourceTrust.sourceIssueId == id`, disposition
   quarantined; board create → `sourceTrust` null,
   description intact; mismatched/absent run →
   `UnverifiedRun` stamp (`sourceRunId` = actor run);
   denied preset → 403, no row; client `sourceTrust` in body
   ignored (board stamps null); PATCH description by a
   standard agent leaves the stamp unchanged (parity pin,
   Z18-9); child create (`routes_issues.rs:761-771` —
   opened) stamps identically. Comments: agent comment
   `authorType=agent` + `onBehalfOfUserId`=responsible;
   board comment `authorType=user`, on-behalf null;
   list/get/window carry the four new keys.
   Recent-comments: existing non-conversation test
   (`routes_phase13_issues.rs:669` — opened) unchanged values
   + new absence assert (no `oldestCommentId` key,
   section 8.1); conversation branch via raw-UPDATE-seeded
   `conversation_agent_id` row (no creator): 21 comments →
   20 returned, `oldestCommentId` = 20th, `hasMore=true`;
   exactly 20 → `hasMore=false`; empty → latest/oldest null.
   Deferred guard: resolve-from-comment POST still 404.

### 5.2 Z2 — import goals wave (Lane G; L-DB first)

**Ship gate: satisfied (preview+apply).** Disposition per V2
PIN (prior result 1, carried in substance; section 1
re-opened the load-bearing bodies): upstream has NO goals
portability (`company-portability.ts:8-14,85-100` — opened),
so this slice is a **Rust-invented extension**, never claimed
as upstream parity. Single-tx apply extends in place — a new
composed op / second tx is REJECTED (breaks the single-tx
rollback pin, `lib.rs:1050-1056` doc — opened). No migration
(section 3).

1. **Manifest + include gates (exact; Rust-invented shape).**
   Top-level `goals[]` entries (all optional except `title`):
   `{slug?, title, description?, level?, status?, parentSlug?,
   ownerAgentSlug?, projectSlug?, projectSlugs?[]}`.
   Identity = `slug` if present/nonempty else
   `slugify(title)` (mirror project fallback
   `routes_portability.rs:1512-1519` — opened; goals have no
   slug column, `domain/lib.rs:563-579` — opened).
   `projectSlug` (singular) is accepted as an alias, folded
   into `projectSlugs`, deduped preserving order (Z18-4
   ratifies direction goal→projects). `level` absent/null →
   `task`; `status` absent/null → `planned` (upstream goal
   defaults, V2 carry `validators/goal.ts:5-12`). Old bundles
   with no `goals` key: no-op (wave-2 test stays green).
   - IMPORT include: default JSON gains `"goals": false`
     (`routes_portability.rs:1193-1199` — opened); legal arm
     gains `"goals"` (`:1203` — opened) with the existing
     bool/`errors[]` form. `include.goals=true` plans goals;
     `false` (or absent) plans none.
   - EXPORT include: stays deferred loud. `KNOWN` gains
     `"goals"` (`:747-757` — opened, BEFORE the unknown-field
     arm); selection loop gains `"goals"` (`:765` — opened);
     include match gains a `goals` arm answering 422
     `include.goals export is deferred in the bounded portability slice`
     (mirror `:816-821` — opened) when true, accepted when
     false. Export manifest gains NO goals key and `includes`
     gains no goals flag (`:978-999` — opened, unchanged).
     This is the enumerated `include.goals` deferred-error
     flip (section 8.1): today export answers `unknown include
     field "goals"` 422 (`:823-826` — opened) and import
     preview answers it in `errors[]` (`:1216` — opened);
     after Z2 the messages above govern. No existing test
     pins the old message (grep = 0, section 1).
2. **Preview `goalPlans` (Lane G; agent-safe only).** Computed
   only when `include.goals == true` (mirror projects gate
   `:1485` — opened), appended to the preview plan object
   (`:1607-1612` — opened) as `"goalPlans"` — ALWAYS present,
   `[]` when goals excluded. `ImportValidation` gains a
   `goal_plans` field (returned at `:1573-1583` — opened).
   Replace remains impossible on this route (preview 403
   `:1174-1177`, apply 422 `:2280-2283` — opened): actions are
   `create|skip` only, NEVER update. Collision by
   `slugify(title)` against `list_goals` (`lib.rs:1851-1857`
   — opened), mirroring projects (`:1526-1544` — opened):
   no match → `{slug, action:"create", plannedTitle:title,
   existingGoalId:null, reason:null}`; match+skip →
   `{slug, action:"skip", plannedTitle:existing.title,
   existingGoalId:id, reason:"Existing slug matched; skip strategy."}`
   (reason byte-identical to `:1532` — opened); match+rename
   → `create` with `unique_project_name(title, taken)` (`:103-117`
   — opened; taken seeded from existing goal slugs + earlier
   plans in this preview), `plannedTitle` = renamed title,
   `existingGoalId` = matched id, reason `"Existing slug
   matched; rename strategy."` (mirror `:1534-1541` — opened).
   `nameOverrides[slug]` overwrites `plannedTitle` after
   planning (mirror `:1553-1564` — opened). Validation
   (preview → `errors[]` 200; apply re-validates → 422 zero
   writes via `:2293-2299` — opened): missing/empty `title`
   → `Goal title is required`; derived slug empty → same;
   bad `level` → `Goal "{slug}" has unknown level "{x}"`;
   bad `status` → `Goal "{slug}" has unknown status "{x}"`
   (exact Rust messages pinned here; enums
   `domain/lib.rs:250-266` — opened).
3. **Apply plumbing + warnings (Lane G).** (a) REQUIRED
   plumbing: both `project_inputs` pushes gain
   `"manifest_slug": slug` (plan slug) alongside the existing
   store `slug` — main push (`:2184-2202` — opened) and
   fallback push (`:2022-2028` — opened). Store slug behavior
   otherwise unchanged. (b) Goal inputs built in
   `prepare_import` after the project section (`:2204` —
   opened at `:2205-2212` return): only when
   `include.goals`. For each goal plan, find its manifest
   entry by manifest slug (mirror `manifest_slug_of`
   `:1969-1984` — opened) and emit
   `{slug, title: plannedTitle, action, existing_goal_id?,
   description?, level, status, parent_slug?,
   owner_agent_slug?, project_manifest_slugs: [...]}`.
   (c) Warnings (route-side, mirror lead `:2037-2044` —
   opened; selected/existing sets via `existing_slugs` param
   + `list_projects`/`list_goals` reads): unknown owner →
   `Goal "{slug}" owner agent "{x}" was not found among imported or existing agents; owner left unset.`;
   unknown projectSlug →
   `Goal "{slug}" references project "{x}", which was not imported or does not exist; goal was created without that project link.`;
   unknown parent →
   `Goal "{slug}" parent goal "{x}" was not found among imported or existing goals; parent left unset.`;
   self-parent →
   `Goal "{slug}" cannot be its own parent; parent left unset.`
   Unknown refs warn-and-continue (goal created
   unlinked/parentless/ownerless) — NOT abort (Z18-5).
   Bad level/status/empty title are preview `errors[]`,
   never warnings (pin 2).
4. **Store op (L-DB FIRST, exact cross-lane signature).**
   Extend in place (composed second op REJECTED):
   `pub async fn import_apply_atomic(&self, company_id: Uuid, inputs: &[Value], project_inputs: &[Value], goal_inputs: &[Value], secret_ciphertexts: &BTreeMap<String,String>) -> StoreResult<Value>`
   (current `lib.rs:1057-1063` — opened). Delegate
   `import_agents_atomic` passes `&[]` goals (`lib.rs:1021`
   — opened; its signature unchanged — catalog/teams callers
   untouched). Route callsite passes
   `&prepared.goal_inputs` (`routes_portability.rs:2349-2358`
   — opened). Return JSON gains `"goals": [{slug, id, title,
   action}]` (`lib.rs:1768-1770` — opened), action
   `created|skipped` (house words). In-tx order: agents →
   projects → **goals create → goal-links + parent second
   pass** → reportsTo pass → commit (one tx; bad FK aborts
   WHOLE apply per `lib.rs:1050-1056` — opened). Mechanics:
   pre-validate before tx (mirror `:1119-1162` — opened):
   slug/title nonempty, action ∈ create|skip|rename(alias),
   level/status ∈ enums else `InvalidData` whole-tx abort.
   `goals_by_slug`/`goals_by_id` from `SELECT id, title`
   (mirror `:1428-1445` — opened). Skip resolves
   `existing_goal_id` in-company (`goals_by_id`) else
   `InvalidData` abort (mirror `:1469-1473` — opened), then
   STILL inserts links. Create INSERTs `goals` incl.
   `description`/`status` columns with fresh id + stamp —
   do NOT call `create_goal` (omits desc/status
   `lib.rs:1829` — opened; pool-bound). Parent/owner start
   NULL on create; parent pass UPDATEs `parent_id` (mirror
   reportsTo `:1743-1766` — opened; self-parent → leave NULL
   `:1754-1756` — opened). Resolution for
   `project_manifest_slugs`/`parent_slug`/`owner_agent_slug`:
   imported-by-MANIFEST-plan-slug FIRST (goal links the NEW
   renamed project id — the plannedName trap; requires the
   `manifest_slug` plumbing pin 3), then skipped-existing
   (same map), then pre-existing `slugify(name)` /
   `slugify(title)` maps. Unknown project/parent/owner →
   skip silently in-tx (route already warned, pin 3) — never
   abort. Links per project (deduped, listed order):
   `INSERT INTO project_goals (project_id, goal_id,
   company_id, created_at, updated_at) ... ON CONFLICT(project_id, goal_id) DO NOTHING`
   (PK `0001_phase1.sql:135` — opened) + first resolved link
   per goal sets `projects.goal_id` ONLY where currently
   NULL (legacy sync, Z18-6; applies to skip-goals too).
5. **Responses + header (Lane G).** Preview: `plan.goalPlans`
   (pin 2) + `include.goals` echo via the default-`false` JSON
   (pin 1). Apply response gains
   `"goals": [{id, title, action}]` stripped like agents/
   projects (`:2395-2420` — opened). `company.imported`
   activity (`:2374-2392` — opened): UNCHANGED (agent/project
   counts only — no goalCount invented). Module header
   (`:8-11` — opened) updated: goals wave landed import-only;
   export goals deferred loud (pin 1); the stale
   "Manifest has NO goal field" comment (`:1960-1961` —
   opened) rewritten.
6. **Tests (oneshot + memory store; inline Lane-G cases in
   `routes_portability.rs` mirroring wave-2 (`:3542` —
   grep-located) + store rollback cases in `phase18_store.rs`
   (L-DB); setup precedent `:2437-2444` — opened).**
   (1) preview create/skip/rename + nameOverrides, `goalPlans`
   shapes byte-pinned; (2) unknown projectSlug → warning +
   create-unlinked; bad level → preview `errors[]` + apply
   422 zero writes (mirror wave-2 bad-env-kind); (3) apply
   create: `projects.goal_id` set AND `project_goals` row
   (direct SQL assert); (4) rename-link: goal links NEW
   renamed project id, not the matched existing id (pin 4
   trap); (5) skip-link existing goal (goal_id set-if-NULL
   both branches); (6) reapply skip idempotent (counts +
   join unchanged); (7) reapply rename creates `Title 2`
   (pinned non-idempotent); (8) rollback: store-level bad
   `existing_goal_id`/bad level → agents+projects+goals
   zero; (9) parent chain out-of-order manifest +
   self-parent warning; (10) owner imported-agent + ghost
   owner warning; (11) M:N two projectSlugs → 2 join rows,
   `goal_id` = first; duplicate projectSlugs deduped;
   (12) export `include.goals=true` → 422 deferred msg,
   `false` → 200 with no goals manifest key; (13) old bundle
   without `goals` key = no-op, wave-2 test green unchanged;
   (14) `include.goals` non-bool → preview `errors[]`.

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane that
cannot honour the envelope reports BLOCKED, never invents a
success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions assign both-halves combined deny reasons (upstream `decisions.ts:476-478`) | executor-first `userReason`-only deny stands (unchanged) | combined-deny alignment in executor (X16-9 carried loud) |
| Skills DELETE tx-serialization window (W15-1) | deferred-tx residual stands; guard verdicts in-tx, loud 422, never fake success | tx-serialization substrate (W15-1 carry) |
| Skills lease-window protected parity (W15-4) | bounded fail-closed approximation stands; lease parity **deferred** — needs lease substrate/migration | run-pin/lease substrate slice (W15-4 carry) |
| Lenient cancel unreachable (W15-5) | carried loud unchanged | executor alignment (W15-5 carry) |
| Secrets proposals pg advisory quota lock (upstream `createWithinQuota`) | **DIVERGENCE (loud, Y17-7)**: count-then-insert stands; SQLite serialized writes mitigate | quota-lock substrate (Y17-7 carry) |
| Webhook none mode (D1) | **DEFERRED**: none mode not shipped; existing loud behavior unchanged (`BACKLOG.md:38`) | webhook none-mode slice (D1 carry) |
| Secrets `secrets:propose` decide gate (upstream `secrets.ts:151-158`) | **DIVERGENCE D1 (loud)**: omitted, no decide faked (Phase-17 posture stands) | access/decide substrate (D1 carry) |
| Issues resolve-from-comment (`POST .../interactions/{id}/resolve-from-comment`) | **ABSENT loud 404**: unregistered, no catalog row (`lib.rs:1613-1614` — opened); `routes_mcp4.rs` untouched | Blockers A–D closed: conversation writers + review-policy producer/restriction + run-write revocation + atomic claim tx (section 5.1 pin 6) |
| Issues conversation writers (conv-issue creator, `/new` reset, turn snapshot generation stamp, fast-response generation) | **DEFERRED**: `conversation_*` columns stay NULL/0 (honest substrate, section 5.1 pin 3e); recent conversation branch live-but-untaken, never faked | in-app chat lane |
| Issues identity CHECK + channel-exclusion CHECK (upstream `issues.ts:122-130,242-245`) | **NOT PORTED**: unique index only (pin 1); invariants enforced when a conversation creator lands | conversation creator slice |
| Issues comments derived-author / fast-response / actor-profile / kv / schema / no-sync columns (upstream `issue_comments.ts:32-34,38,47-50`) | **DEFERRED**: no columns, no reader faked | comment-substrate slice |
| Issues internal-creator `source_trust` stamping (routines/chat/cases/decisions/responsibility) | **DEFERRED (parity)**: NULL stamps stand (section 5.1 pin 3b, Z18-3) | creator-stamp widening decision |
| Portability export goals (`include.goals=true`, top-level goals selection) | **DEFER loud 422** `include.goals export is deferred in the bounded portability slice` (section 5.2 pin 1; mirror projects); `false` accepted; manifest gains no goals key | export projects+goals wave |
| Portability goals replace/board_full update path (upstream has no goals portability at all) | **ABSENT**: agent-safe `create\|skip` only (section 5.2 pin 2); no update action faked | owner portability-parity decision |
| Postgres live proof `0006`–`0044` | deferred loud (range extends by 0044) | owned instance only |

Not in this phase and not re-decided here: secrets declarations
mediation, chat management remainder, access Tier C/OAuth-AS,
issues deferred families beyond substrate (queued-comments,
recovery, watchdog, work-products, attachments, feedback,
access-grants, tree-control, compact, search), import
issues/skills waves, teams projects wave, plugin registry —
all stay as registered in `BACKLOG.md:38` and the Phase-11
inventory addenda through section 14.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers below
VERBATIM to `docs/plans/2026-12-09-phase11-inventory.md` at
close-out (this lane edits ONLY this contract file; the append
must be mechanical). The inventory currently ends at section
14, the Phase-17 addendum (verified by tail read this
contract). This block becomes section 15. Reclassification
applies per landed slice on verification, never on merge alone.
Lanes never edit this block.

<!-- BEGIN Phase 18 addendum (verbatim) -->
### 15. Phase 18 addendum (2026-12-09-phase18-contract)

| Slice id | Routes | Phase-18 classification |
|---|---|---|
| issues-long-tail — substrate columns (Z1) | 0 new (existing create/child/comment/recent-comments paths widened) | PRESENT DIVERGENT-BOUNDED (0044 issues.source_trust + conversation identity/session columns + unique identity index, HTTP-create issue stamp via prealloc id + resolver (denied 403, board null, client stamp ignored, PATCH no-restamp), comment author_type stamp + backfill, on_behalf_of_user_id FK-less deviation, governance '{}' substrate, widened Issue/comment projections + upstream human_only predicate, recent-comments conversation branch live-but-untaken (no creator); resolve-from-comment ABSENT-FEASIBLE deferred loud 404 (blockers: conversation writers, review-policy/restriction producer, run-write revocation, atomic claim tx); identity/channel CHECKs + derived-author/fast-response columns deferred loud) |
| company portability — import goals wave (Z2) | 0 new (existing imports/preview + imports/apply widened) | PRESENT DIVERGENT-BOUNDED (Rust-invented goals[] manifest extension — upstream has no goals portability: optional slug derived slugify(title), goal->projectSlugs (+singular alias, deduped), level/status defaults task/planned; include.goals legalized import / deferred loud 422 export (manifest unchanged, no goals key); agent-safe preview goalPlans (create/skip/rename Title 2, nameOverrides) + single-tx apply (goals create incl description/status, project_goals links ON CONFLICT DO NOTHING + legacy projects.goal_id first-link set-if-NULL, parent second pass, manifest-slug-first resolution so renamed projects link correctly, warn-and-continue unknown refs); replace/update absent) |

<!-- END Phase 18 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 18)

Coordinator runs gates at close-out; lanes keep tests green and
do NOT commit. Every lane runs with `CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1061 tests enumerated, 0
   failed** (`HANDOFF.md:7-8`; `--list` count reported
   alongside). Final = 1061 + new tests − flipped assertions
   (flips enumerated in 8.1 change expectations or add
   mechanical args, never delete coverage; the two
   expectation flips are the `human_only` predicate widening
   and the `include.goals` message/legalization flip).
   Zero failures.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies fmt
   at close-out if needed).
4. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions);
   `cargo audit` no new vulnerabilities.
5. Smokes IF PRESENT (coordinator runs; lanes must not break
   APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py` if present
   at close-out (`HANDOFF.md:15-16` — opened). Smoke edits are
   coordinator-owned, never lane-owned.
6. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound).
7. Migrations: fresh in-memory migrate applies `0001`–`0044`
   in order on SQLite; exactly one new file
   (`0044_issue_conversation_trust.sql`); BOTH fresh pins
   advanced per section 8.1; no existing DB touched; no
   `DATABASE_URL` used anywhere.
8. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` + `crates/paperclip-domain/src/lib.rs`
   touched by L-DB only; `routes_issues.rs` Lane I only;
   `routes_portability.rs` Lane G only; `routes_mcp4.rs`,
   `routes_chat.rs`, `routes_decisions.rs`, `trust_preset.rs`
   untouched; server `lib.rs`/`main.rs` INT only (expected
   zero edits); `error.rs` untouched; upstream tree untouched;
   each lane's diff confined to its section-4 files (plus its
   NEW test files and section 8.1 flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

- **Migration pins (L-DB):** BOTH advance 43 → 44:
  `store.rs:964` `fresh_migrate_applies_0001_through_0043`
  → through-0044 (count 43 → 44, latest
  `0043_company_secret_proposals` → `0044_issue_conversation_trust`,
  ledger comment +1 line — opened) AND `phase13_store.rs:271`
  (len 43 → 44, `versions[42]` → `versions[43]` =
  `0044_issue_conversation_trust` — opened). These are the
  ONLY `store.rs`/`phase13_store.rs` changes.
- **Domain `Issue` literals (L-DB):** `issue_from`
  (`lib.rs:839` — opened) maps the six new fields;
  `sample_issue` (`vocabulary.rs:18` — opened) gains the six
  fields (`source_trust: None`, conversation optionals
  `None`, generation `0`). No other `Issue {` literal sites
  exist (grep this contract, section 5.1 pin 4).
- **`import_apply_atomic` call sites (L-DB flips):**
  `phase12_store.rs:1223,1278,1288,1304` (grep-located this
  contract) each gain a `&[]` goals argument; assertions
  unchanged (`goal_inputs` empty = prior behavior). Delegate
  (`lib.rs:1021` — opened) and route (`routes_portability.rs:2351`
  — opened) callsites are owner updates, not test flips.
  `import_agents_atomic` callers (`phase11_store.rs`,
  `routes_catalog.rs:1650` — grep-located) gain NOTHING.
- **Recent-comments conversation predicate (Lane I):**
  existing `recent_comments_dedupe_latest_and_has_more`
  (`routes_phase13_issues.rs:669` — opened) keeps every
  value assertion byte-identical (its `author_user_id`
  human row still qualifies under the widened predicate via
  the NULL-type arm, and store-stamped rows now carry
  `author_type='user'`) and gains ONE additive assert: the
  non-conversation body has NO `oldestCommentId` key.
  Conversation-branch cases are NEW tests (section 5.1
  pin 7), not flips. Any existing window test whose expected
  set changes under the upstream predicate beyond this file
  must be reported BLOCKED for amendment — never flipped
  unlisted (impl re-greps `list_comments_window` callers at
  build time; expected change surface is exactly this pin).
- **`include.goals` deferred-error flip (Lane G):** NO
  existing assertion flips (grep = 0 goals assertions,
  section 1). Behavior flips under NEW tests (section 5.2
  pin 6 (12)(14)): export `include.goals=true` 422 message
  `unknown include field` → deferred message; import preview
  `errors[]` unknown-field → legal bool planning. If
  impl-time search finds any existing assertion on either
  message, the lane stops and reports BLOCKED for a contract
  amendment — it never flips unlisted.
- **No-flip pins:** `NewIssue` literals (48 sites) untouched
  (Z18-8 deviation); `create_comment` signature/callers
  untouched (delegate preserves it, section 5.1 pin 2);
  wave-2 portability test (`routes_portability.rs:3542` —
  grep-located) green unchanged (old bundle no-op);
  `source_trust.rs` comment-stamp tests green unchanged
  except additive new-key asserts in the NEW Lane-I file
  (existing files gain no edits).
- Everything else stays green byte-identical. NEW tests
  required per slice: Z1 (`phase18_store.rs` +
  `routes_phase18_issues.rs`), Z2 (inline cases in
  `routes_portability.rs` + rollback cases in
  `phase18_store.rs`).

## 9. Open decisions (loud; lanes never resolve)

- Z18-1 — Domain `sourceTrust` emission (Z1 pin 4): pinned
  always-emitted explicit `null` (upstream parity) vs house
  skip-none. Coordinator ratifies before L-DB lands the
  domain edit; flipping is a one-line amend (add
  `skip_serializing_if`) that must precede Lane I tests.
- Z18-2 — `on_behalf_of_user_id` FK-less deviation (Z1 pin 1):
  pinned plain TEXT, no REFERENCES (upstream FK authUsers
  SET NULL, `issue_comments.ts:25` — opened; Rust sentinel
  `local-board` has no user row). Coordinator records
  acceptance; funding a users-table FK is out of scope.
- Z18-3 — Internal-creator stamping parity (Z1 pin 3b):
  pinned NULL stamps for routines/chat/cases/decisions/
  responsibility creators (upstream parity, V1 carry).
  Coordinator records acceptance or amends Lane I scope
  BEFORE L-DB lands (widening would reopen section 4).
- Z18-4 — Goals manifest link direction (Z2 pin 1): pinned
  goal→`projectSlugs` (+ singular `projectSlug` alias)
  over project→`goalSlug` (upstream manifest has neither —
  invented either way, V2 carry). Coordinator ratifies
  before Lane G starts; reversing changes pin 3 shapes.
- Z18-5 — Unknown `projectSlug` handling (Z2 pins 3–4):
  pinned warn-and-create-unlinked (upstream issue/lead
  parity, lead form `routes_portability.rs:2041-2044` —
  opened) vs 422 abort. Coordinator records acceptance
  before Lane G starts pin 3.
- Z18-6 — Skip-goal `projects.goal_id` (Z2 pin 4): pinned
  set-if-NULL (join always; legacy column only when NULL)
  vs join-only-never. Coordinator records acceptance before
  L-DB lands the goals section.
- Z18-7 — Goal slug required vs derived (Z2 pin 1): pinned
  derived-optional (`slugify(title)` fallback, mirror
  projects `:1518` — opened). Coordinator records acceptance
  before Lane G starts pin 2.
- Z18-8 — Additive-op plumbing deviation (Z1 pin 2): pinned
  `create_issue_stamped` + `create_comment_attributed`
  (signatures preserved, zero literal/caller flips) over
  V1's `NewIssue`-fields + `create_comment`-param plumbing
  (48 literal sites, ~35 files). Outcome-identical; simpler
  ownership. Coordinator ratifies before L-DB starts; the
  V1 plumbing remains available by amendment if preferred.
- Z18-9 — PATCH no-restamp re-confirmation (Z1 pin 3c):
  pinned NO re-stamp on upstream parity (V1 carry; upstream
  PATCH schema stripping was not read directly by V1).
  Lane I re-confirms against upstream `routes/issues.ts`
  PATCH construction at build time; contradiction → STOP,
  BLOCKED, coordinator amends before any stamp code lands.

Coordinator rulings already recorded and NOT reopened here:
**X16-9 CARRIED loud** — assign both-fail reports
`userReason` only. **W15-1, W15-4, W15-5 CARRIED loud.**
**Y17-7 CARRIED loud** — quota count-then-insert. **D1
CARRIED loud** in both senses (webhook none mode deferred;
secrets decide omission divergence) — section 6.

## 10. Research-lane gaps carried (not hidden)

Both verify results were read in full (every handoff part)
and are cited per slice above. Items the verify lanes left
open — NOT hidden, NOT waived — are binding impl-time checks
for the implementing lane:

- Z1 (V1 unresolved, carried): (a) domain `sourceTrust`
  emission → Z18-1; (b) `on_behalf_of_user_id` FK-less
  deviation → Z18-2 (now pinned with upstream body opened);
  (c) internal creators left unstamped → Z18-3.
  (d) Upstream PATCH schema `source_trust` stripping not
  read directly by V1 → Z18-9 impl-time duty (Lane I).
  (e) Upstream chat-channels issue-create stamp parity was
  not traced to the insert site by V1 → Lane I impl-time
  duty: confirm chat-ingress issues stay honestly NULL
  under pin 3b or report BLOCKED; never widen silently.
- Z1 store-agent note (this contract): the resolver's DB
  policy read (`trust_preset.rs:877-880` — opened) makes the
  prealloc-id stamp resolve policy None; correct today
  (no `executionPolicy` create input,
  `routes_issues.rs:231-240` — opened). If Lane I adds such
  input it must first amend `IssueTrustContext` — out of
  scope here.
- Z2 (V2 decisions a–d, carried): link direction → Z18-4;
  unknown projectSlug warn vs abort → Z18-5; skip-goal
  `goal_id` handling → Z18-6; derived-optional slug →
  Z18-7. V2's remaining upstream pins (agent/project preview
  rules `:5111-5187`, apply order, goals schema/join
  semantics — result-1 carry) are NOT re-opened here beyond
  section 1; Lane G re-opens them at build time before
  relying on any unstated detail. The manifest extension is
  Rust-invented: no lane may claim upstream parity for it.
- Impl-time duty (both slices): line numbers in this
  contract were re-opened at `checkpoint/0.1.19` (`ea903b1`).
  L-DB lands first and shifts `lib.rs` lines below its
  insertion points (0044 registry after `:194`; goals
  section inside `import_apply_atomic`); Lane I/Lane G
  re-derive exact lines at build time from the symbols named
  here — the pins rest on the bodies, not on stale numbers.
  Items cited as grep-located in section 1/5 (executor
  caller `lib.rs:10060`, unit-test caller `lib.rs:21683`,
  commit `:1767`, `leadWarning` `:1735`, catalog rows
  `lib.rs:1405,1410,1722`, `.stamp()` `trust_preset.rs:758-763`,
  review-policy hits `routes_mcp4.rs:3994`,
  `phase12_store.rs` callers, wave-2 test
  `routes_portability.rs:3542`) must be body-opened by the
  owning lane before editing near them.

No slice above claims evidence it does not cite. Amendments to
this contract (0044 ledger changes, Z18 resolutions, flips)
are coordinator-owned and recorded loud before the affected
lane starts.
