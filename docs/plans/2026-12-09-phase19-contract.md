# Phase 19 contract — SELECT* hardening, import issues wave

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.20` (`015ba97`, VERSION 0.1.20, migrations end
`0044_issue_conversation_trust`, 1096 tests enumerated per
`HANDOFF.md:7-9` — opened; `git tag -l checkpoint/0.1.20` hits —
run this contract).

Sources for every pin below: `BACKLOG.md:39` (Phase 19+ line
naming SELECT* hardening on altered tables / flake triage and
the import issues wave — opened), `HANDOFF.md:3,7-9` (seam +
1096 tests + phase8 SELECT* race under triage — opened), the
Phase-18 contract (`docs/plans/2026-12-09-phase18-contract.md`
sections 6, 8.1, 9 — carried rows restated in section 6 here),
and the two Phase-19 verify lanes (prior results 1 and 2, read
in full for this contract, every handoff part: result 1 = V1
verify + PIN (SELECT* census 164+1, ALTER inventory, sqlx
statement-cache panic mechanism, 37 MUST-FIX sites on 10
altered/rebuilt tables with exact final-schema lists,
replacement rule, deterministic-harness + flake-repeat
verification plan); result 2 = V2 verify + PIN (upstream
manifest/preview/apply issue facts, Rust current-state anchors,
bounded-direct-read manifest pin, preview `issuePlans` pin,
apply order + store-section pin, deferred-loud sub-shapes,
10-case test matrix; trim points (a)–(d) in its notes carried
as A19-3…A19-6 here)). This contract re-opened every
load-bearing citation below against the current trees
(section 1); items carried from the verify lanes without
re-opening are attributed to them in place and stay impl-time
re-verification duties where noted (section 10).

Carried loud, not reopened (section 6): **X16-9** (assign
both-fail reports `userReason` only), **W15-1** (skills DELETE
tx-serialization window), **W15-4** (skills lease-window parity
deferred), **W15-5** (lenient cancel unreachable), **Y17-7**
(proposals quota advisory-lock absence), **D1** in both
recorded senses — webhook none mode (`BACKLOG.md:39`) and the
secrets `secrets:propose` decide-gate omission divergence
(Phase-18 contract section 6, D1 rows), and
**resolve-from-comment Blockers A–D** (conversation writers +
review-policy producer/restriction + run-write revocation +
atomic claim tx; still loud 404). None is touched by either
slice here.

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

- Committed HEAD is `015ba97` (`checkpoint/0.1.20`, Phase 18);
  VERSION is `0.1.20` (workspace root `VERSION` file — opened).
  Committed migrations end at `0044_issue_conversation_trust.sql`
  (verified by listing `crates/paperclip-db/migrations/`; file
  opened in full: `0044:33-38` issues +6, `:41-42`
  issue_comments +2, `:43` companies +1). **No migration is
  allocated this phase** (section 3). The fresh-migrate pin is
  through-0044 already and does NOT move:
  `crates/paperclip-db/tests/store.rs:964`
  (`fresh_migrate_applies_0001_through_0044`, count 44 at
  `:983`, latest `0044_issue_conversation_trust` at `:985-989`
  — opened) and its twin
  `crates/paperclip-db/tests/phase13_store.rs:271`
  (`fresh_migrate_applies_0001_through_0044_in_order` —
  grep-located this contract).
- A1 census re-verified by recount (this contract): `SELECT *`
  hits = **164** in `crates/paperclip-db/src/lib.rs` + **1** in
  `crates/paperclip-server/src/routes_cases.rs:350`
  (`case_issue_links`, inline by-name reader at `:360-367` —
  opened); case-variant grep (`select *` case-insensitive
  minus hits) = 0 new lines — no lowercase variants exist.
  Every mapper reads BY NAME only: helpers
  `text/opt_text/int/opt_int` (`lib.rs:254-272` — opened) take
  `column: &str` via `try_get`; a missing column is loud
  `InvalidData` (`:256`), never silent. Column ORDER is
  irrelevant; column PRESENCE is required. House precedent
  already explicit: `issue_comments` (ALTERed by 0029/0044,
  zero SELECT*) selects an explicit list at
  `lib.rs:2827-2829` — opened.
- A1 mechanism + ALTER inventory (prior result 1, carried;
  sqlx internals not re-opened here → impl duty, section 10):
  sqlx 0.9.1 (`Cargo.toml:29` — grep-located this contract)
  caches prepared-statement column metadata at prepare time;
  another connection committing `ADD COLUMN` on the same file
  leaves a prepared `SELECT *` stepping with a stale column
  count → worker panic (`len is 15 but index is 15` shape).
  ALTER inventory (prior result 1 evidence, grep over
  `migrations/`): `0002` user(+2), `0004` heartbeat_runs(+2),
  `0005` board_claims(+1, no SELECT*), `0015` issues(+1),
  `0022` projects/issues(+1 ea), `0028` company_skills(+5),
  `0029` issue_comments(+1), `0035` board_api_keys(+1),
  `0036` company_secrets(+15), `0037` REBUILD
  document_annotation_threads/comments/reactions, `0044`
  issues(+6)/issue_comments(+2)/companies(+1) (0044 re-opened
  above). No other DROP/RENAME/ALTER migrations. Companies
  arithmetic re-verified here: CREATE 15 cols
  (`0001_phase1.sql:29-45` — opened) + `0044:43` = 16.
- A1 exact lists re-derived by this contract: applying
  `migrations/0001..0044` in order to fresh in-memory SQLite
  and reading `PRAGMA table_info` per swept table. All 10
  MUST-FIX lists from prior result 1 cross-check byte-identical
  against this derivation (section 5.1 pin 2); the 44 sweep
  tables' lists + sites are pinned in section 5.1 pin 3.
  Store wiring re-opened: `pool_options` (`lib.rs:446-460` —
  opened; `after_connect` PRAGMAs `:454-456`, no
  statement-cache config), `connect` (`:462-472`, sqlite
  max_connections=4, migrate inside connect), `connect_memory`
  (`:476-482`, max 1), `migrate` (`:485-513` — opened;
  sequential, one tx per migration `:504-511`).
- A1 flaky-test shape re-opened:
  `plugin_config_concurrent_first_writes_both_succeed`
  (`crates/paperclip-db/tests/phase8_store.rs:925` — opened;
  fresh uuid temp file `:930-934`, `Store::connect` `:935`
  completes migrate before `make_company` `:938`).
  `create_company` (`lib.rs:892-912` — opened) ends in
  `get_company` (`:911`); `get_company` SELECT* is at
  `lib.rs:915` with `Ok(None)` → NotFound only at `:919`
  (opened). Prior result 1 unresolved stands: as written at
  HEAD this test cannot prepare a pre-0044 SELECT* on its own
  pool; the proven precondition is only cross-connection
  (prepare pre-ALTER → ALTER commits elsewhere → step).
  Section 5.1 pin 5 pins the deterministic harness as the
  gate, not this test's pass/fail history.
- A2 Rust current state re-verified (all opened this
  contract). Export: `include.issues=true` → loud 422
  `include.issues export is deferred in the bounded
  portability slice` (`routes_portability.rs:821-826` —
  opened; non-empty top-level `issues`/`projectIssues`
  arrays same message `:770-789` — opened). Import:
  `validate_import` include default keeps `issues:false`
  (`:1199-1206` — opened); requested `issues:true` pushes
  errors[] `include.{key} import planning is deferred in
  the bounded portability slice` and stays false
  (`:1216-1221` — opened; non-bool `issues` currently
  silently ignored — no `as_bool` check in that arm, unlike
  the `:1210-1214` boolean arm). Preview response hardcodes
  `"issuePlans": []` (`:1799` — opened). `ImportValidation`
  carries `agent_plans/project_plans/goal_plans`, no issue
  field (`:1139-1150` — opened). Manifest source is bounded
  direct-read (`body.manifest` else `manifest.json` file,
  `:1120-1133` — opened; whole package-file parser deferred
  `:1122-1125`); projects/goals waves read
  `manifest.projects[]`/`manifest.goals[]` directly
  (`:1493-1497`, `:1582-1586` — opened). `prepare_import`
  signature ends `(include_projects, project_plans,
  include_goals, goal_plans)` (`:1927-1942` — opened);
  `PreparedImport{inputs, project_inputs, goal_inputs,
  ciphertexts, warnings, missing_required}` (`:1914-1921` —
  opened). Apply: preview errors abort 422 zero writes
  (`:2679-2685` — opened); store call
  `import_apply_atomic(company_id, &prepared.inputs,
  &prepared.project_inputs, &prepared.goal_inputs,
  &prepared.ciphertexts)` (`:2737-2747` — opened); success
  body `{companyId, agents, projects, goals, warnings}`
  (`:2819-2825` — opened). Goals-wave warning precedent
  (route computes known-sets pre-tx, exact strings):
  `:2429-2464` known-set build and `:2547-2572` warn forms
  (opened). Inline test setup: oneshot memory store
  (`:2842-2849` — opened).
- A2 store current state re-verified (all opened).
  `import_apply_atomic(company_id, inputs, project_inputs,
  goal_inputs, secret_ciphertexts)` (`lib.rs:1105-1112` —
  opened; doc order agents→projects→goals→reportsTo, ONE
  tx, `:1041-1050` — opened). `NewIssue{project_id,
  goal_id, parent_id, title, description, priority,
  assignee_agent_id, assignee_user_id,
  blocked_by_issue_ids}` (`lib.rs:701-711` — opened) — NO
  status/billing/timestamps/workspaceKey/monitor fields;
  `NewIssue {` grep hits = 51 (grep this contract; prior
  result 2 counts 51 constructors) — extending the struct
  is rejected (section 5.2 pin 4). `create_issue_in_tx(
  conn, company_id, id, &NewIssue, created_by_user_id,
  source_trust)` (`lib.rs:2348-2355` — opened): same-company
  validation incl. per-blocker (`:2367-2406` — opened),
  self-block Conflict (`:2392-2396` — opened), cycle walk
  (`:2412-2434` — opened), in-tx counter CASE
  self-correcting vs MAX(issue_number) (`:2439-2451` —
  opened), INSERT omits `status` so DB default `'backlog'`
  applies (`:2454-2457` — opened; default at
  `0001_phase1.sql:170` — opened), then inserts `blocks`
  relations (`:2490-2505` — opened). Comments:
  `issue_comments.presentation/metadata` TEXT cols exist
  (`0001_phase1.sql:243-244` — opened);
  `create_comment_attributed` is pool-bound (`&self.pool`,
  `lib.rs:2814` — opened), derives `author_type`
  (`:2786-2792` — opened), stamps now, takes NO
  presentation/metadata/created_at params (`:2774-2785` —
  opened). Labels: `list_labels/create_label` pool ops
  (`lib.rs:17588-17628` — opened); no issue-label join
  substrate (prior result 2 evidence — `0031_labels.sql`
  not re-opened here). Earliest-goal + relation-summary
  read ops exist (prior result 2 evidence — attributed).
- A2 upstream facts: re-opened spot checks —
  `CompanyPortabilityInclude.issues: boolean`, no goals
  field (`packages/shared/src/types/company-portability.ts:8-14`
  — opened); `CompanyPortabilityPreviewIssuePlan {slug,
  action: "create"|"skip", plannedTitle, reason}`
  (`:365-370` — opened). Everything else (manifest entry
  fields `:178-212`, TASK.md-built manifest, unconditional
  `create` preview plans, sequential apply order/resolution
  rules, identifier allocation ignoring manifest id) is
  prior result 2 evidence, attributed in place (section
  5.2 pins) with impl-time re-verification duties
  (section 10). Catalog rows for both widened paths already
  exist: `imports/preview` (`lib.rs:1405` — opened),
  `imports/apply` (`lib.rs:1410` — opened) — no INT rows
  needed either slice.

## 2. Slice map (smaller chunk: two slices, DB lane first)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| A1 | L-DB only | SELECT* hardening, db-only: replace every `SELECT * FROM <t>` in `crates/paperclip-db/src/lib.rs` (164 sites, 55 tables) with the pinned full final-schema column list, rest of each query byte-identical. No migration, no route change, no server-file edit (`routes_cases.rs:350` stays deferred loud, section 6) | db-store hardening (flake triage) | GO full sweep per section 5.1 pins (37-site MUST-FIX subset = merge floor, A19-1); deterministic upgrade harness is the gate |
| A2 | Lane G (`routes_portability.rs`) + L-DB | Import issues wave: preview `issuePlans` + apply in the existing preview/apply routes (no new routes, no migration — substrate complete). Store gains the issues section inside `import_apply_atomic`'s single tx (agents→projects→goals→issues→reportsTo); deferred sub-shapes answer loud warnings, recurring aborts loud (section 5.2) | company portability (issues wave) | GO preview+apply incl. comments + preserved timestamps per section 5.2 pins (trim points A19-3…A19-8); export `include.issues` stays deferred loud 422 |

Execution order is binding: **L-DB implements FIRST, alone**
— A1 landing (section 5.1), then the A2 store extension
(section 5.2 pin 4) — and only then does Lane G start,
against landed signatures. INT merges last and is expected
to make **zero edits** (catalog rows for every widened path
already exist, section 1). A server lane whose store ops
have not landed reports BLOCKED-BY-LDB, never invents a
local stub store. A2 without `include.issues` (or an old
bundle with no `issues` key) is a byte-identical no-op
wave: `issue_inputs` empty, preview `issuePlans: []`.

## 3. Migration ledger (pinned once; lanes never renumber)

**No slice ships a migration.** Fresh-migrate stays exactly
`0001`–`0044`; both fresh pins stay through-0044
(section 8.1: zero migration flips).

| Slice | Migration | Why |
|---|---|---|
| A1 | none | Hardening only: explicit lists name columns the existing DDL already defines (final schema = CREATE + ALTER appends, section 5.1 pin 3). No DDL change of any kind. |
| A2 | none | Substrate complete: `issues` cols (incl. 0044 trust/conversation), `issue_comments.presentation/metadata` (`0001:243-244` — opened), `issue_relations`, goals substrate all exist. The gap is store ops + route planning only. V2 forces no schema gap at contract time; if impl-time verify proves one, the lane stops and reports BLOCKED — the coordinator amends this ledger first (any A2 migration would be 0045) — never mid-lane. The one true substrate absence (issue-label join) is deferred loud, NOT migrated (section 5.2 pin 6). |

Lanes never renumber, never shadow a number, never edit a
shipped migration. Postgres live proof stays `0006`–`0044`
(range unchanged) and DEFERRED loud (section 6).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only, sole
  owner** (A1: 164 SELECT* replacements, section 5.1; A2:
  `import_apply_atomic` signature + delegate + issues
  section, section 5.2 pin 4; NEW
  `crates/paperclip-db/tests/phase19_store.rs` — A1 harness
  + A2 store rollback cases). L-DB runs FIRST and alone
  (section 2). Enumerated mechanical test flips in
  `phase12_store.rs`/`phase18_store.rs` are L-DB-owned this
  phase (section 8.1). `crates/paperclip-domain/src/lib.rs`:
  **no lane edits it** — A1 needs no domain change
  (`*_from` mappers unchanged, they read by name);
  A2 returns lane-internal JSON like the goals wave.
- Lane G: `crates/paperclip-server/src/routes_portability.rs`
  only (its inline `#[cfg(test)]` cases live in the same
  file; setup `routes_portability.rs:2842-2849` — opened).
  No new A2 server test file; store-level rollback cases
  land in L-DB's `phase19_store.rs`. Lane G starts only
  after both L-DB landings (section 2).
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only**. INT's expected edits: **none** (catalog rows
  exist, section 1; no new routes either slice). INT edits
  `lib.rs` ONLY if the catalog changes — any such edit
  needs a coordinator amendment recorded loud first.
- `crates/paperclip-server/src/routes_cases.rs`: **no lane
  edits it** this phase. Its `SELECT *` site (`:350` —
  opened) is out of A1 by the db-only pin and stays as the
  single known remaining server SELECT* (section 6,
  A19-2). Touching it fails the ownership audit.
- `crates/paperclip-server/src/error.rs`: **no lane edits
  it** this phase (A2 needs no new variant: 422 aborts map
  through the existing errors[] envelope at
  `routes_portability.rs:2679-2685` — opened).
- Shared/existing test files are edited ONLY where section
  8.1 lists a flip. No lane edits another lane's files.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs
  with `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 A1 — SELECT* hardening, db-only (L-DB only)

**Ship gate: satisfied.** Prior result 1 verdict carried:
the panic class is real (mechanism section 1), the fix is a
mechanical token swap that cannot change results (by-name
reads, section 1), and no rejected alternative closes the
window (pin 4).

Pin 1 — scope (binding; trim only via A19-1 amendment):
full db sweep, all **164 sites in
`crates/paperclip-db/src/lib.rs` across 55 tables**. The
**37 MUST-FIX sites on 10 ALTERed/rebuilt tables** (pin 2)
are the labelled merge floor: they alone close the proven
panic class. Sweeping the remaining 127 sites in the same
landing is pinned (not optional) because the replacement
rule is identical per site, the lists are generated once
(pin 3), and any table ALTERed next would otherwise
reintroduce the class at its first new column. If the
coordinator trims to the floor (A19-1), the 127 unswept
sites re-register loud in section 6 by amendment — never
silently dropped — and the grep gate degrades per pin 6.
The single server site (`routes_cases.rs:350`) is OUT of
A1 scope by the db-only pin in all variants (A19-2).

Pin 2 — MUST-FIX exact lists (final-schema order = CREATE
order + ALTER appends; cross-checked this contract per
section 1). Replacement per site: `SELECT * FROM <t>` →
`SELECT <list> FROM <t>`, rest of WHERE/ORDER/LIMIT
byte-identical, `?` placeholders and quoted `"user"` kept
as-is. E.g. `lib.rs:915` becomes `SELECT id,name,description,
status,pause_reason,paused_at,issue_prefix,issue_counter,
budget_monthly_cents,spend_month_utc,spent_sub_cents,
default_responsible_user_id,
require_board_approval_for_new_agents,created_at,updated_at,
interaction_resolver_governance FROM companies WHERE id = ?`.
- `companies`(16): id,name,description,status,pause_reason,paused_at,issue_prefix,issue_counter,budget_monthly_cents,spend_month_utc,spent_sub_cents,default_responsible_user_id,require_board_approval_for_new_agents,created_at,updated_at,interaction_resolver_governance | sites 915,924
- `issues`(50): id,company_id,project_id,goal_id,parent_id,visibility,scope,title,description,status,work_mode,priority,assignee_agent_id,assignee_user_id,checkout_run_id,execution_run_id,execution_locked_at,claim_epoch,claim_token_hash,claim_holder_agent_id,claim_holder_user_id,claim_leased_at,claim_lease_expires_at,claim_attempt_count,issue_number,identifier,origin_kind,origin_id,origin_run_id,origin_issue_id,billing_code,origin_fingerprint,responsible_user_id,created_by_agent_id,created_by_user_id,project_workspace_id,started_at,completed_at,cancelled_at,hidden_at,created_at,updated_at,execution_workspace_id,execution_policy,source_trust,conversation_agent_id,conversation_user_id,conversation_state,conversation_session_generation,conversation_boundary_comment_id | sites 2564,2577,2592
- `projects`(16): id,company_id,goal_id,name,description,visibility,status,lead_agent_id,target_date,color,icon,env,archived_at,created_at,updated_at,execution_workspace_policy | sites 2311,2321
- `company_secrets`(24): id,company_id,name,scope,ciphertext,version,created_by_user_id,created_at,updated_at,key,provider,status,managed_mode,external_ref,provider_config_id,description,owner_user_id,user_secret_definition_id,owner_agent_id,owner_project_id,owner_plugin_id,last_resolved_at,last_rotated_at,deleted_at | sites 7392,7409,7428,7471,7663,8492,8515
- `user`(9): id,name,email,email_verified,image,created_at,updated_at,password_hash,is_instance_admin | sites 6151,6160,7221 (`FROM "user"` quoted form preserved)
- `board_api_keys`(11): id,user_id,company_id,name,key_hash,scopes,last_used_at,revoked_at,expires_at,created_at,locked_profile | sites 7281,7295,7318
- `heartbeat_runs`(35): id,company_id,agent_id,scope_kind,issue_id,invocation_source,trigger_detail,status,responsible_user_id,started_at,finished_at,error,wakeup_request_id,exit_code,signal,cost_accounted_at,usage_json,result_json,session_id_before,session_id_after,stdout_excerpt,stderr_excerpt,error_code,external_run_id,retry_of_run_id,scheduled_retry_at,scheduled_retry_attempt,scheduled_retry_reason,context_snapshot,cost_accounting_pending,next_event_seq,created_at,updated_at,run_token_hash,run_token_expires_at | sites 3680,3690
- `company_skills`(16): id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id | sites 10958,11018,11074,11084,19346,19517,20008,20086
- `document_annotation_threads`(23): id,company_id,issue_id,case_id,document_id,base_revision_id,base_revision_number,anchor_selector_json,quote,position_json,prefix,suffix,anchor_state,anchor_confidence,anchor_reason,status,created_by_agent_id,created_by_user_id,created_by_run_id,resolved_by_actor_id,resolved_at,created_at,updated_at | sites 20507,20536,20596,20630,20655
- `document_annotation_comments`(15): id,company_id,thread_id,issue_id,case_id,document_id,body,author_type,author_agent_id,author_user_id,created_by_run_id,issue_comment_id,source_trust,created_at,updated_at | sites 20368,20784

Pin 3 — sweep exact lists (remaining 44 tables, 127 sites;
same derivation as pin 2 — rerun that generation at
impl time and diff against this pin before editing; any
mismatch = BLOCKED, never improvise a list). Same
replacement rule as pin 2 per site.
- `agents`(26): id,company_id,name,role,title,icon,status,lifecycle_state,reports_to,capabilities,adapter_type,adapter_config,runtime_config,default_environment_id,budget_monthly_cents,spend_month_utc,spent_sub_cents,pause_reason,paused_at,error_reason,permissions,last_heartbeat_at,metadata,created_by_user_id,created_at,updated_at | sites 2182,2191
- `approvals`(12): id,company_id,type,requested_by_agent_id,requested_by_user_id,status,payload,decision_note,decided_by_user_id,decided_at,created_at,updated_at | sites 3117,3142
- `budget_policies`(17): id,company_id,scope_type,scope_id,metric,window_kind,amount_cents,warn_percent,hard_stop_enabled,unpriced_usage_policy,notify_enabled,is_active,enforcement_version,created_by_user_id,updated_by_user_id,created_at,updated_at | sites 4912,4934
- `case_events`(11): id,company_id,case_id,kind,actor_type,actor_user_id,actor_agent_id,run_id,payload_json,created_at,updated_at | sites 16888,16898
- `case_issue_links`(8): id,company_id,case_id,issue_id,role,created_by_run_id,created_at,updated_at | site 16972 (db twin of the deferred server site, section 6)
- `cases`(17): id,company_id,project_id,case_number,identifier,case_type,key,title,summary,status,fields_json,parent_case_id,created_by_agent_id,created_by_user_id,completed_at,created_at,updated_at | sites 16214,16276,16506,16561,16571
- `chat_conversations`(14): id,company_id,endpoint_id,issue_id,external_conversation_id,external_thread_id,session_generation,external_label,provider_url,is_direct_message,state,last_activity_at,created_at,updated_at | sites 21968,21986,22026,22040
- `chat_deliveries`(16): id,company_id,endpoint_id,conversation_id,provider_event_id,deduplication_key,event_kind,normalized_event,state,attempts,redacted_error,next_attempt_at,received_at,processed_at,created_at,updated_at | sites 22094,22113
- `chat_endpoints`(36): id,company_id,connection_id,provider,public_id,name,assigned_agent_id,sponsor_user_id,status,deployment_mode,publication_mode,external_execution_policy,provider_account_id,bot_external_id,bot_username,bot_display_name,installation_id,signing_secret_id,webhook_secret_id,allow_direct_messages,require_at_mention,allow_group_chats,allow_unlinked_people,concurrency_policy,communication_instructions,execution_defaults,capabilities,setup_step,webhook_verified_at,health_message,last_error,last_event_at,last_publication_at,activated_at,created_at,updated_at | sites 21791,21800,21813
- `cli_auth_challenges`(19): id,secret_hash,command,client_name,requested_access,challenge_kind,requested_agent_name,requested_agent_role,requested_company_id,pending_key_hash,pending_key_name,approved_by_user_id,board_api_key_id,approved_agent_id,approved_at,cancelled_at,expires_at,created_at,updated_at | sites 9833,9850,9896,9959
- `company_secret_bindings`(13): id,company_id,secret_id,target_type,target_id,config_path,version_selector,required,label,projection_class,projection_allowlist_key,created_at,updated_at | sites 17793,17812,17925,17957
- `company_secret_proposals`(33): id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at | sites 18025,18180,18219,18233,18246,18259,18586,18749
- `company_secret_provider_configs`(16): id,company_id,provider,display_name,status,is_default,config,health_status,health_checked_at,health_message,health_details,disabled_at,created_by_agent_id,created_by_user_id,created_at,updated_at | sites 7873,7885,7982,8054,8097
- `company_secret_versions`(13): id,secret_id,version,material,value_sha256,provider_version_ref,status,fingerprint_sha256,rotation_job_id,created_by_agent_id,created_by_user_id,created_at,revoked_at | site 7505
- `company_skill_comments`(10): id,company_id,company_skill_id,parent_comment_id,author_agent_id,author_user_id,body,deleted_at,created_at,updated_at | sites 19140,19208,19222,19272
- `company_skill_policies`(7): company_id,schema_version,revision,default_effect,rules_json,created_at,updated_at | site 20198
- `company_skill_versions`(12): id,company_id,company_skill_id,revision_number,label,release_id,release_name,released_at,file_inventory_json,author_agent_id,author_user_id,created_at | sites 19286,19304
- `decision_bundles`(8): id,company_id,title,summary,origin_agent_id,origin_issue_id,origin_run_id,created_at | site 14594
- `decision_effect_executions`(10): id,decision_id,effect_index,effect_type,target_issue_id,status,result_json,error,activity_log_id,executed_at | sites 15000,15034,15118,15993
- `decisions`(25): id,company_id,bundle_id,origin_agent_id,origin_issue_id,origin_run_id,rule_key,title,body,options_json,inputs_json,status,execution_status,chosen_option_id,input_values_json,decided_by_user_id,decided_at,expires_at,idempotency_key,signed_spec,target_snapshots_json,continuation_policy,metadata_json,created_at,updated_at | sites 14696,14710
- `document_revisions`(12): id,company_id,document_id,revision_number,title,format,body,change_summary,created_by_agent_id,created_by_user_id,created_by_run_id,created_at | sites 17276,17367,17434,17537
- `environments`(10): id,name,description,driver,status,config_json,env_vars_json,metadata_json,created_at,updated_at | sites 11472,11488,11540,11613
- `execution_workspaces`(24): id,company_id,project_id,project_workspace_id,source_issue_id,mode,strategy_type,name,status,cwd,repo_url,base_ref,branch_name,provider_type,provider_ref,derived_from_execution_workspace_id,last_used_at,opened_at,closed_at,cleanup_eligible_at,cleanup_reason,metadata_json,created_at,updated_at | sites 11106,11128
- `finance_events`(29): id,company_id,agent_id,issue_id,project_id,goal_id,heartbeat_run_id,cost_event_id,idempotency_key,receipt_hash,billing_code,description,event_kind,direction,biller,provider,execution_adapter_type,pricing_tier,region,model,quantity,unit,amount_sub_cents,currency,estimated,external_invoice_id,metadata_json,occurred_at,created_at | sites 13106,13346,13540
- `goals`(10): id,company_id,title,description,level,status,parent_id,owner_agent_id,created_at,updated_at | sites 2260,2268,3075
- `invites`(12): id,company_id,invite_type,token_hash,allowed_join_types,defaults_payload,expires_at,invited_by_user_id,revoked_at,accepted_at,created_at,updated_at | sites 6536,6547,6579
- `issue_inbox_archives`(10): id,company_id,issue_id,user_id,archived_by_actor_type,archived_by_agent_id,archived_by_run_id,archived_at,created_at,updated_at | sites 8779,8818
- `issue_read_states`(7): id,company_id,issue_id,user_id,last_read_at,created_at,updated_at | sites 8649,8685
- `issue_thread_interactions`(30): id,company_id,issue_id,kind,status,continuation_policy,requested_resolver_policy,effective_resolver_policy,resolver_policy_provenance,effective_resolver_policy_source,idempotency_key,origin_comment_ids,source_comment_id,source_run_id,title,summary,created_by_agent_id,addressee_agent_id,addressee_user_id,created_by_user_id,resolved_by_agent_id,resolved_by_run_id,resolved_by_user_id,payload,result,resolved_at,dismissed_at,dismissed_by_user_id,created_at,updated_at | sites 9540,9765,11197,11282
- `join_requests`(22): id,invite_id,company_id,request_type,status,request_ip,requesting_user_id,request_email_snapshot,agent_name,adapter_type,capabilities,agent_defaults_payload,claim_secret_hash,claim_secret_expires_at,claim_secret_consumed_at,created_agent_id,approved_by_user_id,approved_at,rejected_by_user_id,rejected_at,created_at,updated_at | sites 6699,6718
- `labels`(6): id,company_id,name,color,created_at,updated_at | sites 17590,17623,17631
- `plugin_entities`(12): id,plugin_id,company_id,entity_type,scope_kind,scope_id,external_id,title,status,data_json,created_at,updated_at | sites 12054,12108,12134
- `plugin_lifecycle_inbox`(7): id,plugin_id,company_id,kind,payload_json,acked_at,created_at | site 12201
- `principal_permission_grants`(9): id,company_id,principal_type,principal_id,permission_key,scope,granted_by_user_id,created_at,updated_at | site 6998
- `responsibilities`(27): id,company_id,owner_user_id,area_id,title,description,standard,metric_kind,metric_name,metric_unit,metric_target,metric_low,metric_high,metric_current,metric_direction,metric_updated_at,run_by_agent_id,status,source,evidence,health_override,health_note,sort_order,proposed_by_agent_id,confirmed_at,created_at,updated_at | sites 14026,14039,14186,14344
- `responsibility_areas`(11): id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at | sites 13749,13768,13789,13861,13874,13924,13938,13955
- `responsibility_links`(8): id,company_id,responsibility_id,project_id,issue_id,routine_id,skill_id,created_at | sites 14367,14438,14514,14527
- `routine_runs`(18): id,company_id,routine_id,trigger_id,source,status,triggered_at,responsible_user_id,idempotency_key,trigger_payload,linked_issue_id,failure_reason,routine_revision_id,dispatch_fingerprint,coalesced_into_run_id,completed_at,created_at,updated_at | site 19015
- `routine_triggers`(25): id,company_id,routine_id,kind,label,enabled,archived,cron_expression,timezone,next_run_at,last_fired_at,public_id,signing_mode,last_result,setup_pending,secret_id,replay_window_sec,last_rotated_at,last_webhook_delivery,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,created_at,updated_at | sites 4650,4726
- `routines`(28): id,company_id,project_id,goal_id,parent_issue_id,title,description,assignee_agent_id,priority,status,concurrency_policy,catch_up_policy,activity_gate_policy,activity_gate_scope,origin_kind,origin_id,variables,env,latest_revision_number,created_by_agent_id,created_by_user_id,responsible_user_id,updated_by_agent_id,updated_by_user_id,last_triggered_at,last_enqueued_at,created_at,updated_at | site 4564
- `secret_access_events`(22): id,company_id,secret_id,user_secret_definition_id,secret_scope,version,provider,responsible_user_id,credential_owner_user_id,credential_subject_type,credential_subject_id,actor_type,actor_id,consumer_type,consumer_id,config_path,issue_id,heartbeat_run_id,plugin_id,outcome,error_code,created_at | sites 17876,17900
- `user_secret_definitions`(18): id,company_id,key,name,description,status,provider,managed_mode,provider_config_id,provider_metadata,usage_guidance,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,deleted_at,created_at,updated_at | sites 8249,8272,8292,8425,8470
- `user_workspace_preferences`(7): id,user_id,coordinator_workspace_enabled,classic_workspace_enabled,time_zone,created_at,updated_at | sites 11844,11863,11910
- `workspace_runtime_services`(31): id,company_id,project_id,project_workspace_id,execution_workspace_id,issue_id,scope_type,scope_id,service_name,status,lifecycle,reuse_key,command,cwd,port,url,provider,provider_ref,owner_agent_id,started_by_run_id,last_used_at,started_at,stopped_at,stop_policy_json,exposure_json,exposure_handle,backend_url,health_status,config_index,created_at,updated_at | site 11173

Pin 4 — why full-schema lists; rejected alternatives
(prior result 1, carried): lists are FULL final-schema,
not mapper-minimal — every consumer reads by name, lists
are supersets of all mapper + inline-reader needs (e.g.
`company_skills` tx sites read `markdown`/
`current_version_id` inline), count/names stay fixed under
any future `ADD COLUMN` auto-reprepare, and the same lists
are correct on Postgres (same `MIGRATIONS` DDL serves both
engines, `lib.rs:462-513` — opened). REJECTED:
clear-statement-cache after migrate (races other
connections/processes on the same file; no AnyPool-wide
invalidation; window remains); `statement_cache_capacity(0)`
(SqlitePool-only option, absent from the AnyPool options
at `lib.rs:446-460` — opened); mapper-minimal lists
(inline secondary readers make omissions likely; failure
is loud but avoidable).

Pin 5 — verification protocol (binding; L-DB executes,
coordinator re-runs the harness + step 2 at close-out;
all cargo with `CARGO_HOME=/tmp/pl-cargo-home`):
1. **Deterministic regression harness (strong gate, NEW
   test in `phase19_store.rs`):** temp-file DB the test
   itself creates (uuid path pattern,
   `phase8_store.rs:930-935` — opened) brought to schema
   0043 only (apply migration files `0001..0043` +
   ledger rows, or equivalent harness) → pool A runs
   `get_company`/`list_companies` + the issues read path
   (pre-fix: caches SELECT* pre-0044) → `Store::connect`
   on the same file applies only 0044 → pool A re-runs
   the same reads and they MUST succeed. Optional second
   shape for `company_secrets` (stop at 0035, apply 0036)
   if the harness allows. Pre-fix panic evidence rests on
   the prior-result-1 mechanism (section 1); the lane
   never stashes/reverts to demonstrate it (standing
   no-stash rule) — post-fix green + mechanism is the pin.
2. **Flaky-test repeat protocol (triage evidence, counts
   recorded verbatim):** 50 isolated runs of
   `cargo test -p paperclip-db --test phase8_store plugin_config_concurrent_first_writes_both_succeed -- --exact`
   (report pass/fail count; expect 50/50 post-fix; a
   pre-fix 50/50 would prove nothing — item 1 is the real
   gate); then 3× the full `phase8_store` binary.
3. **Nearest suites:** `cargo test -p paperclip-db --test
   phase8_store --test store --test phase18_store --test
   store_swap --test auth_secrets_store` (altered-table
   mappers + flaky binary), then full `-p paperclip-db`,
   then the workspace gate (section 8).

Pin 6 — grep gates: full scope (pinned): `grep -rn
'SELECT \*' crates/paperclip-db/src` = **0 hits**;
`crates/paperclip-server/src` retains exactly the 1
deferred hit `routes_cases.rs:350` (section 6). Trimmed
scope (A19-1 amendment only): db grep = exactly the 127
pin-3 sites remaining, server unchanged. Any other hit =
fail.

### 5.2 A2 — import issues wave (Lane G; L-DB first)

**Ship gate: satisfied for preview+apply on the pinned
bounded manifest reading.** Prior result 2 verdict
carried: upstream preview makes EVERY manifest issue an
unconditional `create` (no lookup, no collision check);
apply is sequential agents→projects→issues with
warn-and-continue resolution; Rust's single-tx apply is
the recorded stronger divergence (pin 5). Pins 1–3 are
Lane G (route), pin 4 is L-DB (store), pin 5 is shared
semantics, pin 6 is the loud-deferred set. Upstream
bodies behind each rule are attributed to prior result 2
in place; Lane G re-opens them at build time (section 10).

Pin 1 — manifest parsing (bounded direct-read, mirroring
the projects/goals precedent at
`routes_portability.rs:1493-1497,1582-1586` — opened):
read `manifest_value.issues[]` (absent/non-array → `[]`).
Per entry, trim strings: `slug = slug || slugify(title)`
(entry also carries upstream `path` — parsed-ignored,
pin 6); `title = title || slug`; both empty → preview
`errors.push("Issue title is required")` (mirror
`Goal title is required` at `:1615-1618` — opened).
Read: `projectSlug`, `projectWorkspaceKey`,
`assigneeAgentSlug`, `description` (manifest only — pin
6), `status`, `priority`, `billingCode`, `parentSlug`,
`blockedBy` (deduped strings), `labelNames` (deduped),
`labelIds`, `comments`, `documents`, `workProducts`,
`attachments`, `monitor`,
`executionWorkspaceSettings`,
`assigneeAdapterOverrides`,
`createdAt/updatedAt/startedAt/completedAt/cancelledAt`
(valid RFC3339 parse else null; invalid-with-warning per
upstream — prior result 2), `recurring || routine != null
|| legacyRecurrence != null` ⇒ recurring. NO `goalSlug`
field exists upstream (prior result 2; goal derives in
pin 4 step 3). `identifier` + `metadata`: parsed-ignored
silently (upstream parity: identifier never used for
allocation; metadata absent from the import row — prior
result 2).

Pin 2 — preview (Lane G, `validate_import` +
`post_import_preview`): move `"issues"` into the boolean
include arm (group at `routes_portability.rs:1210` —
opened; remove from the deferred arm `:1216-1221` —
opened; `skills` stays deferred there). Non-bool issues →
`errors[]` `include.issues must be a boolean` (mirror
`:1214` form — opened; today silently ignored, section 1).
Add `ImportValidation.issue_plans` (struct
`:1139-1150` — opened) and return it in place of the
hardcoded `[]` (`:1799` — opened). Plan shape EXACTLY
`{slug, action: "create", plannedTitle, reason}` (upstream
`company-portability.ts:365-370` — opened; NO
`existingIssueId` — upstream does no lookup, prior
result 2). Rules: unconditional `create` for EVERY entry
(collisionStrategy irrelevant for issues; `skip` never
emitted upstream); `reason = "Recurring task will be
imported as a routine."` iff recurring else `null`.
Recurring ALSO pushes `errors[]`:
`Issue "{slug}" routine import is deferred in the bounded
portability slice` — preview still returns plans+errors;
apply aborts 422 zero writes via `:2679-2685` (opened;
A19-7 default-abort). agent_safe policy errors (exact
upstream strings, prior result 2): non-null
`executionWorkspaceSettings` →
`Safe import does not allow task {slug}
executionWorkspaceSettings.`; non-null
`assigneeAdapterOverrides` → same pattern; routine
trigger `kind != "schedule"` → error (board_full vs
agent_safe identical issuePlans; agent_safe adds only
these errors — prior result 2). `nameOverrides` applied
to `plannedTitle` AFTER the loop (Rust projects/goals
precedent `:1560-1571`, `:1739-1750` — opened; recorded
divergence from the upstream dead-loop no-op — prior
result 2; A19-5). Include echo = requested flag (Rust
precedent; upstream length-gates — divergence, A19-9).
Issues are planned iff `include.issues == true`; each
entry planned once in manifest order (duplicates plan
twice and apply twice — upstream parity, `skip` path
does not exist to save them).

Pin 3 — apply route wiring (Lane G,
`routes_portability.rs` only): extend `prepare_import`
(`:1927-1942` — opened) with trailing
`(include_issues: bool, issue_plans: &[Value])` after
`(include_goals, goal_plans)`; add `issue_inputs:
Vec<Value>` to `PreparedImport` (`:1914-1921` — opened);
pass both at the `post_import_apply` callsite
(`:2710-2726` — opened) from
`validation.include["issues"]` + `validation.issue_plans`.
Build `issue_inputs` goals-style (`:2400-2405`
precedent — opened): join each plan back to its manifest
entry by slug; compute slug-level warnings PRE-TX with
known-sets (goals pattern `:2429-2464` known-set build,
`:2547-2572` warn forms — opened): imported ∪ existing
project slugs (manifest plan slugs + `slugify(plannedName)`
+ existing `slugify(project.name)`), imported ∪ existing
agent slugs (`selected` + `existing_slugs` already
threaded in), imported issue slugs (this batch only, for
parent/blocker). Issue input element (lane-internal JSON,
goals-style): `{slug, title (plannedTitle), action?
("create"|"skip"|"rename", alias collision_strategy —
in practice always "create" from pin 2; the enum is
accepted so store pre-validation is uniform),
existing_issue_id?, description?, status?, priority?,
billing_code?, project_manifest_slug?,
project_workspace_key?, assignee_agent_slug?,
parent_slug?, blocked_by_slugs?[], labels? (pin 6),
documents?/work_products?/attachments?/monitor?
carried only to warn (pin 6), timestamps
{created_at,updated_at,started_at,completed_at,
cancelled_at}?, comments?[{body, author_type?,
author_agent_slug?, author_user_id?, presentation?,
metadata?, created_at?}]}`. Route warnings (exact
strings, pin 5 table) are computed here; the store
silently nulls/skips unresolved refs (defense-in-depth,
goals doc precedent `lib.rs:1093-1095` — opened).
`post_import_apply`: pass `&prepared.issue_inputs` after
`&prepared.goal_inputs` (`:2739-2745` — opened); collect
`issues` results beside goals (`:2758-2762` pattern —
opened); emit `issues_out` beside `goals_out`
(`:2809-2818` pattern — opened) as
`{id, title, action}`; response gains `"issues":
issues_out` beside `"goals"` (`:2819-2825` — opened);
activity gains `issueCount` (beside `agentCount`/
`projectCount`, `:2779-2784` — opened). Missing-required
secret flow (`:2727-2736` — opened) unchanged.

Pin 4 — store extension (L-DB, `lib.rs` only): extend
the signature to `import_apply_atomic(company_id,
inputs, project_inputs, goal_inputs, issue_inputs,
secret_ciphertexts)` (issue_inputs AFTER goal_inputs;
update the `import_agents_atomic` delegate at
`lib.rs:1032` — grep-located this contract — with `&[]`
for both empty waves; update the doc block
`:1041-1050` — opened). Sections: agents → projects →
goals → **issues** → reportsTo pass (reportsTo unchanged
last). Pre-validate before the tx (mirror goals
`:1085-1087` doc — opened): slug/title nonempty, action
in enum → `InvalidData` whole-apply abort. Issues
section, in tx, per input in listed order:
1. **Project resolve:** imported-by-manifest-slug FIRST,
   then existing `slugify(project.name)` (goals doc
   `:1099-1101` — opened). **Workspace resolve:**
   imported projects-section key→id map only, else NULL
   (upstream imported-only — prior result 2; the map's
   internal name is an impl-time locate duty, section
   10). Unknown project/workspace → NULL silently in
   store (route warned, pin 5).
2. **Assignee resolve:** imported ∪ existing in-tx agent
   maps; agent `status` pending_approval/terminated →
   NULL (upstream — prior result 2); unknown → NULL
   silently in store.
3. **Goal derive** (`resolveIssueGoalId` — prior result
   2): `project_id` present → that project's `goal_id`
   (may itself be NULL — NULL wins, no default fallback);
   else earliest goal in company (post-goals-section
   in-tx read); none → NULL.
4. **Create** via `create_issue_in_tx(conn, company_id,
   pregen_id, &NewIssue{project_id, goal_id,
   parent_id: None, title, description,
   priority: parse ?? Medium, assignee_agent_id,
   assignee_user_id: None, blocked_by_issue_ids: []},
   Some(created_by), None)` (signature `:2348-2355` —
   opened; `source_trust: None` upstream parity — prior
   result 2). `NewIssue` NOT extended (51 constructors,
   section 1).
5. **Post-create UPDATE, same tx:** `status` (valid ??
   backlog; `in_progress` && assignee None → todo),
   `billing_code`, `created_at`/`updated_at`/
   `started_at` from manifest when present,
   `completed_at = manifest ?? (done ? now : keep)`,
   `cancelled_at = manifest ?? (cancelled ? now : keep)`
   (upstream — prior result 2; A19-4).
6. **Comments, in-tx INSERT** (substrate complete,
   `0001:243-244` — opened; NOT the pool-bound
   `create_comment_attributed` at `:2774-2822` — opened,
   which cannot carry presentation/metadata/created_at
   inside this tx): author agent resolved
   imported ∪ existing → `author_type=agent`; elif
   manifest `authorType == "user"` && created_by present
   → `user` + `author_user_id=created_by`; else
   `system` (upstream — prior result 2); `created_at`
   manifest ?? now; `presentation`/`metadata` verbatim
   JSON text (A19-8 — no Rust schema validator exists;
   upstream drops invalid shapes at parse — divergence).
7. **Parent second pass:** batch-slug map ONLY (this
   section's created ids); missing/self/cycle(walk
   accepted adjacency)→skip; `UPDATE parent_id`
   (upstream — prior result 2; parents already inserted,
   FK safe).
8. **BlockedBy second pass:** batch map ONLY; missing
   skip, self SILENT skip, cycle via accepted adjacency
   → skip; `INSERT issue_relations` (blocker→blocked,
   `blocks`, created_by) deduped (upstream — prior
   result 2). Blocked-by is NEVER passed at create
   (forward refs would fail same-company validation
   `:2397-2406` — opened).
Return gains `"issues": [{slug, id, title, action}]`
beside `goals` (doc `:1046-1050` pattern — opened).
Identifier: the in-tx counter CASE inside
`create_issue_in_tx` (`:2439-2451` — opened) allocates
contiguous self-correcting numbers = upstream
reserve-range outcome; manifest `identifier` ignored
(pin 1). ABORT cases ONLY: preview errors[] (pin 2
recurring/policy/title) → 422 zero writes; store
pre-validation `InvalidData`; `create_issue_in_tx`
Conflict (unreachable with resolved refs). Everything
else warn-and-continue (pin 5).

Pin 5 — reference rules, warnings, rollback (shared
semantics; strings EXACT, prior result 2): projectSlug
unknown → null SILENT (upstream parity; no warning);
workspaceKey unresolved → null + route warning
`Task {slug} references workspace key {key}, but that
workspace was not imported.`; assignee unknown → null
SILENT; assignee pending_approval/terminated → null +
`Task {slug} assignee {a} is {status}; imported work was
left unassigned.`; `in_progress` downgrade → todo +
`Task {slug} was downgraded to todo because its assignee
could not be imported as assignable work.`; parent
missing/not-imported → skip +
`Task {slug} parent {p} was skipped because that task was
not imported.`; parent self/cycle → skip +
`Task {slug} parent {p} was skipped because it would
create a parent cycle.`; blocker missing → skip +
`Task {slug} blocker {b} was skipped because that task
was not imported.`; blocker cycle → skip +
`Task {slug} blocker {b} was skipped because it would
create a blocking cycle.`; blocker self → SILENT skip;
comment author agent missing → system +
`Comment on task {slug} was imported as a system comment
because author agent {a} was not imported.`; status
invalid → backlog SILENT; priority invalid → medium
SILENT. ROLLBACK: single tx — any in-tx error rolls back
agents+projects+goals+issues together (stronger than
upstream sequential writes + secret cleanup — recorded
divergence, precedent `routes_portability.rs:5-8` —
opened, `lib.rs:1070-1074` — opened).

Pin 6 — stays deferred loud (issue still created unless
stated; warnings via `prepare_import`, prior result 2):
- labels (`labelNames` ∪ `labelIds` non-empty; NO
  issue-label join substrate — creating orphan label rows
  rejected): `Task "{slug}" labels ({comma-joined names
  or ids}) were not imported because issue labels are
  deferred in the bounded portability slice.`
- documents non-empty (no in-tx create op):
  `Task "{slug}" documents were not imported because
  issue documents are deferred in the bounded portability
  slice.`
- workProducts non-empty (no create op):
  `Task "{slug}" work products were not imported because
  issue work products are deferred in the bounded
  portability slice.`
- attachments non-empty (no storage write path in Rust
  import), per entry:
  `Task "{slug}" attachment {originalFilename ?? sha256}
  was skipped because attachment import is deferred in
  the bounded portability slice.`
- monitor non-null (no monitor columns):
  `Task "{slug}" monitor was not imported because issue
  monitors are deferred in the bounded portability
  slice.`
- recurring: preview errors[] ABORT (pin 2, A19-7) —
  the only sub-shape that blocks the whole import.
- Export issues: UNCHANGED loud 422 (section 1 sites —
  opened; both export routes share `parse_export_request`).
- Deferred WITH the whole package parser (silent
  divergence, same as projects/goals waves): TASK.md
  existence/body override (pin 1 reads manifest
  `description` only), embedded-asset URL rewrite, blob
  sha256 verification (A19-6).

Pin 7 — A2 test matrix (binding; route oneshot + memory
store per `routes_portability.rs:2842-2849` — opened;
store cases in `phase19_store.rs` phase18_store style):
(1) create: `include.issues=true`, 2 plain issues → 200,
`list_issues` shows backlog/medium + contiguous
identifiers. (2) skip-link: existing project/agent with
collision skip → issue links existing ids. (3)
rename-link: project/agent rename collisions → issue
resolves NEW ids via manifest slug; manifest order
child-before-parent + `blockedBy` forward refs → parent
+ relations correct. (4) edges: parent self, parent
cycle, blocker self, blocker cycle, missing parent/
blocker → exact pin-5 strings, issues created, edges
absent. (5) reapply: same bundle twice → count doubles,
second batch links only within itself. (6) rollback:
store-direct poison (`action="bogus"`, separately empty
title) with agent+project+goal inputs → Err + all tables
unchanged; route recurring bundle → 422
`{error, errors}` zero writes. (7) bad enums:
`status="bogus"`→backlog, `priority="bogus"`→medium,
`status="done"`→done+`completed_at` set,
`in_progress`+no assignee→todo+warn. (8) deferred loud:
labels/documents/workProducts/attachments/monitor
non-empty → pin-6 warnings, issue created, no rows;
comments imported (resolved agent author = agent type;
missing agent author = system + warn); agent_safe
`executionWorkspaceSettings` non-null → preview errors[]
exact + apply 422; manifest `identifier` colliding with
pre-seeded value → imported gets next counter value (no
collision error). (9) goal derivation: project with
goal → issue goal = project goal; projectless → earliest
goal; project without goal → NULL. (10) timestamps:
preserved `createdAt`/`startedAt` round-trip; invalid
timestamp → ignored + warning, stamp = import time.
(11) preview shape: `include.issues` non-bool →
errors[] boolean string; plans exact shape/order;
recurring reason string. (12) no-op: bundle without
`issues` key / `include.issues=false` → `issuePlans: []`,
byte-identical prior response (wave-2/goals tests green
unchanged).

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane
that cannot honour the envelope reports BLOCKED, never
invents a success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions assign both-halves combined deny reasons (upstream `decisions.ts:476-478`) | executor-first `userReason`-only deny stands (unchanged) | combined-deny alignment in executor (X16-9 carried loud) |
| Skills DELETE tx-serialization window (W15-1) | deferred-tx residual stands; guard verdicts in-tx, loud 422, never fake success | tx-serialization substrate (W15-1 carry) |
| Skills lease-window protected parity (W15-4) | bounded fail-closed approximation stands; lease parity **deferred** — needs lease substrate/migration | run-pin/lease substrate slice (W15-4 carry) |
| Lenient cancel unreachable (W15-5) | carried loud unchanged | executor alignment (W15-5 carry) |
| Secrets proposals pg advisory quota lock (upstream `createWithinQuota`) | **DIVERGENCE (loud, Y17-7)**: count-then-insert stands; SQLite serialized writes mitigate | quota-lock substrate (Y17-7 carry) |
| Webhook none mode (D1) | **DEFERRED**: none mode not shipped; existing loud behavior unchanged (`BACKLOG.md:39`) | webhook none-mode slice (D1 carry) |
| Secrets `secrets:propose` decide gate (upstream `secrets.ts:151-158`) | **DIVERGENCE D1 (loud)**: omitted, no decide faked (Phase-17/18 posture stands) | access/decide substrate (D1 carry) |
| Issues resolve-from-comment (`POST .../interactions/{id}/resolve-from-comment`) | **ABSENT loud 404**: unregistered, no catalog row; `routes_mcp4.rs` untouched (Phase-18 posture stands) | Blockers A–D closed: conversation writers + review-policy producer/restriction + run-write revocation + atomic claim tx (Phase-18 contract section 5.1 pin 6) |
| Server SELECT* (`routes_cases.rs:350`, `case_issue_links`) | **DEFERRED loud** (A1 db-only pin): SELECT* stands; table never ALTERed, by-name reader (`:360-367` — opened); counted by the section 5.1 pin 6 gate as the ONE expected server hit | any server lane touching `routes_cases.rs`, or a future hardening wave (A19-2) |
| A1 sweep remainder (127 sites) — ONLY if A19-1 trims | SELECT* stands at exactly the pin-3 sites; grep gate degrades per section 5.1 pin 6 by amendment | hardening completion wave (A19-1) |
| Portability import issues — labels / documents / workProducts / attachments / monitor | **DEFERRED loud warnings** (section 5.2 pin 6 exact strings); issues still created, zero rows for the deferred shape, never fake success | issue-label join substrate / document+work-product create ops / attachment storage / monitor columns (each its own slice) |
| Portability import issues — recurring (`routine`/`legacyRecurrence`) | **ABORT loud**: preview errors[] → apply 422 zero writes (section 5.2 pin 2; A19-7 default) | routines import wave (routine+trigger creation in-tx) |
| Portability export issues (`include.issues=true`, top-level issues/projectIssues selections) | **DEFER loud 422** `include.issues export is deferred in the bounded portability slice` (unchanged, section 1 sites — opened); `false` accepted | export issues wave |
| Portability whole-package manifest parsing (TASK.md existence/body, embedded-asset rewrite, blob sha verification; all waves) | **DEFERRED**: bounded direct-read stands (section 1); silent divergence recorded (A19-6) | package-parser wave (upstream `buildManifestFromPackageFiles` port) |
| Comment `presentation`/`metadata` schema validation parity (upstream drops invalid shapes at parse) | **DIVERGENCE (loud, A19-8)**: JSON verbatim in-tx; invalid shapes stored as sent | comment-shape validator slice |
| Postgres live proof `0006`–`0044` | deferred loud (range unchanged — no new migration) | owned instance only |

Not in this phase and not re-decided here: secrets
declarations mediation, skills import wave + export
projects/goals, chat management remainder, access Tier
C/OAuth-AS, issues deferred families beyond substrate
(queued-comments, recovery, watchdog, work-products,
attachments, feedback, access-grants, tree-control,
compact, search), teams projects wave, plugin registry —
all stay as registered in `BACKLOG.md:39` and the Phase-11
inventory addenda through section 15.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers
below VERBATIM to
`docs/plans/2026-12-09-phase11-inventory.md` at close-out
(this lane edits ONLY this contract file; the append must
be mechanical). The inventory currently ends at section
15, the Phase-18 addendum (`phase11-inventory.md:2273`
heading — grep-located this contract; tail rows opened).
This block becomes section 16. Reclassification applies
per landed slice on verification, never on merge alone.
Lanes never edit this block.

<!-- BEGIN Phase 19 addendum (verbatim) -->
### 16. Phase 19 addendum (2026-12-09-phase19-contract)

| Slice id | Routes | Phase-19 classification |
|---|---|---|
| db-store hardening — SELECT* explicit lists (A1) | 0 new (db-internal; no route change) | PRESENT (164 SELECT* sites in paperclip-db replaced with pinned full final-schema lists — 37 MUST-FIX on ALTERed/rebuilt tables incl. companies/issues/secrets/skills/annotations + 127-site sweep; by-name readers unchanged, rest of each query byte-identical; deterministic 0043→0044 upgrade harness + 50× flaky-repeat protocol green; server routes_cases.rs:350 SELECT* ABSENT-FEASIBLE deferred loud (db-only pin)) |
| company portability — import issues wave (A2) | 0 new (existing imports/preview + imports/apply widened) | PRESENT DIVERGENT-BOUNDED (bounded direct-read manifest.issues[]; include.issues legalized import / deferred loud 422 export unchanged; preview issuePlans unconditional create (slug/plannedTitle/reason, nameOverrides after loop) + agent_safe policy errors; single-tx apply agents→projects→goals→issues→reportsTo (project/workspace/assignee resolution imported-first, goal derivation project-goal??earliest, create_issue_in_tx + post-create status/billing/timestamp UPDATE, in-tx comments with author derivation + presentation/metadata verbatim, parent + blockedBy batch second passes, manifest identifier ignored); recurring ABORT loud 422; labels/documents/workProducts/attachments/monitor deferred loud warnings; TASK.md package parser deferred) |

<!-- END Phase 19 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 19)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1096 tests enumerated, 0
   failed** (`HANDOFF.md:7-9` — opened; `--list` count
   reported alongside). Final = 1096 + new tests − 0 flipped
   assertions (section 8.1 flips are mechanical argument
   insertions only, never expectation changes, never
   coverage deletions). Zero failures. The phase8 flaky
   test additionally passes per the section 5.1 pin 5
   protocol counts (50 isolated + 3× binary), recorded
   verbatim by L-DB and re-run (harness + 3×) by the
   coordinator.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies
   fmt at close-out if needed).
4. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions);
   `cargo audit` no new vulnerabilities.
5. Smokes IF PRESENT (coordinator runs; lanes must not
   break APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py`
   if present at close-out (`HANDOFF.md:16-17` region —
   opened). Smoke edits are coordinator-owned, never
   lane-owned.
6. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound;
   `HANDOFF.md:3` seam — opened).
7. Migrations: fresh in-memory migrate applies
   `0001`–`0044` in order on SQLite; **zero new migration
   files**; both fresh pins unchanged through-0044
   (section 8.1); no existing DB touched; no
   `DATABASE_URL` used anywhere.
8. A1 census gate: section 5.1 pin 6 grep results exact
   (db 0 hits full-scope; server exactly
   `routes_cases.rs:350`); deterministic harness green.
9. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only;
   `routes_portability.rs` Lane G only;
   `crates/paperclip-domain/src/lib.rs`, `routes_cases.rs`,
   `routes_mcp4.rs`, `error.rs` untouched; server
   `lib.rs`/`main.rs` INT only (expected zero edits);
   upstream tree untouched; each lane's diff confined to
   its section-4 files (plus its NEW/shared test files and
   section 8.1 flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

- **Migration pins: NONE.** No migration ships; both fresh
  pins stay through-0044 (`store.rs:964-989` — opened;
  `phase13_store.rs:271` twin). Neither file changes.
- **A1: ZERO expectation flips.** Replacements are
  result-identical by-name reads (section 1). If impl-time
  search finds any test asserting raw SQL text at a swept
  site, the lane stops and reports BLOCKED for amendment
  — it never flips unlisted. (Expected surface: none.)
- **`import_apply_atomic` mechanical argument flips
  (L-DB):** delegate (`lib.rs:1032` — grep-located this
  contract) gains `&[]` for `issue_inputs`; test callsites
  gain one `&[]` argument each, assertions unchanged
  (empty issues = prior behavior):
  `phase12_store.rs:1223,1278,1288,1304` and
  `phase18_store.rs:695,759,828,847,876` (all
  grep-located this contract — impl re-derives at build
  time, section 10). The route callsite
  (`routes_portability.rs:2739-2745` — opened) is a Lane G
  owner update, not a test flip. `import_agents_atomic`
  callers (`phase11_store.rs`, `phase12_store.rs:1329`
  delegate-shape case — grep-located) gain NOTHING
  (signature preserved; delegate absorbs the extension).
- **`include.issues` deferred flip (Lane G):** NO existing
  assertion flips — grep this contract over
  `crates/**/*.rs`: the import-deferred message exists
  only at its emitter (`routes_portability.rs:1219`), the
  export-deferred literal only at `:787`, and
  `issuePlans` only at `:1799` (opened). Behavior flips
  under NEW tests (section 5.2 pin 7 (11)(12)): import
  preview errors[] deferred → legal bool planning with
  real plans; non-bool silently-ignored → errors[]
  boolean message. Export side byte-unchanged (422 stands,
  pin 6 tests (12) covers `false`→200). If impl-time
  search finds any existing assertion on either message,
  the lane stops and reports BLOCKED for amendment — it
  never flips unlisted.
- **No-flip pins:** `NewIssue` struct + all 51 literal
  sites untouched (no new fields — section 5.2 pin 4
  step 4/5 deliberately routes around the struct);
  `create_comment_attributed` signature/callers untouched
  (A2 comments INSERT in-tx directly, pin 4 step 6);
  `*_from` mappers untouched (A1 lists are supersets);
  wave-2 + goals portability tests green unchanged
  (old-bundle no-op, pin 7 (12)); `phase8_store.rs`
  flaky test itself untouched (protocol re-runs it,
  pin 5 item 2 never edits it).
- Everything else stays green byte-identical. NEW tests
  required: A1 harness + A2 store cases
  (`phase19_store.rs`, L-DB), A2 route cases (inline in
  `routes_portability.rs`, Lane G) per section 5.2 pin 7.

## 9. Open decisions (loud; lanes never resolve)

- A19-1 — A1 scope trim (section 5.1 pin 1): pinned FULL
  164-site sweep with the 37-site MUST-FIX subset as merge
  floor. Coordinator may trim to the floor before L-DB
  starts; trimming re-registers the 127 pin-3 sites loud
  (section 6) and degrades the grep gate (pin 6) by
  amendment. Default (no ruling): full sweep lands.
- A19-2 — Server SELECT* exclusion (section 5.1 pin 1):
  `routes_cases.rs:350` stays SELECT* under the db-only
  pin (task directive; table never ALTERed, reader
  by-name — opened). Coordinator records acceptance of
  the one known remaining server site, or amends A1 to
  include the one-line server fix under Lane G/INT
  ownership BEFORE L-DB starts. Default: excluded,
  deferred loud (section 6).
- A19-3 — Comments included (section 5.2 pin 4 step 6;
  prior-result-2 trim point (a)): pinned INCLUDED
  (substrate complete — `0001:243-244` opened, author
  derivation precedent `lib.rs:2786-2792` opened).
  Coordinator may trim to the pin-6 deferred template
  (`Task "{slug}" comments were not imported because
  issue comments are deferred in the bounded portability
  slice.`, issue still created) before L-DB starts.
  Default: included.
- A19-4 — Preserved timestamps (pin 4 step 5; trim point
  (b)): pinned INCLUDED via post-create UPDATE.
  Coordinator may trim (imports stamp now) before L-DB
  starts. Default: included. (`NewIssue` extension is
  rejected in all variants — 51 constructors.)
- A19-5 — `nameOverrides` on `plannedTitle` (pin 2; trim
  point (c)): pinned APPLIED after the loop (Rust
  precedent opened; recorded divergence from the
  upstream dead-loop no-op — prior result 2). Coordinator
  records acceptance before Lane G starts pin 2.
  Default: applied.
- A19-6 — TASK.md / package-parser deferral (pins 1, 6;
  trim point (d)): pinned DEFERRED with the whole
  package parser (projects/goals precedent; bounded
  direct-read stands for every wave). Coordinator records
  acceptance before Lane G starts pin 1. Default:
  deferred.
- A19-7 — Recurring handling (pin 2; prior-result-2
  unresolved): pinned ABORT whole import via preview
  errors[] (standing loud-deferred order; consistent
  with the skills pin). Alternative is upstream-style
  warn-and-skip per issue. Coordinator rules before
  Lane G starts pin 2. Default: abort.
- A19-8 — Comment presentation/metadata verbatim (pin 4
  step 6; prior-result-2 unresolved): pinned verbatim
  JSON text, no Rust schema validator (upstream drops
  invalid shapes). Coordinator records acceptance before
  L-DB lands the issues section. Default: verbatim.
- A19-9 — Include echo (pin 2): pinned echo = requested
  flag (Rust precedent) over upstream length-gating
  (prior result 2). Coordinator records acceptance
  before Lane G starts pin 2. Default: requested flag.

Coordinator rulings already recorded and NOT reopened
here: **X16-9 CARRIED loud** — assign both-fail reports
`userReason` only. **W15-1, W15-4, W15-5 CARRIED loud.**
**Y17-7 CARRIED loud** — quota count-then-insert. **D1
CARRIED loud** in both senses (webhook none mode deferred;
secrets decide omission divergence) — section 6.
**Resolve-from-comment Blockers A–D CARRIED loud** —
section 6.

## 10. Research-lane gaps carried (not hidden)

Both verify results were read in full (every handoff part)
and are cited per slice above. Items the verify lanes left
open — NOT hidden, NOT waived — are binding impl-time
checks for the implementing lane:

- A1 (prior result 1 unresolved, carried): (a) exact
  Phase-18 dev-run interleaving NOT reconstructible from
  HEAD (section 1) — the pin-5 harness proves the class
  deterministically instead; no lane may claim the flaky
  test's history as root-cause evidence. (b) Reporter's
  NotFound-surfacing paraphrase inconsistent with
  `lib.rs:915-919` (opened) — impl relies on the opened
  code path only. (c) sqlx 0.9.1 statement-cache internals
  (row.rs/statement/virtual.rs/connection cache) are
  prior-result-1 evidence, not re-opened here — L-DB
  re-verifies against the vendored sqlx sources at build
  time before citing the mechanism in code comments.
  (d) Postgres compatibility argued from shared DDL only
  (no live PG run — section 6 deferred stands).
- A2 (prior result 2 unresolved, carried): (a)
  presentation/metadata validation parity → A19-8.
  (b) TASK.md body/existence deferred → A19-6 (a real
  upstream-exported bundle needs the package-parser wave
  end-to-end — out of scope here, recorded loud in
  section 6). (c) Recurring abort-vs-skip → A19-7.
  (d) Workspace key→id map internal name inside the
  store projects section not opened (cited via doc
  `lib.rs:1059-1063` — opened, + goals section) — L-DB
  locates it when wiring pin 4 step 1; absence of any
  such map = BLOCKED, never invent a second resolution
  path silently. (e) Upstream service bodies (preview
  `:5225-5234`, apply `:5319+`, allocation
  `services/issues.ts:11262+`, label pre-resolution
  `:6045-6087` — all prior-result-2 evidence, only the
  two type spots re-opened here) — Lane G/L-DB re-open
  them at build time before relying on any unstated
  detail; the bounded-manifest divergences (pins 1–2)
  are recorded, never claimed as upstream parity.
- Impl-time duty (both slices): line numbers in this
  contract were re-opened at `checkpoint/0.1.20`
  (`015ba97`). L-DB lands first and shifts `lib.rs` lines
  below its insertion points (A1 replacements are
  line-stable single-token swaps; the A2 issues section
  inserts inside `import_apply_atomic`); Lane G
  re-derives exact lines at build time from the symbols
  named here — the pins rest on the bodies, not on stale
  numbers. Items cited as grep-located in section 1/5
  (delegate `lib.rs:1032`, fresh-pin twin
  `phase13_store.rs:271`, `phase12_store.rs` callers,
  `phase18_store.rs` callers, `import_agents_atomic`
  callers) must be body-opened by the owning lane before
  editing near them.

No slice above claims evidence it does not cite.
Amendments to this contract (A19 resolutions, ledger
changes, flips) are coordinator-owned and recorded loud
before the affected lane starts.
