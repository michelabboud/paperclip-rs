# Run-identity step 1 — align the readers

Program: `docs/plans/2026-12-13-run-identity-plan.md` (approved
option 1). Research: workflow 6 angles + synthesis. Step 1
changes readers only — no migration, no run stamping.
`heartbeat_runs.responsible_user_id` stays NULL in prod; readers
must be correct with no person and must not over-grant once
step 3 fills it.

## Frozen decisions (summary)

- **D1** Blank/`"unknown"` = no person at every step-1 reader
  (filter at projection sites; mint/feeder unchanged).
- **D2** Active-at-use membership via existing store ops
  (`get_active_user_company_role`); left/archived = absent.
- **D3/D4 (join)** Approve/reject stamps: agent → NULL;
  board → user id or `"local-board"`. Delete run-person-as-
  approver derivation/guard/delegation in routes_access;
  store stamp becomes `Option`.
- **D5 (claim)** Fallback `approvedBy ?? requestingUserId ??
  null` (both-null stores NULL); claim delegation KEPT
  (explicit freeze, repointed to requestingUserId).
- **D6 (secrets injection)** Active-membership check after
  responsible-present in `resolve_user_secret_env`; reuse
  `responsible_user_missing` class.
- **D7 (secrets low-trust)** Declaration allowlist fatal even
  when optional; thread preset (retained at heartbeat.rs:1187,
  currently discarded) + declaration id into the check.
- **D8 (secret proposals)** Fallback person passes D2 active
  check before join; miss = same 404.
- **D9** No-person-read sites frozen unchanged (secret-kind
  create, proposal approve/reject, me_owner, agent-me reads,
  declaration sync, agent_me_context gate).
- **D10 (comment reads)** One `issue:read` decide rule
  (company + conversation-readable + intersection w/ current
  membership) for list/get/recent/bootstrap; queued converged.
  Deny = 404 concealment. Add `IssueRead` decide action.
- **D11 (comment create)** read + `issue:comment` decide;
  body `onBehalfOfUserId` spoof denied 422
  `issue_write_attribution_spoof_rejected` w/ audit;
  conversation-owner equality; mismatch 403, cross-company 404.
- **D12 (comment delete)** read + `issue:mutate` gate before
  author test; board arm frozen (O7).
- **D13–D16 (skills)** Decide core unchanged except D1;
  Gate A loads agent role into policy principal; Gate B
  role-correct already, D1 only.
- **D17 (skills refresh stamp)** Interim person-or-null +
  agent id stamp (full capture = step 2).
- **D18 (MCP skill read)** Usable both-check: person active in
  grant audience + agent tool policy.
- **D19** Board-only pins frozen; GitHub stays BLOCKED.

Open questions O1–O10 stay open (see synthesis in git history
of this plan's research; gates noted per step).

## Steps

- **S1** D1/D2 foundation (4 projection sites). Check:
  `--lib authorization`.
- **S2** Join D3–D5. Checks: `--test routes_access agent_approver`,
  `join_claim`.
- **S3** Secrets D6–D9. Checks: `--lib user_secret`,
  `--test routes_secrets_phase17`.
- **S4** Comment reads D10. Checks: `--test routes_chat`,
  `routes_chat_foundation`.
- **S5** Comment writes D11–D12. Checks: `routes_chat comment`,
  `--test routes_issues`.
- **S6** Skills D14–D17, D19. Checks: `--test routes_skills_import`,
  `--lib authorization`.
- **S7** MCP D18. Check: `--lib mcp_skill`.
- Close-out per step batch: fmt/clippy, commit/push/dispatch CI.

## Build record

S1: D1 filters at 4 projection sites + http_actor pin test;
`--lib authorization` 28 green. S2: migration 0106 (nullable
responsible_user_id) + phase13 (106); CAS/insert stamps Option;
approve/reject agent→NULL (D3/D4), claim fallback+kept
delegation (D5); flipped join tests 3/3 green. S3 (D6–D9):
active-membership check in `resolve_user_secret_env` reusing
`responsible_user_missing` (fail-closed on unparseable ids);
low-trust declaration allowlist threaded from the retained
preset outcome, fatal even when optional
(`binding_not_allowed`); proposal fallback person passes the
active check before the declaration join (miss = same 404).
Checks: guard_t 12 (new t10 inactive-reads-missing, t11
allowlist), `--lib user_secret` 1, phase17 15 green. S4
(D10): `issue:read` decide action (board active-membership /
agent same-company bases, responsible intersection at use);
one route-side rule = fresh-loaded decide + `project:read`
privacy decide + personal-conversation owner clause (board
must be the owner person, agent must be the conversation
agent acting for that person; hard deny incl. local/admin;
no person owner = clause passes). List/get/recent gated
404-concealed (recent participant gate replaced); bootstrap
single/batch conjunctive with the exposure gate (batch
omission kept); queued GET converged conjunctively in the
handler only (shared loaders untouched). Trust-exposure
deny keeps its 403 shape. Checks observed: routes_issues
23 (new conversation-clause + left/unknown pins; get-comment
fixture member-backed), `--lib authorization` 29,
routes_chat_bootstrap 9, routes_queued_comments 7,
routes_phase13_issues 13, routes_chat_foundation 11 green.
`--test routes_chat` has ONE pre-existing failure
(full_app_webhook_exemption_and_catalog, 404 vs 401)
verified identical on the untouched base — not S4, lane
not registered for routes_chat. New CI lanes registered:
routes_issues, routes_phase13_issues, routes_chat_foundation,
lib routes_chat_bootstrap, lib routes_queued_comments. S5
(D11/D12): `issue:comment`/`issue:mutate` decide actions
(board write bases deny viewer-role members; agent
same-company bases; intersection enforces the non-viewer
board re-decide). Create gate order: load_issue
(cross-company 404) → board conversation-owner arm (explicit
403) → agent-only spoof (422 coded
`issue_write_attribution_spoof_rejected` +
`issue.attribution_spoof_rejected` audit row; board field
ignored) → one-load read+`issue:comment` gate (read deny
404, write deny 403) → trust/insert. Delete: read+
`issue:mutate` gate before lookup/author test (404/403);
board arm stays unconditional (O7 frozen). Frozen-absent:
TS agent write extras (assignee/locks/low-trust/mention/
authorizing/shadow), audit `responsible_user_id` column
(log_activity shape), adjacent writers (PATCH-comment,
swarm, chat ingress/publications, onboarding greeting,
decision effect, import). Checks observed: routes_issues
27 (new spoof+audit, board-conv 403, delete-ordering,
unknown-responsible create, cross-company create; replay/
reference fixtures member-backed), `--lib authorization`
30, routes_phase18_substrate 12 + source_trust 5 (fixtures
real-member UUID responsible; Phase-18 participant test
rewritten to D10 AND semantics), phase44_tree_control 52
untouched green; `--test routes_chat comment` = 0 tests
(plan check vacuous; pre-existing routes_chat failure
unchanged). CI lanes added: routes_phase18_substrate,
source_trust. S6 (D13–D17, D19): Gate A
(`assert_skill_import_authorized`) loads the agent role from
the agent row into the policy principal (mirrors Gate B,
TS `resolveAgentPrincipal` verified); Gate B loader
responsible aligned to the full D1 filter (both assert fns);
worker stored-setup principal threads the already-loaded
agent role at both authorize sites (TS-verified third gate).
D17: `setup_identity` agent arm stamps D1-person-or-null +
agent id at write time only (readers and the frozen board
`local-board` stamp unchanged; binding-table copies inherit
stored values). D19 freeze confirmed, no surface unfrozen.
Checks observed: `--lib authorization setup_identity` 33
(new Gate A roles-rule pin with `unknown` responsible,
http_actor `local-board` case, 2 setup_identity pins),
routes_skills_import 36, phase42_worker 20 green. CI lanes
added: routes_skills_import, phase42_worker, lib
authorization, lib setup_identity. S7 (D18): agent MCP
skill files read now runs the usable both-check
(`skill_read_usable`): policy leg (any descriptor of the
skill's connection allowed or require_approval under the
agent's tool policy via `build_descriptors` +
`decide_tool_access`) AND grant leg
(`per_agent` active agent grant incl. delegation rows;
`shared` default-org audience rule; `per_user`/other
active-member + active user grant, with TS
inactive-throws-as-deny). Acting person = the run row's
responsible, D1-filtered; any deny conceals as the existing
404 `mcp_skill_not_found`. Frozen absent: plugin
availability, GitHub identity branch (D19), autonomous
delegation leg, interaction creation, wrapper
personal-owner check, board-review grant leg; catalog/
authoring surfaces untouched (already board-pinned).
Checks observed: `--lib mcp_skill` 11 (new both-check deny
sequence: revoked grant / former member / unbound profile /
`unknown` responsible; per-agent exemption incl.
former-member read; seed now carries catalog entry +
default-allow binding + user grant). Existing CI lane
`--lib routes_mcp_skills` covers the same tests.
CI run 51023197120 on 9d298c3: success (step 1 complete).
