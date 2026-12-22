# HANDOFF — paperclip-rs migration (paused 2026-12-22)

Goal (active session goal): finish all Rust migration tasks, max
workflows + max fan-out. Repo: /home/michel/projects/paperclip-rs
(branch lane/w2-42-recovery-actions). Original TS (read-only):
~/projects/paperclip. Latest committed code: b65cd4b (W5-20 S1);
handoff commits: 98d9d02 (docs/handoffs/2026-12-22-handoff-w5-20-s2.md,
same content, older) + this HANDOFF.md commit. User asked to
pause after handoff + hygiene protocol.

## FIRST ACTION ON RESUME

1. Fix S2 test compile errors in
   crates/paperclip-server/src/routes_ai_connections.rs (5 errors):
   - E0277 AiPrincipal doesn't implement Debug at expect_err sites
     :727 (stale board denied), :738 (viewer configure denied),
     :770 (D1 responsible denied), :777 (dual membership required).
     Fix: #[derive(Debug)] on struct AiPrincipal.
   - E0308 at :565 local_config() return type vs
     Config::from_getter. Fix: copy local_config VERBATIM from
     crates/paperclip-server/src/routes_tool_catalog.rs tests
     (~:846, compiles in CI) instead of the paraphrase.
2. cargo test -p paperclip-server --lib routes_ai_connections
   (expect 2 tests: ai_guard_matrix_board_and_agent,
   ai_list_shapes_and_active_runs).
3. Simplify account_json row_company_placeholder hack (pass
   company_id into account_json instead of post-stamping) and
   active-runs can_use audience &[] (org grants with members
   would 404 — pass real audience like list handler does).
4. fmt/clippy db+server, S2 record in plan, commit/push/dispatch.
5. Verify CI: 51042005625 (step4 S2, 763ed20) and 51044467079
   (W5-20 S1, b65cd4b) — both dispatched before pause, statuses
   unknown at pause time.

## Working tree at pause (UNCOMMITTED WIP — do not discard)

- crates/paperclip-server/src/routes_ai_connections.rs (NEW):
  S2 draft complete — ai_guard subset (plan D53), metadata
  helpers, GET list, GET active-runs, routes(), tests above.
  Non-test code compiles (cargo check -p paperclip-server passed);
  only test code errors listed above.
- crates/paperclip-server/src/lib.rs (modified): pub mod
  routes_ai_connections + merge after routes_tool_catalog.
- Hygiene pending item: target/ (11G) deletion blocked while
  cargo check PID 2294233 was active at pause. Once no cargo/
  rustc process uses this repo's target: rm -rf target (own,
  idle, regenerable — protocol 13.5). Disk was 28G free (98%).

## Landed (all on lane/w2-42-recovery-actions)

Run-identity program COMPLETE (plans docs/plans/parity/
run-identity-step{1,2,3,4}-*.md, freezes D1-D50, build records
filled): step1 ff1556a/b788a10/a0bfa78/cf962d3/7b8b96e/9d298c3
(CI 51023197120 success); step2 7863bec migration 0107 (CI
51027205522 success); step3 2f8204c/c798e4a/aca3c87 (CI
51030357174 + 51033250614 + 51036377466 success); step4
c5d7bac/763ed20 (CI 51042005625 dispatched, verify).
W5-20 S1 b65cd4b: migration 0108_ai_provider_defaults + db ops
(set_ai_provider_default, insert_ai_provider_default_if_absent,
list_ai_provider_defaults, list_ai_connection_rows,
AiConnectionRow); phase13_store 27 local green; CI 51044467079
dispatched. Plan: docs/plans/parity/w5-20-ai-connections-
defaults-probes.md (freezes D51-D62, S1 record filled).

## W5-20 remaining (plan governs)

- S2 (WIP above): guard + GET list + active-runs.
- S3: POST create + validateAiApiKey port. TS facts established:
  routes ai-connections.ts POST :335-367 (api_key only; github
  pat-prefix 422 COPILOT_AUTH_REQUIRED then subprocess probe —
  FROZEN-ABSENT freeze D55; routing gateway/local/bedrock skip
  validation, openrouter/absent validates). validateAiApiKey
  (ai-api-key-test.ts, read whole): fixed endpoints — anthropic
  https://api.anthropic.com/v1/models?limit=1 (x-api-key +
  anthropic-version 2023-06-01), openai /v1/models Bearer,
  openrouter /api/v1/key Bearer, xai https://api.x.ai/v1/models
  Bearer, google generativelanguage /v1beta/models?pageSize=1
  (x-goog-api-key); redirect error, AbortSignal 15s, 8KiB bounded
  error body; classify 401/403 rejected, 402/billing-types
  billing, 429 rateLimited, 5xx unavailable, else failed;
  transport timeout/unreachable. Codes/messages verbatim in
  ai-api-key-failures.ts (in plan D58). save() (ai-connections.ts
  :632-1005, read): personal secret = user-secret definition key
  ai_<grantId with - -> _>, provider local_encrypted, slot
  integrity conflict 409 wording in plan D55; shared = company
  secret name ai-<grantId>; reconnect rotates private slot only;
  toolApplications upsert key app-gallery:<catalogSlug> (name via
  AI_CONNECTION_CAPABILITIES/getAppStoreDefinition — read
  ai-provider-routing.ts at build); connection insert uid
  ai-<id>, transport runtime_auth, config.ai {provider, method,
  routing?}, health ok; grant insert kind user|organization
  isDefault=(shared); installs company/allAgents or per-agent;
  personal+!routing auto-default insert-if-absent; activity
  ai_connection.connected/reconnected; return {connectionId,
  grantId} -> HTTP 201. Frozen-absent: delivery notify,
  credential bindings sync, account-home lock, login sessions
  (W5-21), analytics emit. createAiConnectionSchema NOT yet
  read: packages/shared/src/ai-connections.ts (further down).
- S4: PUT default (D56 verbatim setDefault rules; activity
  ai_connection.default_changed; release waits frozen-absent)
  + usage/identity probes (D57; ai-connection-usage.ts 347 lines
  NOT read in full yet — supportsAiConnectionUsage: subscription
  -> openai/anthropic/xai, api_key -> openrouter only;
  probeAiConnectionUsage :329 maps errors into body status;
  credential() port: routing auth none -> "", missing ref 422
  ai_connection_credential_missing, scope mismatch 403, user
  resolve responsible=grant subject, <=2 version retries ->
  422 ai_connection_busy).
- Guard facts (S2 built on): decide leaf authorization.ts
  :2231-2260 (membership deny wording "Connection management
  requires an active, eligible company membership."; viewer
  configure deny same; read allow_company_member; self allow);
  connections:read/configure permissionKey =
  tools:manage_connections (connection-management-policy.ts);
  owner+admin roles carry it by default
  (company-member-roles.ts grantsForHumanRole). managementGuard
  (connection-management-authz.ts:78+): agent no-responsible ->
  403 "Connection management requires a responsible user"; dual
  active memberships else 403 "Connection management requires
  active agent and responsible-user memberships"; agent body
  identity keys -> 403 "Management identity is derived from
  authentication" (port in S3 POST).

## Next frontier after W5-20

Backlog sources: docs/plans/parity/wave-{2,4,5}-split.md, parity
plan build records (residuals per plan). Order per prior
planning: blocked prereqs W2-17 (task privacy; NO plan file yet
— research first), P10/P12/P16 (no plan files), W2-34/W2-40
partials -> W4 cluster (w4-02/w4-03 plans exist; w4-30/35/36/37
need plans) -> deferred b/c slices -> remaining wave-5
(W5-01..19, W5-21, W5-22; W5-01/W5-07/W5-19 no prereqs) ->
final ~10 scenarios. FINAL PHASE (user-mandated): build ~10
scenarios simple->complex, run on Rust AND TS (install node
modules in ~/projects/paperclip), compare, full report; TS
failures must be genuine semantics, NOT technicalities
(user correction). Troll feedback already in
~/projects/troll/docs. Coordinator ESCALATE: bump 8 stale 0074
ledger pins (store.rs, phase19/27/31/32/36/37/44_store.rs —
NEVER edit without ESCALATE) 74->108; landing tags.

## Hygiene state at pause (protocol 13.5, run 2026-12-22)

Done: classified everything; NOTHING deleted. Candidates:
target/ 11G ACTIVE (cargo check running) -> pending deletion
above. /tmp/paperclip-* 145 dirs / 3.2MB total, ALL <1 day old
(peer session also runs paperclip tests — preserved, trivial
size anyway). /tmp/pl23* guard markers: 0. Git worktrees: only
main. Repo ignored debris: .remember/ (unknown — preserved),
target/ only. Disk 28G free. Session tool-outputs = evidence,
preserve always. UPDATE after writing: target/ deleted once
cargo went idle (11G freed; 39G free, 96%).

## Standing constraints

Never destructive commands except authorized hygiene (own,
idle, regenerable, one dir at a time, verify path/mount/
ownership/use). Ports only via troll (3100 paperclip-rs, 10000
ui leased). Never foreign DBs (temp PAPERCLIP_HOME / in-memory
SQLite only; test temp homes under /tmp/paperclip-*). Workflow
max fan-out (16) for research. Cargo env CARGO_INCREMENTAL=0
CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0, -j 8,
--test-threads=4 local; scoped rustfmt --edition 2024;
cargo fmt --check + clippy db+server -D warnings gates.
CI via gh workflow run ci.yml --ref lane/w2-42-recovery-actions
after each landing (lanes explicit; S2 must add
--lib routes_ai_connections). Landed lanes include --lib
heartbeat, --lib routines, --test routes_core, --lib
routes_mcp4. Hexe subscription profiles ONLY (ari-sol*).
Disk floor 20G free. Commit+push every landing (standing
rule). Migration governance: 3 edits only (.sql + registry in
crates/paperclip-db/src/lib.rs MIGRATIONS + phase13_store.rs
pin). /mnt/d off-limits (peer session). Plans:
docs/plans/parity/ + docs/guides/small-model-lanes.md.
