# Full handoff — parity lanes (P-series + W2-series)

Date: 2026-12-16. Session: waxen-mirfak. Written at the owner's request
("please full handoff"), followed immediately by a hygiene pass whose
outcome is appended at the end of this file.

## 1. Goal and repos

- `/home/michel/projects/paperclip-rs` — the Rust rewrite. This is the
  only repo this lane edits.
- `/home/michel/projects/paperclip` — the TypeScript original. Read-only
  reference. Never edit it in the parity lanes. Later, for the final
  scenario comparison only, install its node modules there and run it.
- Active session goal: "finish all rust migration tasks, use max
  workflows and max fan-out". Proceed automatically phase after phase;
  do not halt at a status report.

## 2. Committed base

- HEAD `c4bde36` "Program for the missing features, with the first
  small-model plan, 0.1.52". `VERSION` = `0.1.52`.
- Phases 8–44 and access release 0.1.46 are committed and done. The
  per-phase record is `BACKLOG.md` lines 27–74 and
  `docs/reviews/2026-12-09-phase8-review.md` …
  `2026-12-13-phase44-review.md`.
- Everything in §5 below is **uncommitted** in the shared working tree.
  This lane makes no commits or tags. The coordinator session owns
  landing commits, `VERSION` bumps, tags `checkpoint/<VERSION>` and
  pushes (solo `main`).

## 3. Owner rules in force (never override these from a plan)

1. Never run destructive commands, except the hygiene protocol's own
   removal of provably own, idle, regenerable output: classify first,
   one directory at a time, verify resolved path, mount, ownership and
   active use. Logs, evidence, source, worktrees and anything uncertain
   or shared are preserved. See `~/.claude/rules/HYGIENE.md` (read it
   by path before any cleanup).
2. Ports only via `troll` (`troll --llm-guide`). Port 3100 (server) and
   10000 (UI) are permanently claimed.
3. Never use a database this session did not own or create: in-memory
   SQLite and temp `PAPERCLIP_HOME`s only.
4. Always use Workflow with max fan-out (16 agents) for research-scale
   work. hexe only with subscription profiles (`ari-sol`,
   `ari-sol-deep`); never `oai-api` or any API-billed profile.
5. Cargo always with
   `CARGO_HOME=/tmp/pl-cargo-home CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0`,
   `-j 8`, targeted `-p` builds, root `target/` only. Never build on
   `/mnt/d` (D: is off-limits for builds and deletes; the one exception
   is removing this session's own finished, idle, clean session
   worktrees there via exact `git worktree remove`).
6. Smaller chunks per phase; DB lane first; cleanup after each phase;
   disk is the standing operational risk (see §11).
7. Every repository-changing task ends committed, tagged and pushed —
   that is the coordinator's close-out, not this lane's. This lane:
   no commit, no tag, no push, no `VERSION`, no documents, no new
   dependencies.

## 4. Method: small-model parity lanes

Read these two files, in this order, then only the files the plan names:

1. `docs/guides/small-model-lanes.md` (builder rules; house rules:
   `begin_write()` for writes, `?` binds only, `fmt_time(now())`,
   `new_id()`, camelCase JSON, missing value = explicit `null`,
   `ApiError` envelopes, migration = 3 edits).
2. The plan under `docs/plans/parity/<name>.md`.

Do the plan's steps in order; run each step's check; continue only when
it passes. Copy the pattern file the plan names. Plans govern over the
TypeScript original on every pinned divergence. If a plan does not
answer a question, stop and write `ESCALATE:` with the question, what
was tried, and the output. Do not guess.

Migration edits are exactly three: the `.sql` file under
`crates/paperclip-db/migrations/`, its tuple at the end of the list in
`crates/paperclip-db/src/lib.rs`, and the ordered list + length in
`crates/paperclip-db/tests/phase13_store.rs`. Never edit an older
migration.

**Forbidden-file rule (binding for this lane).** Among DB ledger
tests, edit `phase13_store.rs` only. Never edit `store.rs`,
`phase19_store.rs`, `phase27_store.rs`, `phase31_store.rs`,
`phase32_store.rs`, `phase36_store.rs`, `phase37_store.rs`,
`phase44_store.rs` — the coordinator's wave-0 owns those. If
`cargo test -p paperclip-db` fails there, stop and `ESCALATE:` with the
file names. Do not change their assertions. (Current state of that
escalation: §7.)

## 5. Uncommitted lane work in the tree right now

Migrations 0060–0069 (all untracked, all applied by the lane):

| Migration | File | Slice |
|---|---|---|
| 0060 | `0060_personal_views.sql` | P01 personal views / sidebar+inbox |
| 0061 | `0061_recent_tasks.sql` | P02 recent tasks |
| 0062 | `0062_resource_memberships.sql` | P03 joined-and-starred (+P04 org chart reads, no migration) |
| 0063 | `0063_folders.sql` | P07A/P07B folders |
| 0064 | `0064_routine_revisions.sql` | P11 routine notes (revisions base) |
| 0065 | `0065_routine_annotations.sql` | P11 routine annotations |
| 0066 | `0066_company_artifacts_and_feedback.sql` | P26 company artifacts + feedback |
| 0067 | `0067_issue_work_products.sql` | W2-05 work products |
| 0068 | `0068_external_objects.sql` | W2-11 external objects |
| 0069 | `0069_queued_comments.sql` | W2-12 queued comments |

`phase13_store.rs` asserts length 69, `versions[68]` =
`0069_queued_comments`. New source files (untracked):
`crates/paperclip-db/src/external_objects.rs`,
`crates/paperclip-db/src/queued_comments.rs`,
`crates/paperclip-server/src/services/external_object_refresh.rs`, and
route modules `routes_personal_views.rs`, `routes_recent_tasks.rs`,
`routes_resource_memberships.rs`, `routes_folders.rs`,
`routes_routine_annotations.rs`, `routes_company_artifacts_feedback.rs`,
`routes_company_overview.rs`, `routes_user_profiles.rs`,
`routes_org_chart.rs`, `routes_project_side_panels.rs`,
`routes_scheduler_heartbeats.rs`, `routes_issue_summaries.rs`,
`routes_company_search.rs`, `routes_inbox_mine.rs`,
`routes_chat_reads.rs`, `routes_work_products.rs`,
`routes_chat_bootstrap.rs`, `routes_external_objects.rs`,
`routes_queued_comments.rs`. Hooks were added to existing files:
`routes_issues.rs` (reference sync), `routes_mcp4.rs` (document-only
reference sync), `routes_core.rs` (verified-comment wake branch),
`services/heartbeat.rs` (claimed queued comments in prompt),
`routes_routines.rs`, `routes_skills.rs`,
`services/skill_github_http.rs`, `issue_references.rs` (helpers made
`pub(crate)`), `error.rs`, `services/mod.rs`, `lib.rs` (registrations +
catalog entries), `tree_control.rs` (widened `interaction_comment`,
queue verification helpers) and `config.rs` (see §8; W2-14 Step 1).

## 6. Completed slices and their verified results

Results below are from the lane's own checks in prior sessions (this
handoff session re-verified only the tree state and W2-14 Step 1;
see §8). "Green" = plan tests + named suites + `cargo fmt --all` +
clippy `-D warnings` on the touched targets.

- **P01–P04, P07A, P07B, P08, P09, P11, P14, P20, P26** — built and
  green per the P-series plans.
- **W2-01** issue summaries + count — 9/9.
- **W2-02** company search — 9/9, catalog entries added.
- **W2-03** inbox-mine — 8/8; full server lib suite 642/642.
- **W2-04** chats/receipts — 9/9; mcp4 27/27; catalog 12/12.
- **W2-05** work products — 8/8; mcp4 27/27; catalog 12/12;
  phase13 12/12. Ruling: 0067 carries indexes only (plan CHECKs were
  not retrofitted onto the 0066 table). Attachment success paths stay
  untestable until W2-07 binds the adapters.
- **W2-08** chat bootstrap — 9/9; issues 4/4; mcp4 27/27; catalog 12/12.
- **W2-11** external objects — 6/6; phase13 12/12 at 0068; mcp4 27/27.
- **W2-11b** external-object refresh — 8/8 refresh tests (14/14 module).
- **W2-12** queued comments — 6/6 plan tests; phase13 12/12 at 0069;
  store reference 2/2; `phase44_tree_control` 52/52; issues 4/4;
  mcp4 27/27; external 14/14; catalog 12/12.

## 7. Standing ESCALATE (coordinator wave-0 owns)

`cargo test -p paperclip-db` fails in the seven forbidden ledger files
because they still assert the latest migration is 59
(`0059_issue_tree_control`) while the lane is at 69. The files:
`store.rs`, `phase19_store.rs`, `phase27_store.rs`, `phase31_store.rs`,
`phase32_store.rs`, `phase36_store.rs`, `phase37_store.rs`,
`phase44_store.rs` (verified by grep on 2026-12-16: each still contains
exactly one `0059_issue_tree_control` assertion). This lane must not
edit them; it records the escalation and moves on with targeted suites.
Wave-0 must also land the commits/tags for P01–P26 and W2-01…W2-12,
and update those seven files 59→69.

**P33 is BLOCKED.** `docs/plans/parity/p33-recovery-overview.md` needs
an `issue_recovery_actions` table that exists in no migration, and
W2-42 (which would create it) is unbuilt with no plan file. Build P33
only after W2-42 lands. Do not invent the table inside P33.

## 8. In progress: W2-14 instance general settings

Plan: `docs/plans/parity/w2-14-instance-general-settings.md`
(187 lines; 2 routes, 0 migrations). Research workflow is complete
(TS routes/service/validators + Rust anchors; findings summarized in
§9). **Step 1 is done and checked** (2026-12-16:
`cargo check -j 8 -p paperclip-server` →
`Finished dev profile … in 30.21s`):

- `crates/paperclip-server/src/config.rs`: public fields
  `general_hidden_fields: BTreeSet<String>` and
  `general_feedback_default: Option<String>` (struct ~line 131/135,
  manual `Debug` ~163–164); `ConfigError::InvalidGeneralSettingDefaults`
  unit variant (~line 64) displaying exactly
  `invalid PAPERCLIP_SETTING_DEFAULTS: expected a JSON object with a valid feedbackDataSharingPreference`,
  never echoing the env value; parsing in `from_getter_and_file`
  (~379–420): `PAPERCLIP_HIDDEN_SETTINGS` comma-split + trimmed,
  collecting only the suffixes of
  `instance.general.censorUsernameInLogs`,
  `instance.general.backupRetention`,
  `instance.general.feedbackDataSharingPreference`; 
  `PAPERCLIP_SETTING_DEFAULTS` unset when absent/blank, otherwise a
  JSON object whose only known key is `feedbackDataSharingPreference`
  ∈ {`allowed`, `not_allowed`, `prompt`}; unknown keys ignored; bad
  known value or malformed JSON → the new error (boot fails). Blank env
  values are unset via the existing `get` filter.

**Nothing else of W2-14 exists yet** (verified by grep 2026-12-16: no
`get_instance_general`, `set_instance_general`, `instance_general_view`
or `/api/instance/settings/general` anywhere). Remaining steps:

- **Step 2 (db, `crates/paperclip-db/src/lib.rs` beside
  `set_instance_experimental`, ~line 19400 pre-edit numbering):**
  `pub enum InstanceGeneralUpdate { Updated(Value), ExecutionModeManaged, OperatorManaged(String) }`;
  `instance_general_view(stored, feedback_default)` — ignore unknown
  stored keys, fill defaults, stored null executionMode = absent,
  explicit `"executionMode": null` in the view, whole-default fallback
  on any invalid recognized value or non-object non-null stored value,
  invalid JSON text = store error, overlay substitutes the operator
  feedback default only when normalized stored preference is `prompt`;
  `get_instance_general` (read-only, no insert on absence);
  `set_instance_general` in one `begin_write` tx: seed singleton on
  absence (`ON CONFLICT (singleton_key) DO NOTHING`, id 1, both JSON
  `'{}'`, null default env, bound timestamps), then
  `UPDATE instance_settings SET singleton_key = singleton_key WHERE singleton_key = ?`
  for the PostgreSQL row lock; cloud executionMode compare (null ≡
  `any`) → `ExecutionModeManaged`; hidden-field canonical-JSON compare
  against the effective view in field order
  censor→feedback→backupRetention → `OperatorManaged(field)`;
  shallow merge with backupRetention replacing whole after nested
  defaults (7/4/1), null executionMode removes the key, operator-default
  echo keeps stored `prompt`, unrelated stored keys preserved; write
  `general_json` + `updated_at` only; insert one `activity_log` row per
  company on the same tx (actor `user`, board user id, null agent/run,
  action `instance.settings.general_updated`, entity
  `instance_settings` id `"1"`, details
  `{"general": <effective merged>, "changedKeys": <sorted>}`, explicit
  columns + `redact_value`, `new_id()`, `fmt_time(now())`); empty and
  same-value PATCHes also audit; zero companies = zero rows. Check:
  `cargo check -j 8 -p paperclip-db`.
- **Step 3 (routes):** register
  `get(get_instance_general).patch(patch_instance_general)` directly
  after the experimental registration in `routes_environments::routes()`
  (~line 131; registrations at 108–132). GET: `actor.require_board()?`
  then the module-private `require_read_access(&actor)?` (~164).
  PATCH: module-private `require_instance_admin(&actor)?` (~153;
  message `instance admin access required`) before body validation,
  audit identity via `routes_issues::board_user_id(&actor)`, PATCH
  takes `Result<Json<Value>, JsonRejection>`; 400 `Invalid JSON body`
  on syntax errors, 400 `Validation error` for missing body / wrong
  content type / unknown top-level field / invalid value, all via
  `ApiError::bad_request`. Validation order: censor (bool) → feedback
  (enum) → backupRetention (object; unknown nested keys ignored;
  3/7/14, 1/2/4, 1/3/6; integral numbers accepted; missing members
  fill 7/4/1; explicit null invalid) → executionMode
  (`kubernetes`|`any`|null-clear). Managed denials are manual 403 JSON
  (the `ApiError` envelope cannot carry `details`): 
  `{"error":"executionMode is platform-managed on cloud-managed instances","details":{"code":"execution_mode_platform_managed"}}` and
  `{"error":"<field> is managed by the hosting operator on this instance","details":{"code":"settings_operator_managed"}}`;
  store failures → 500 `internal server error` via `ApiError::from`.
  Catalog: one `("/api/instance/settings/general", &["get", "patch"], "Get or update general instance settings")`
  entry after the experimental entry in
  `crates/paperclip-server/src/lib.rs`. Anchors in the module:
  `HandlerResult`/`json_response` ~301–305, `object()` ~320,
  `reject_only_keys` ~790, `patch_instance_experimental` ~873 (gate
  before `object(&body)?` precedent). Check:
  `cargo check -j 8 -p paperclip-server`.
- **Step 4 (tests):** 10 tests in
  `crates/paperclip-server/tests/routes_environments.rs` (names and
  expectations in the plan table, lines 164–173):
  `general_defaults_and_repeated_reads`,
  `general_patch_merges_and_audits_each_company`,
  `general_reads_are_shared_and_company_admins_cannot_write`,
  `general_refuses_agents_anonymous_and_unaffiliated_boards`,
  `general_validates_body_and_preserves_previous_values`,
  `general_cloud_execution_mode_is_pinned`,
  `general_operator_hidden_fields_allow_only_echoes`,
  `general_operator_defaults_do_not_turn_into_stored_choices`,
  `general_self_hosted_can_set_and_clear_execution_mode`,
  `general_simultaneous_partial_updates_keep_both_fields`.
  Existing helpers to reuse: `local_router_with_store(config)`
  (~754), `config_authenticated()` (~79), `cloud_config()` (~766),
  `board_request`/`agent_request`/`anonymous_request`/`send`
  (~105–152), `create_company`, `agent_key`. Configs must come from
  `Config::from_getter` with a `HashMap` (no process-env mutation).
  Check: `cargo test -j 8 -p paperclip-server --test routes_environments`,
  then fmt + clippy.

Key divergences (plan governs): absent executionMode renders as
explicit `null` and PATCH accepts null as clear (TS rejects null);
validation uses the Rust envelope (TS 422 Zod); settings + audit
commit atomically (TS writes then audits per company, non-atomically);
stored unknown keys are preserved on write (TS drops them via
normalized persist); TS omits absent executionMode from the view.

## 9. Research anchors already gathered (do not re-research)

W2-14 TS evidence (all read-only, from the completed research
workflow):

- Routes mount at `/api` (`app.ts:1191`, `app.ts:980`): effective
  `GET|PATCH /api/instance/settings/general`. GET
  `res.json(await svc.getGeneral())`; PATCH returns
  `updated.general` (bare object, not the row). TS PATCH runs Zod
  `validate` before the handler gate.
- Gates: GET `assertBoardOrgAccess` (board AND (`local_implicit` OR
  instance admin OR ≥1 company)); PATCH `assertCanManageInstanceSettings`
  = board AND (`local_implicit` OR instance admin) — company-only
  admins fail. Both 403.
- Validators (`packages/shared/src/validators/instance.ts:19-39`):
  presets daily `[3,7,14]`, weekly `[1,2,4]`, monthly `[1,3,6]`;
  defaults `{7,4,1}`; patch = `.partial().strict()` (unknown top-level
  rejected); nested backupRetention members fill defaults; no TS
  null-clear for executionMode.
- Service (`server/src/services/instance-settings.ts`): storage
  schema strips unknown keys; parse failure → whole-default fallback;
  `updateGeneral` shallow-merges then persists the normalized object
  (unknown stored keys dropped — plan diverges); audit per company
  after commit (`instance.settings.general_updated`, entityId = row
  id, details `{general, changedKeys: Object.keys(body).sort()}`).
- Cloud lock: `isCloudManagedInstance()` = non-blank
  `PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN` OR `PAPERCLIP_MANAGED_CONFIG`
  present; same-value executionMode writes pass (absent ≡ `any`);
  error code `execution_mode_platform_managed`.
- Hidden floor: `PAPERCLIP_HIDDEN_SETTINGS`, structural deep-compare
  against the effective view, code `settings_operator_managed`;
  recognized general keys include UI-only `deploymentStatus`/`signOut`
  (plan narrows to the three field-backed keys).
- Operator feedback default: parsed once at boot, applied per read
  only when stored = schema default `prompt`, never persisted; echo
  strip on write. Malformed/absent-blank handling per §8.
- TS route tests mock the service, so Rust tests must seed real rows
  (the plan's table already demands this).

Rust anchors (pre-W2-14 line numbers; allow drift): `routes()` in
`routes_environments.rs:108`; private gates `require_instance_admin`
(~153, message `instance admin access required` — distinct from
`auth.rs:159`'s `Instance admin required`), `require_read_access`
(~164); `Actor::require_board` in `auth.rs:139`; store
`get_instance_settings` ~19327 and `set_instance_experimental` ~19400
in `crates/paperclip-db/src/lib.rs` (copy its seed/upsert column list
and `begin_write` tx pattern; `log_activity` ~6738 gives the explicit
activity columns + `redact_value` to inline on the tx);
`error.rs` `ApiError` emits `{"error":…}` only, so `details` bodies
must be manual `Ok(Response)` (precedents:
`routes_environments.rs:733-745`, `routes_queued_comments.rs:141-150`,
`routes_external_objects.rs:797-806`).

## 10. What comes after W2-14

In order, each as: research workflow (max fan-out) → build the plan's
steps with checks → fmt + clippy: **w2-16** feedback reads →
**w2-26** cost reports → **w2-27** billing invoices → **w2-28**
accounting health → **w2-35** environment leases → **w2-50** instance
lifecycle → **w2-52** instance server metrics. Plan files for all of
these exist under `docs/plans/parity/`, as do w2-54 (llms docs) and
the w3-*/w4-* series (tool applications/connections, skill test
reads, plugin read views, primary agent, inbox agent policy,
workflows, remote-agent profiles, attention/run history, setup
progress, managed-agent profiles, responsibility runs/status, summary
slots, status cards, attention badge). No owner order beyond the
w2-16…w2-52 sequence has been given for w3/w4; follow
`wave-2-split.md` … `wave-5-split.md` when reached, and ask or
ESCALATE rather than invent scope.

Residuals carried (do not silently "fix" — they are recorded
decisions of their slices): W2-05 plan CHECKs not retrofitted onto
0066; W2-11/11b participant-gate divergence on the existing
recent-comments handler (TS reads lacked the gate; Rust plan added
it) and two dropped TS recent-activity branches; W2-11b GitHub
timeout/host cases covered at transport-fake level only; W2-12 TS
held-conversation merge, `firstTurnCommentIds`, `executionWait`,
`protocol`/`steeringDisposition` deliberately nulled per plan; W2-12
revision = first 32 hex of sha256 of the compact queue JSON (empty
queue `5e99497165f934b249e2d2ffb7532e93`), edit bumps `updated_at`
≥1ms, discard soft-deletes (TS hard-deletes), 1MiB/500-entry delivery
caps are Rust-plan additions.

Older open backlog that still binds (see `BACKLOG.md`): PostgreSQL
does not work yet — the store writes `?` bind markers everywhere and
sqlx's Any driver does not translate them; needs marker translation
plus an owner-authorized real PostgreSQL run (line 65). OAuth refresh
for connection grants waits on `docs/plans/2026-12-13-github-sign-in-plan.md`
(line 66). Pre-0.1.45 skill-import `access_source_id` repair (67);
no `company_secret_versions` history (69); remote providers ignoring
stop requests (71, PC44-06); `heartbeat_runs.responsible_user_id`
never filled — run-identity plan approved 2026-12-14 (73). Decisions
still open: SQLite-dev vs Postgres-mandatory; CLI home
`~/.paperclip-rs` vs upstream `~/.paperclip` byte-compat.

## 11. Final tasks (after all parity builds)

1. **~10 scenarios, simple → complex.** Scripts already exist:
   `scenarios/pc-scenarios.py` (Rust, port 3100) and
   `scenarios/pc-scenarios-ts.py`. Prior record: 10/10 PASS on
   0.1.12 (`docs/reviews/2026-12-09-scenarios.md`); TS live boot was
   not attempted then. Now: install the TS original's node modules in
   `~/projects/paperclip`, prepare it for the exact same scenarios
   (temp homes/DBs this session creates only), update the TS scenario
   script so it can actually run on TS, run both, and compare.
   **Any TS failure must be genuine semantics, never a technicality**
   (the owner's correction, twice). Write the full report: Rust
   results, TS results, and the comparison.
2. **Troll feedback doc (not yet done).** Write the owner's requested
   feedback about `troll` into `~/projects/troll/docs/` in a proper
   sub-folder with a proper name.
3. Code-review with muse-wonder "when done" (owner instruction) —
   note `HANDOFF.md:31-37`: muse-wonder ids were not in the session
   catalogs available then; both were rejected at admission in
   Phase 21 and review lanes fell back to labeled self-review. If the
   id is catalogued now, routing resumes; otherwise say so plainly.

## 12. Disk and operations state at handoff

- `df`: `/dev/sdd` 1007G, 949G used, **7.2G free (100% used)**,
  measured 2026-12-16 before this handoff. Repo `target/` = 1.8G
  (debug symbols off). Disk has repeatedly hit ENOSPC mid-build
  (worst seen: 101M free during W2-04); serialize builds, target `-p`
  crates, clean only own idle debris.
- Cargo home is `/tmp/pl-cargo-home` (shared by all lanes here; do not
  delete it — offline builds need its registry cache; it is a
  candidate for the owner, §13).
- Known temp debris class: `/tmp/paperclip-{chat-bootstrap,chat-reads,external-objects}-test-*`
  dirs from lane tests (25 dirs / 300K removed in the previous relay;
  more may have accumulated — inventory in §13 decides).
- Coordinator runs `cargo clean` before gates whenever free disk
  < 30G and builds BOTH binaries before scenarios (`HANDOFF.md`).
  Agent lanes cannot run the real Ctrl-C test (sandbox blocks signals
  and ports); that gate is the coordinator's.
- Run gates (coordinator): `cargo test --workspace`; clippy
  `-D warnings`; `cargo fmt --all --check`; `cargo audit`;
  `python3 /tmp/pc-smoke.py`; `python3 /tmp/pc-smoke15.py`;
  Ctrl-C: `cargo build --workspace --bins` then
  `cargo test -p paperclip-server --test cli_shutdown -- --ignored`.

## 13. Hygiene outcome for this pass (2026-12-16, after this handoff)

Floor check: disk 7.2G free of 1007G (0.7%) — below the 10% floor, so
this procedure ran. Memory: 53Gi available of 94Gi, `/dev/shm` 7.5M of
48G — no memory pressure. Swap is nearly full (31G of 32G) but
available memory is high; nothing here owns that.

Worktree inventory (`git worktree list --porcelain`):

- **Running/kept:** main checkout `/home/michel/projects/paperclip-rs`
  at `c4bde36` (holds all uncommitted lane work — protected).
- **Tool-managed, kept, not ours to remove:** three hexe worktrees,
  all locked `state=retained_pending_cleanup`, created 2026-12-13/14:
  `hexe-run-106002ac…` (HEAD `c4bde36`, 7.1G on disk),
  `hexe-run-9429ee24…` (HEAD `c4bde36`, 14M),
  `hexe-run-9df89772…` (HEAD `503196a`, 2.5G). Per rule 13.7.1 a tool
  cleans up its own worktrees; the coordinator/hexe owns these. They
  are outside the lanes home, which is the tool's defect to report,
  not a reason for this lane to delete folders by hand.
- **Lanes home** `~/projects/paperclip-rs_lanes/` exists and is empty.
  No unclaimed or orphaned paperclip-rs worktrees; nothing merged left
  behind by this lane.

Removed (each alone, one directory per command, after verifying
resolved `/tmp/…` path, ownership by the lane test pattern, contents,
and idle state with `fuser` — no holders):

- 10 idle test temp dirs `/tmp/paperclip-{external-objects,queued-comments,work-products}-test-*`
  from this morning's lane tests, each containing only a
  test-generated `secrets/master.key`. 120K total.
- Repo `target/` via `cargo clean` (regenerable-and-idle class, rule
  13.1): `Removed 5799 files, 1.9GiB total`. Idle check: no process
  with cwd in this repo; the live cargo/rustc PIDs at clean time were
  another repo's (`genie` release build, own target dir) and are
  unaffected. Free disk after the pass: **8.7G** (was 7.2G; growth
  elsewhere ate part of the gain). Cost of this removal: the next
  build is a full rebuild.

Kept, and why:

- `/tmp/pl-cargo-home` (553M): shared cargo registry cache; offline
  builds need it. Kept deliberately.
- All untracked source/migrations/plans in the tree: lane work product,
  not debris. No `__pycache__` exists in the repo.
- Other lanes' processes: a `gate60` clippy wrapper in
  `/home/michel/projects/t62` (sleeping, another repo) and `troll serve`
  — untouched.
- The three hexe worktrees (above).

Next candidates for the coordinator/owner, largest first:

1. **hexe retained worktrees: ~9.6G** (`106002ac` 7.1G + `9df89772`
   2.5G; `9429ee24` is only 14M). All three are locked
   `retained_pending_cleanup` at or behind HEAD. Lost if removed
   through hexe/git: nothing git cannot give back (build output
   inside); regenerate by rebuilding. This is the single biggest
   reclaim available and is hexe's/coordinator's call, not this lane's.
2. **`/tmp/pl-cargo-home`: 553M.** Regenerable only with network
   re-download of the registry cache; deleting it breaks offline
   lane builds until refetched. Do not remove while lanes run offline.
3. **Recurring test temp dirs** `/tmp/paperclip-*-test-*`: they
   re-accumulate every test run (12K each). Cheap to sweep per phase
   close-out by the lane that ran the tests; not worth owner action.

## 14. W2-14 completion record (2026-12-16, later the same day)

All four steps built and checked, uncommitted like the rest of §5:

- Step 1 config: as §8. Check passed (`cargo check -p paperclip-server`).
- Step 2 db (`crates/paperclip-db/src/lib.rs`): `InstanceGeneralUpdate`,
  `normalize_general`, `general_preset`, `pub fn instance_general_view`,
  `Store::get_instance_general`, `Store::set_instance_general` beside
  `set_instance_experimental`. Check passed
  (`cargo check -p paperclip-db`, 29.09s).
- Step 3 routes (`routes_environments.rs`): registration after
  experimental, GET (board + `require_read_access`), PATCH
  (instance-admin gate before body validation, `JsonRejection` →
  400 `Invalid JSON body`, other failures 400 `Validation error`,
  manual structured 403 denials), catalog entry in server `lib.rs`.
  Check passed (`cargo check -p paperclip-server`, 2m01s).
- Step 4 tests: the 10 plan tests appended to
  `crates/paperclip-server/tests/routes_environments.rs` with helpers
  (`general_local_config`, `general_router_with`,
  `seed_general_board_user`, `key_request`, audit/stored readers).
  Results: routes_environments **27/27** (17 existing + 10 new, run
  twice), adapters_catalog 7/7, phase13_store 12/12 (still 69),
  routes_catalog lib tests 12/12. `cargo fmt --all` clean. Clippy
  `-D warnings` clean for both crates' library targets and for the
  `routes_environments` test target.
- **Pre-existing clippy debt found (not W2-14 files):** under
  `--all-targets`, four errors remain in earlier slices' test
  modules — `routes_chat_bootstrap.rs:1737` (`len() >= 1`),
  `routes_external_objects.rs:1356` (too many arguments),
  `routes_external_objects.rs:1448` (complex type),
  `routes_inbox_mine.rs:2655` (too many arguments). Recorded for
  coordinator wave-0; this lane did not edit other slices' files.

Next: w2-16 feedback reads (research workflow, then build), then
w2-26, w2-27, w2-28, w2-35, w2-50, w2-52 in order.

## 15. W2-16 completion record (2026-12-16, later the same day)

Feedback vote and trace reads (`docs/plans/parity/w2-16-feedback-reads.md`).
The plan's "wait for W2-15" schema condition was verified satisfied by
0066 (P26): `feedback_votes`/`feedback_exports` columns match the plan
contract exactly. W2-15's write-side collection remains unbuilt (no
plan file); reads do not depend on it.

- Step 1 db (`crates/paperclip-db/src/lib.rs`): `FeedbackReadFilters`
  beside `NewIssue`; tolerant JSON-object helpers (absent/malformed/
  non-object → null, missing-key fill for `targetSummary`, presentation
  redaction); `list_issue_feedback_votes`, `feedback_trace_issue`,
  `list_issue_feedback_traces`, `get_issue_feedback_trace` after
  `get_issue_by_ref`. Check passed (`cargo check -p paperclip-db`, 44.77s).
- Step 2 routes (new `routes_feedback_reads.rs`): board gate first,
  UUID-only IDs (404 `Issue not found` / `Feedback trace not found`),
  local-implicit promoted to instance admin for the tree readability
  check, access before query validation (`Result<Query, QueryRejection>`
  mapped after gates), date grammar = calendar date at UTC midnight or
  RFC 3339 with offset, bad booleans = false, `private, no-store` on
  successes; registration in server `lib.rs` (mod, merge after
  `routes_issues`, three catalog entries after cost-summary). Check
  passed (`cargo check -p paperclip-server`, 44.11s; first attempt hit
  host ENOSPC from other lanes and passed on retry).
- Step 3 tests: the 6 plan tests inline. Results: **6/6** (run twice),
  routes_catalog lib tests 12/12, `cargo fmt --all --check` clean,
  clippy `-D warnings` clean on both crates' library targets. The four
  pre-existing `--all-targets` clippy errors in earlier slices' test
  modules (§14) are unchanged.

Next: w2-26 cost reports (research workflow, then build), then w2-27,
w2-28, w2-35, w2-50, w2-52 in order.

## 16. W2-26 completion record (2026-12-16, later the same day)

Cost reports (`docs/plans/parity/w2-26-cost-reports.md`): by-user,
data-quality, finance-events alias, issue subtree rollup on the
original address, and `excludeRoot` rollup on the legacy address.
Research workflow found plan ambiguities the critic escalated;
builder rulings taken (plan-consistent): viewer GET on the finance
alias is 200 on both addresses (the shared existing handler returns
200 for viewers on GET — `read_only_companies` is empty on GET — and
TS agrees; the plan matrix cell claiming 403 was mechanistically
wrong); `canRetry` is false only when the active membership role is
`viewer` (role query, so instance-admin viewers also get false);
single-bound ranges follow TS (default month only when neither bound
supplied); date-only bounds are UTC midnight on both sides (never the
finance parser's end-of-day); empty `period`/`from`/`to` values are
invalid; query decoding happens after gates via
`Result<Query, QueryRejection>`; legacy `excludeRoot=true` returns
exactly the legacy direct key set; a hidden root 404s on the new
address and legacy excludeRoot path (anchor filtered) while legacy
direct still answers; context-snapshot runs come from a company-wide
started-run scan parsed in Rust.

- Step 1 db: `begin_cost_report_tx`, `costs_by_user`,
  `cost_data_quality`, `issue_cost_tree`, `issue_cost_rollup` beside
  `issue_cost_summary`. Check passed (`cargo check -p paperclip-db`).
- Step 2 routes (`routes_issues.rs`): `parse_cost_report_range` (400s),
  company gate (board → access → existence → decode), three
  registrations plus the finance alias mount, legacy handler rewrite
  (identifier refs, readability, rollup adapter), five catalog entries.
  Check passed (`cargo check -p paperclip-server`, 35.96s).
- Step 3 tests: 7 new tests plus the loud test updated to the empty
  legacy rollup. Results: routes_issues **21/21**, routes_catalog lib
  tests 12/12, fmt clean, clippy `-D warnings` clean on both crates'
  library targets. One test-side unit-conversion bug found and fixed
  (rows were correct). Two compile attempts hit host ENOSPC from
  other lanes; own idle `target/` was cleaned once (1.3GiB) and the
  runs passed on retry.

Next: w2-27 billing invoices (research workflow, then build), then
w2-28, w2-35, w2-50, w2-52 in order.
