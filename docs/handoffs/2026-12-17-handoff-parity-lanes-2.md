# Full handoff — parity lanes, second edition (W2 remainder + W3/W4 + scenarios)

Coordinator pickup, 2026-12-17: the seven ledger tests now expect 74
migrations ending at `0074_remote_agent_profiles`. That batch is
commit `dff745a` (`checkpoint/0.1.53`). The clippy warnings named
in §8 are cleared in 0.1.54. The strong prerequisites in §7 are
still open. The sections below are the lane's record and were not
rewritten.

Date: 2026-12-17. Session: waxen-mirfak. Supersedes the state in
`docs/handoffs/2026-12-16-handoff-parity-lanes.md` (read that first for
P-series/W2-early detail; this file carries the delta and the current
truth). Written at the owner's request ("give me a handoff for a
stronger model").

## 1. Goal and repos

- `/home/michel/projects/paperclip-rs` — the Rust rewrite. This is the
  only repo this lane edits.
- `/home/michel/projects/paperclip` — the TypeScript original. Read-only
  reference, with one authorized exception already exercised: its
  `node_modules` were installed there for the final scenario comparison
  (see §10). Still never edit its source.
- Session goal was "finish all rust migration tasks, use max workflows
  and max fan-out". It is currently marked **blocked**: every startable
  plan is built, and the remaining 16 plans are blocked on
  coordinator-owned prerequisite tasks that have no plan files in this
  lane (§7). Do not mark it complete until those land or the owner
  re-scopes.

## 2. Committed base

- Last known committed HEAD: `c4bde36`, `VERSION` = `0.1.52` (verify
  with `git log --oneline -3` and `cat VERSION` before acting; the
  coordinator session may have landed commits since).
- Everything in §5–§6 is **uncommitted** in the shared tree. This lane
  makes no commits or tags. The coordinator owns landing commits,
  `VERSION` bumps, tags `checkpoint/<VERSION>`, pushes, and the
  wave-0 ledger fixes (§8).

## 3. Owner rules in force (never override these from a plan)

1. Never run destructive commands, except hygiene-protocol removal of
   provably own, idle, regenerable output: classify first, one
   directory at a time, verify resolved path/mount/ownership/active
   use. Logs, evidence, source, worktrees, uncertain/shared items are
   preserved. Read `~/.claude/rules/HYGIENE.md` by path before cleanup.
2. Ports only via `troll` (`troll --llm-guide`). Port 3100 (paperclip-rs
   server) and 10000 (UI) are permanently claimed. The scenario-run
   lease on 20000 (`paperclip-ts-scenarios`) was released 2026-12-17.
3. Never use a database this session did not own or create: in-memory
   SQLite (`Store::connect_memory()`) and temp `PAPERCLIP_HOME`s only.
4. Workflow with max fan-out (16) for research. hexe only with
   subscription profiles (`ari-sol`, `ari-sol-deep`); never `oai-api`
   or any API-billed profile.
5. Cargo always with
   `CARGO_HOME=/tmp/pl-cargo-home CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0`,
   `-j 8`, targeted `-p` builds, root `target/` only. Never build on
   `/mnt/d` (D: off-limits for builds/deletes; sole exception: exact
   `git worktree remove` of this session's own finished idle clean
   session worktrees there).
6. Smaller chunks per phase; DB lane first; cleanup after each phase;
   disk is the standing risk (§11).
7. This lane: no commit/tag/push, no `VERSION`, no documents, no new
   dependencies, edit only files the active plan's whitelist names.

## 4. Method: small-model parity lanes

- Guide: `docs/guides/small-model-lanes.md`. Plans:
  `docs/plans/parity/p*.md`, `w2-*.md`, `w3-*.md`, `w4-*.md`; wave tables
  `wave-*-split.md` carry the `First` (prerequisite) column. Always
  read the plan file itself in full before building; the plan governs
  over TS on pinned divergences.
- Per plan: one research Workflow first (6 parallel researchers:
  plan/TS-routes/TS-schema/Rust-db/Rust-server/Rust-tests-ledger, then
  a skeptic critic, one gap-followup, one synthesis; schema
  `{complete, evidence[], unresolved[]}`, evidence ≤12 strings each,
  every cited body actually opened). Then build the plan's steps in
  order, running each step's check before continuing.
- Migration numbers are lane-assigned sequentially (0060, 0061, …).
  Current tip: `0074_remote_agent_profiles.sql` (74 migrations).
- DB ledger tests: edit **only** `crates/paperclip-db/tests/phase13_store.rs`
  (bump length + tail assert). Never edit `store.rs`, `phase19_store.rs`,
  `phase27_store.rs`, `phase31_store.rs`, `phase32_store.rs`,
  `phase36_store.rs`, `phase37_store.rs`, `phase44_store.rs`. Those
  seven still assert 59 migrations and fail by design until the
  coordinator updates them (§8). Use `--test phase13_store` as Step-1
  evidence; record ESCALATE for the seven, never edit them.
- Format with scoped `rustfmt --edition 2024 <touched files>` only.
  Bare `cargo fmt --all` churns other lanes' code (rustfmt also sorts
  `pub mod` lists alphabetically — that is expected and harmless).
- Clippy bar: clean on **new** code. Pre-existing warnings elsewhere
  are the coordinator's (§8); do not chase them inside a lane.
- If a plan does not answer a question, or a check fails twice for an
  understood reason, stop and `ESCALATE:` with file names. Never guess.

## 5. Built and green (cumulative)

P01–P04, P07A, P07B, P08, P09, P11, P14, P20, P26 (detail in the
2026-12-16 handoff), plus:

- W2-01..W2-05, W2-08, W2-11, W2-11b, W2-12, W2-14, W2-16, W2-26.
- W2-27 billing invoices — migration 0070, store, routes, 7/7 tests.
- W2-28 accounting health — migration 0071, store, routes, 6/6 tests.
- W2-35 environment leases — migration 0072, store reads + delete
  guard, routes + `/delete-blast-radius` alias, environments 34/34.
- W2-50 instance lifecycle — config `cloud_stack_id`, store, routes, 9/9.
- W2-52 instance server metrics — config flag, store, routes, 6/6.
- W2-54 llms docs — routes, 5/5.
- W4-01 primary agent (below), W4-04 remote agent profiles (§6).

Every startable plan file in `docs/plans/parity/` is now built. The
16 remaining plan files are all blocked (§7).

## 6. This session's additions (2026-12-17)

### W4-01 personal primary agent — migration 0073

- `crates/paperclip-db/migrations/0073_primary_agent.sql`:
  `user_company_preferences` composite PK `(company_id, user_id)`,
  FK SET NULL to agents, ranked backfill (explicit hire activity
  UNION creator fallback; NULL if first agent terminated/left/gone;
  `initialized=1`; `ON CONFLICT DO NOTHING`).
- Store (`crates/paperclip-db/src/lib.rs`): `PrimaryAgentPreference`,
  `SetPrimaryAgent`, `get_primary_agent`, `set_primary_agent`
  (agent-row lock via same-company UPDATE, membership upsert to
  joined preserving `starred_at`/`created_at`, preference upsert
  with change-detecting WHERE + RETURNING, rollback on
  AgentNotFound/AgentUnavailable), plus `initialize_primary_agent_on`
  and `clear_primary_agent_on` helpers with in-transaction activity
  (`entity_type=user_preference`, JSON `null` details; actions
  `primary_agent.initialized/.updated/.cleared`, cleared actor
  `system`/`primary-agent-lifecycle`).
- Hooks fired on the production agent paths: `create_agent_on` after
  INSERT (nonempty non-placeholder creator; placeholders `""`, `board`,
  `system`, `unknown`, `unknown-user`), bare `create_agent` wrapper
  moved to `begin_write`+commit, `update_agent_on` terminated →
  clear-all, `apply_hire_approval` rejected → tx + clear,
  `set_agent_status(Terminated)` → tx + clear,
  `update_resource_membership` agent branch locks the agent row first
  and clears for that user when the resulting state is `left`
  (including repeated leave). Lock order: agent → membership →
  preference. Existing exposed db targets stayed green (phase41/43,
  phase13); phase36/37 failures are the pre-existing stale-ledger
  asserts only.
- Routes: `crates/paperclip-server/src/routes_primary_agent.rs`
  GET/PUT `/api/companies/{cid}/primary-agent/me`. Gate order:
  None→401 → UUID parse/can_access/get_company 404 → require_board
  403 → `routes_issues::board_user_id`. PUT body strictly
  `{"primaryAgentId": uuid}` else 400 pinned text; refusals map to
  404 `Agent not found` / raw 422 `Choose an active, approved agent
  as your primary.` (no 422 ApiError variant exists and `error.rs`
  is outside the whitelist, hence the raw response, following the
  copy-from file's own precedent). Tests: 10/10 in-module.
- Note: HTTP-created agents via routes_core carry creator
  `local-board`, which is **not** a placeholder — first-hire init
  fires for the local board user. Intended per plan.

### W4-04 remote agent profile metadata — migration 0074

- `crates/paperclip-db/migrations/0074_remote_agent_profiles.sql`:
  table per plan (service CHECK single value, UNIQUE(company_id,
  profile_key), qualified pair CHECK, `(company_id, display_name, id)` index).
- Store: `PutRemoteAgentProfile`, `list_remote_agent_profiles`
  (ORDER BY display_name ASC, id ASC), `put_remote_agent_profile`
  (company writer lock via `UPDATE companies …`; missing company →
  `StoreError::NotFound`; qualified row + missing/different input
  revision → pinned `StoreError::Conflict` text; sticky qualification
  columns set only on first enabled+attested save; upsert keeps id +
  created_at; in-tx `log_activity_on` action
  `remote_agent_profile.upserted` with details
  `profileKey,service,enabled,retentionAcknowledged,qualifiedRevision`).
  Projection helper `remote_agent_profile_from` (13 keys; stored
  configuration/qualification parsed via `json_text`, failures are
  store errors → 500).
- Routes: `crates/paperclip-server/src/routes_remote_agent_profiles.rs`
  GET (bare JSON array — mirrors TS `res.json(list)`; the plan pins
  the per-profile shape but not an envelope, so TS won the silence)
  and POST (201 on insert or update). Gate: None→401 → fence 404 →
  board 403; POST also `require_company` (viewer 403
  `Viewer access is read-only`). GET `service` query: single literal
  value or 422 `Unsupported remote agent service`; other keys ignored.
  Validation in pinned order: `credentialSecretId` refusal → service
  → unknown keys (422 without echoing the key) → boolean flags →
  trimmed 1–200-char names (UUID-shaped profileKey refused) →
  credential-shape checks → configuration object (15 required string
  fields, nonblank ≤2048 no controls; unknown keys refused) →
  expiry 90 / harness revision / exact model / finite positive spend →
  enabled-requires-acknowledgement → qualification attestation
  (exactly `{suite: "aws-agentcore-harness-context-v2"}`).
  `has_credential_shape` in the route file: redact_text inequality,
  Basic/Bearer word, `sk-`+8, `gho_/ghp_/…`+12, `xox?-` prefixes,
  `AKIA`+16, PEM header; exact model literal exempt.
  `qualification_revision`: empty qualification → None; else digest
  over `{service, configuration-minus-defaultModel-and-spend with
  eventExpiryDays=90, retentionAcknowledged, qualification}`, keys
  sorted recursively via BTreeMap-ordered rebuild, `sha256:<hex>`
  via `crate::auth::sha256_hex`. Tests: 7/7 in-module.

## 7. ESCALATE — blocked plans (verified 2026-12-17)

Build each only after its prerequisite lands. None of the
prerequisites has a plan file in `docs/plans/parity/`; they exist only
as wave-split rows owned by the coordinator/strong lane.

| Plan | Blocked on | Exact missing anchor |
|---|---|---|
| P33 recovery overview | W2-42 | `issue_recovery_actions` table in no migration |
| W3-07 tool applications list | W3-06 | 5 `tool_applications` columns (description, plugin_id, owner_agent_id, owner_user_id, archived_at); 0054 still defers them |
| W3-24 tool connection read views | W3-09/10/17/22 | tables tool_catalog_entries, tool_profiles/bindings, tool_invocations/tool_action_requests, connection_token_issuances |
| W3-35 skill test reads | W3-33/34 | company_skill_test_inputs/templates/runs incl. pinned `harness_project_id` |
| W3-41 plugin read views | W3-36/39 | unbuilt (wave-3-split:68) |
| w4-02 inbox agent policy | W4-37 | `user_inbox_agent_policies` table+writer; `assert_company_permission` in routes_access.rs:634 is private |
| w4-03 workflows | W4-36 | `workflows` table + POST/PATCH writer |
| w4-05 attention run history | W2-42 | `issue_recovery_actions` (same as P33) |
| w4-06 setup progress read | W4-24 | `agent_setup_progress` table incl. token-hash field + writer |
| w4-07 managed agent profile list | W4-31 | `managed_agent_profiles` table+writer (0074 remote profiles are a different table) |
| w4-08 responsibility runs | W4-30 | `authorize_responsibility_read` + `readable_responsibility_run_tasks` in routes_responsibility.rs (tables exist) |
| w4-09 status report reads | W4-27/W4-30 | `responsibility_status_reports` table + state/summaries helpers + W4-30 guards |
| w4-10 summary slot reads | W4-28 | `summary_slots` table, store selectors, `experimental.enableSummaries`, routes_summary_slots.rs |
| w4-11 status card reads | W4-16 | `status_cards`/`status_card_updates` tables + scoped read helpers |
| w4-12 status card history | W4-16 | same tables + provenance helpers |
| w4-13 attention badge/index | W4-17 | routes_attention.rs feed + `read_attention_compact()` |

Research ambiguities recorded during scoping (for when these build):
W3-07 parse-vs-auth precedence for anon+malformed UUID, plan's
`get_company` step absent from copy-from handler, malformed stored
UUID TEXT handling; W3-24 viewer-vs-require_company contradiction and
agent 403-vs-404 ordering; W3-35 gate-order cases. Each is in the
respective plan/notes — re-research before building, do not guess.

## 8. Coordinator wave-0 (not this lane)

1. Update the 7 forbidden ledger files from 59 → 74 migrations
   (`store.rs`, phase19/27/31/32/36/37/44_store.rs). Until then
   `cargo test -p paperclip-db` is red in exactly those files.
2. Landing commits/tags/pushes for everything uncommitted since
   `0.1.52` (all P/W2/W3-skip/W4-01/W4-04 lanes, migrations 0060–0074).
3. Pre-existing clippy warnings (not new-lane code): paperclip-db lib
   20 warnings (e.g. lib.rs:7328, 7373, 7467, 7508, 26571–27326,
   37975 — collapsed-if/deref clusters in other lanes' code);
   paperclip-server test target 5 warnings
   (`routes_chat_bootstrap.rs:1737`, `routes_external_objects.rs:1356/1448`,
   `routes_feedback_reads.rs:729`, `routes_inbox_mine.rs:2655`).
4. Land the strong prerequisites in §7 (each needs a plan file +
   migration ≥0075, coordinator-assigned), then admit the blocked
   small plans in numeric order.

## 9. Standing divergences worth knowing

- Plan-pinned divergences from TS are intentional and recorded in each
  plan's "Differences" section (e.g. W4-01 composite PK replaces row
  UUID; W4-04 strict 422s, BTreeMap digest vs TS localeCompare,
  404 fence before board check). Plans govern over TS.
- PG paths are untestable locally (SQLite only) across lanes; upsert
  SQL uses portable `ON CONFLICT … RETURNING` forms.
- W4-01's create-agent hook now writes preference rows + activity on
  the general hire path for any non-placeholder creator. Tests that
  count activity rows must filter `entity_type='user_preference'`
  (finance/company helpers also write system activities).
- Earlier residuals unchanged: W2-05 CHECK retrofit, W2-11/11b/12
  recorded divergences (see 2026-12-16 handoff §9).

## 10. Final scenarios — Rust vs TS (done 2026-12-17)

- Scripts: `scenarios/pc-scenarios.py` (Rust, port 3100 permanent
  claim), `scenarios/pc-scenarios-ts.py` (TS, expects an externally
  started server on port 20000). Report:
  `scenarios/SCENARIO-REPORT.md`.
- Results: **Rust 10/10 PASS; TS 8/10 PASS.** TS S8/S9 fail at
  run-token capture because S8 enables TS's genuine prerequisites
  (isolated workspaces + managed-sandbox-only), after which TS
  refuses local execution: `ManagedSandboxUnavailableError … no
  active managed sandbox environment exists … Refusing to fall back
  to local execution` (TS server log). Genuine TS deployment
  semantics, not a harness technicality; S9 inherits the instance
  setting. Everything both servers can execute agrees.
- Rerun recipe: build Rust (`cargo build -j 8 -p paperclip-server
  -p paperclip-cli`), `python3 scenarios/pc-scenarios.py`. For TS:
  `troll lease --project paperclip-ts-scenarios --purpose … --for 2h --json`,
  start `tsx src/index.ts` in `~/projects/paperclip/server` with
  `PORT=<leased> HOST=127.0.0.1 PAPERCLIP_HOME=<temp>
  PAPERCLIP_DEPLOYMENT_MODE=authenticated
  PAPERCLIP_SIGNING_SECRET=… BETTER_AUTH_SECRET=… (required — bare
  launch exits without it) PAPERCLIP_SECRETS_MASTER_KEY=…`, wait for
  `/api/liveness`, run the TS script, then kill the server process
  group and `troll release <port> --leased-at <ts>`.
- TS node_modules already installed in `~/projects/paperclip`
  (~3.2G); TS default DB mode is embedded Postgres (no external PG
  needed; startup logged database init ≈10.3s).

## 11. Troll feedback

`~/projects/troll/docs/reports/2026-12-17-paperclip-rs-scenario-run-feedback.md`
— written per owner request. Summary: lease/check/release JSON
interfaces worked exactly as documented; only friction was the
two-step teardown (kill process, then release lease) for manual
leases.

## 12. Operational risks / state

- Disk: 100% used, ~6–7G free at last check (host-wide). Serialize
  builds; cargo target and `/tmp/pl-cargo-home` are the big
  consumers. Scenario temp homes from 2026-12-17 were removed.
- TS server from the scenario run is stopped; port 20000 lease
  released. Rust server not running.
- `crates/paperclip-db/src/lib.rs` is ~41k lines; locate anchors by
  search, never by memorized line numbers (they shift every lane).

## 13. Next steps for the stronger model (in order)

1. Read this file + the 2026-12-16 handoff + `small-model-lanes.md`.
2. `git status` / `git log` reality check; skim `git diff --stat`.
3. Wave-0 items in §8 are coordinator-owned — if you *are* the
   coordinator session now, do them first (ledger 59→74, landing
   commits/tags, clippy cleanup), then write plan files for the
   strong prerequisites (§7) and build them before admitting the
   blocked small plans.
4. If acting as the small-model lane instead: there is no startable
   plan left. Wait for prerequisites; do not invent schemas.
   ESCALATE with §7's table.
5. Verification cheat sheet (always with the §3.5 env exports):
   `cargo test -j 8 -p paperclip-db --test phase13_store` (ledger),
   `cargo check -j 8 -p paperclip-db`, `cargo check -j 8 -p paperclip-server`,
   `cargo test -j 8 -p paperclip-server --lib <module>`,
   scoped `rustfmt --edition 2024 <touched>`, clippy per crate.
