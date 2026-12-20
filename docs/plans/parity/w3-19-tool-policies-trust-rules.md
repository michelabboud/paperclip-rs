# W3-19 — Tool policies, trust rules, and policy test

Wave-3 plan. Research: workflow lanes 1–5 (TS `paperclip`
schema/routes/engine/tests, Rust post-W3-18 state).
Depends on W3-18 (`0085_tool_connection_installs`).
Next migration: **0086**.

## Scope

Build: migration 0086 (`tool_policies`,
`tool_access_audit_events`, `tool_rate_limit_counters`),
policy/trust-rule/counter/audit store ops, the pure
`decide` evaluation engine (selector matching, conditions,
ordered policy walk, trust-rule branch, explicit-grant
fallback, rate limiting) reusing the W3-18 resolver core,
and the 9 routes (GET policies, POST policies, POST
reorder, POST duplicate, PATCH, DELETE, GET trust-rules,
POST revoke, POST policy/test) at TS parameter/gate/response
parity under the bounded Rust guard (Q2), per
`wave-3-split.md:248-259`.

**What decide here does and does not enforce.** It *does*
compute the full TS per-call decision
(`tool-access-policy.ts:1618-1827` via `:1607-1616`) over
store-fetched rows and is exercisable end-to-end through
`policy/test`. It does *not* gate live tool execution: no
gateway/session substrate exists in Rust until W3-21/W3-22,
so no caller consults decide at call time yet (same
inertness line as W3-18, `routes_tool_profiles.rs:5-12`
updated by this lane).

**Deferred loudly:** runtime enforcement at execution
sites (W3-22 per `wave-3-split.md:285-296` — gateway
sessions, live calls, approvals execution:
`recordInvocation`/`admitInvocation`
`tool-access-policy.ts:1536-1600`, `:1922-2060`, action
requests, approve/decline); trust-rule promotion
`createTrustRuleFromActionRequest`
(`tool-access.ts:3239-3266`, no `managementGuard` there —
to W3-23 per `wave-3-split.md:303`, needs action-request
substrate); `tool_call_events` second audit rows (table
lands W3-22, `wave-3-split.md:294` — `writeAudit`
`tool-access-policy.ts:1883-1914`, trust-hit and revoke
call-event rows) while `tool_access_audit_events` rows
ship now (Q9); gateway inputs to decide (gateway rows,
`defaultProfileMode="gateway_only"`, token subjects,
`defer_runtime` synthesis, `github_repo_outside_app_installations`
reason — W3-21); full `managementGuard` evaluator —
responsible-user/personal handling, `authorize` decide,
`reauthorize()`, per-row delegated filtering
(`connection-management-authz.ts:78-443`, `:470-505`) —
replaced by the bounded board guard (Q2); selector-index
bucket optimization, batch decision cache, admitted/shared
rate decisions (Q6/Q7); doorway audit helper
(`tool-access/audit.ts:7-33`, token-broker only, not decide).

## Frozen decisions (synthesis Q1–Q14)

1. **Q1** Migration 0086 = 3 tables, TEXT house style, no
   CHECKs (W3-17/0079 precedent: zod `$type` owns enums).
   `tool_policies` (`packages/db/src/schema/tool_access.ts:608-631`;
   FK company CASCADE, created_by_agent SET NULL; indexes
   company+enabled, company+type; UNIQUE company+name),
   `tool_access_audit_events` (`tool_access.ts:1234-1259`;
   FK company CASCADE, connection/catalog SET NULL;
   indexes company+created, connection, company+gateway).
   Gateway FKs (`gateway_id`/`gateway_token_id`) carry no
   REFERENCES until `tool_mcp_gateways` exists (W3-21;
   0079 gateway-bind precedent, recorded divergence).
   `tool_rate_limit_counters` (`tool_access.ts:1187-1212`,
   builder-verified) ships here — not named in
   `wave-3-split.md:258` — because the decide rate-limit
   branch (Q7) and `policy/test` consumption need its
   substrate; FK policy CASCADE, UNIQUE
   (company,policy,counter_key,window_kind,window_start).
   JSON columns (`selectors`/`conditions`/`config`/`details`)
   stored as TEXT, mirroring entry `conditions`
   (`crates/paperclip-db/src/lib.rs:13931-13933`).
   Verified absent in Rust today: no
   `tool_policies`/`tool_access_audit_events` migration,
   store op, route, or decide function (lane 1);
   migrations end at 0085 (`lib.rs:400-403`).
2. **Q2** Bounded board guard replaces TS
   `managementGuard("connections:profiles",{personal:true})`
   (`tool-access.ts:626`) for the 8 policy routes and
   `managementGuard("connections:configure",…)` for
   `policy/test` (`tool-access.ts:3353-3365`), following
   W3-17/W3-18 frozen decision 1–2: reuse `mutation_gate`
   (`routes_tool_profiles.rs:141-170`:
   `require_board` + masked `require_company` + admin
   bypass OR `tools:manage_profiles` OR `tools:admin`)
   for reorder/create/duplicate/patch/delete/revoke, and
   `read_gate` (`:137-139`) + `require_company` for the
   GETs and `policy/test`. Recorded divergences: agent
   actors 403 (TS delegated/self-service surface deferred;
   the agent `policy/test` actor-override quirk at
   `tool-access.ts:3357-3358` is unreachable — body `actor`
   honoured as sent, U5); no `reauthorize()` re-checks
   (service `tool-access-policy.ts:899`, `:957`, `:1021`
   collapse into the route gate); no
   `filterConnectionManagementPolicies` agent filtering
   (`connection-management-authz.ts:470-505`) — board
   actors receive rows unchanged there (`:471`), matching
   Rust; no dual `connections:configure` authorization;
   layer-1 masked 404s not reproduced (W3-18 Q2).
   Viewer: TS GETs 200, mutations 403 `"Viewer access is
   read-only"` (`tool-access-service.test.ts:19925`) →
   Rust GETs pass `read_gate`, mutations 403
   `"Permission denied"` via `mutation_gate` (message
   divergence recorded). No new dependencies.
3. **Q3** Gate order per route (first check → …). Shared
   spine: `path_uuid` company (404 house) → Q2 gate →
   body validation → service checks → write → activity
   log. GET policies / GET trust-rules: read gate →
   `require_company` → list → 200. TS: guard →
   `assertBoardOrAgent` → `assertCompanyAccess`
   (`tool-access.ts:3113-3125`). Create / duplicate /
   patch: mutation gate → policyId parse where present
   (`parse_resource_id`, non-UUID → 400 `"Expected a
   resource identifier"`) → body validation → shape
   asserts (Q4) → write. TS: guard → `validate` →
   `assertToolAppMutationAccess`
   (`tool-access.ts:951-954`) at `:3147-3237`. Reorder:
   mutation gate → validate `{policyIds}` → tx checks
   (Q4). Delete: mutation gate → id parse → 404 →
   delete; no body validation (TS has none,
   `tool-access.ts:3220-3237`). Revoke: mutation gate →
   id parse → validate `{reason?}` → trust-only 404 →
   soft revoke (Q8). `policy/test`: read gate +
   `require_company` → validate → decide → optional
   audit (Q10); TS order is guard(`connections:configure`)
   → `validate` → `assertBoardOrAgent` →
   `assertCompanyAccess`, deliberately no
   `assertToolAppMutationAccess` (`tool-access.ts:3353-3365`).
4. **Q4** Policy CRUD semantics, ported from
   `tool-access-policy.ts` service + `tool-access.ts`
   routes. Row JSON = camelCase `ToolPolicy`
   (`packages/shared/src/types/tool-access.ts:935-950`);
   create/duplicate/patch/delete/revoke return the bare
   row; lists return `{policies}` / `{trustRules}`.
   `listPolicies`: `policyType != "trust_rule"`, ORDER
   `priority ASC, updatedAt DESC` (`:885-891`);
   `listTrustRules`: `="trust_rule"`, `updatedAt DESC`
   (`:2382-2388`). Create → 201 bare
   (`tool-access.ts:3147-3164`); defaults `priority 100`,
   `enabled true`, `selectors {}`; creator stamps from
   actor (`tool-access-policy.ts:991-1006`).
   Shape asserts run before insert/update, messages
   verbatim (`tool-access-policy.ts:731-793`):
   `trust_rule` → 422 `"Trust rules are managed through
   the trust-rule promotion and revoke endpoints"`;
   `redact|validate` → 422 `"Tool policy type '<t>' is
   not supported at runtime"`; conditions failing the
   strict schema → 422 `"Tool policy conditions include
   unsupported runtime semantics"` with
   `details:{issues:[{path,message}]}`; unsafe
   `fieldMatches` regex → 422 `"Tool policy fieldMatches
   includes an unsafe regular expression"` (U1);
   non-`rate_limit` with non-empty `config` → 422
   `"Tool policy type '<t>' does not support config"`;
   `rate_limit` without positive numeric `limit` +
   `windowSeconds` (top-level or `config.rateLimit`) →
   422 `"Rate-limit policy config requires positive
   numeric limit and windowSeconds"`. Duplicate name →
   409 `"A tool policy with that name already exists"`
   (service `:2461-2466`; Rust pre-check in tx via
   `tool_access_unique_conflict`, `lib.rs:14750`).
   Update (`:1010-1039`): generic rows only (else 404
   `"Tool policy not found"`, `getGenericPolicyRow`
   `:797-809`), merged type/conditions/config re-asserted,
   only present fields written, `200` bare.
   Duplicate (`:936-978`): source must be generic (trust
   source 404s); name = requested or `"<name> copy"`,
   suffixes `" 2"`, `" 3"`, … until unused in company;
   copy `priority+1`, `enabled:false`; 201 bare.
   Delete (`:1041-1049`): hard delete of generic rows,
   returns deleted row, 200. Reorder (`:893-934`): dup
   ids → 400 `"policyIds must not contain duplicates"`;
   unknown/cross-company → 422 `"All reordered policies
   must belong to the company"` + `details.missingPolicyIds`;
   incomplete set → 422 `"Reorder must include every
   non-trust policy for the company"` +
   `details:{expectedPolicyCount,receivedPolicyCount}`;
   one tx, `priority = ordinality*100`, trust rules
   excluded from set and count; 200 `{policies}`.
   Details-carrying 422s are hand-built JSON
   `{error,details}` responses (precedent
   `routes_tool_profiles.rs:1106`); `ApiError` carries
   message only (`error.rs:13-46`), `Validation` = 422
   (`error.rs:129`).
5. **Q5** Bodies + validation, house hand-validators
   (W3-17/18 `*_422` const pattern,
   `routes_tool_profiles.rs:1766+`); unknown keys
   stripped (TS non-strict `z.object` via
   `validate.ts:6-11`); TS Zod 400
   `{error:"Validation error",details}`
   (`error-handler.ts:281-288`) diverged to house
   400/422 messages (W3-18 precedent, recorded).
   Create (`validators/tool-access.ts:922-931`): `name`
   trim 1–160; `description` ≤4000 nullable; `policyType`
   enum `allow|block|require_approval|trust_rule|rate_limit`
   (`constants.ts:1346-1353`); `priority` int 0–10000
   default 100; `enabled` default true; `selectors`
   record default `{}`; `conditions`/`config` optional
   nullable. Conditions schema strict
   (`validators/tool-access.ts:896-925`, sub-schemas
   `:841-915` per lane 5 §4, refine messages verbatim)
   is ported as a pure validator — it doubles as the
   decide-time unsupported-conditions check (Q6).
   Update: create fields optional, defaults stripped,
   non-empty refine `"At least one tool policy field is
   required"` (`:935-938`). Duplicate:
   `{name?: trim 1–160}` (`:948-950`). Reorder:
   `{policyIds: guid[] 1..500}` (`:942-944`). Revoke:
   `{reason?: trim ≤1000 nullable}` (`:1087-1089`).
   Activity log after success via existing
   `log_activity` (`lib.rs:11306-11332`):
   `tool_policy.created/updated/deleted/duplicated`
   (entityId=policy id, details per
   `tool-access.ts:3152-3189`, `:3206-3235`),
   `tool_policy.reordered` (entityId=companyId,
   `{policyIds,priorityStep:100}`, `:3133-3143`),
   `tool_trust_rule.revoked` (`{reason}`, `:3277-3284`).
6. **Q6** Decide engine = pure core ported from
   `decideInternal` (`tool-access-policy.ts:1618-1827`,
   wrapper `:1607-1616`), handler-owned store reads
   (W3-18 `EffectiveInputs` precedent,
   `routes_tool_profiles.rs:1537-1555`), reusing W3-18
   resolver pieces `binding_tier_rank` (`:1384`),
   `effective_profile_bindings` (`:1460-1504`),
   `is_connection_access_profile` (`:1406`),
   `entry_matches_catalog` (`:296-305`), exclude-first
   loop (`:1656-1710`). Steps, in TS order: (1)
   `loadContext` (`:1079-1295`): agent-in-company,
   run-context snapshot mismatch → `deny_run_context_mismatch`,
   issue/project/routine company fences, catalog-entry
   override (`:1178-1189`), connection fill
   (`:1192-1196`), disabled/archived connection+application
   denials, providerType derivation (`:1256-1261`),
   argumentsHash (`:1289-1291`, U2) — early denies carry
   empty profile/policy ids and bypass policies entirely.
   Redaction `summarizeAndRedact` (`:348-386`) +
   `stableStringify` (`:206-214`) ported pure. (2)
   Install boundary (CAB `:37-47`, `:160-165`; plugin +
   not-installed → immediate `deny_connection_not_installed`
   `:1641-1645`; W3-18 blocked set reused). (3) Effective
   profiles inside decide (`:1297-1339`): `targetMatches`
   (`:706-714`) over company/agent/project/routine/
   issue/gateway ctx ids (gateway matched by id only, no
   gateway rows until W3-21, U9), narrowest tier + additive
   managed profiles, active only; entry `conditions` now
   evaluated (`profileEntryMatches` `:695-704`:
   single-dimension equality, tool_name vs ctx toolName
   only — not upstream) via the shared conditions
   evaluator. The W3-18 listing resolver
   (`profiles/resolution.ts:141-221`) stays separate.
   (4) Enabled policies `priority ASC, createdAt ASC`
   (`:1659-1660`) selector-matched raw (`selectorMatches`
   `:437-467`: empty → true, single∧plural AND, null fails
   plural only, toolName any-of toolName/upstream, literal
   values; the PSI bucket index `policy-selector-index.ts:77-160`
   is skipped — O(n) scan, same outcomes, perf divergence
   recorded). First selector-matched policy whose
   conditions fail the strict schema → hard
   `deny/deny_policy_block` veto (`matchEnabledToolPolicies`
   `:670-693`); condition mismatch = silent skip.
   `evaluatePolicyConditions` (`:534-638`) ports with fixed
   group order arguments→actor→context→risk→credentialScope→
   trustBoundary→timeWindow (null/empty → matched; riskRank
   `:485-491`; timeWindow `:497-522`). (5) Ordered walk
   (`:1683-1789`): first terminal wins — `redact|validate`
   in DB → deny unsupported; `block` → deny (description
   ?? `"Tool access is blocked by policy."`); `rate_limit`
   non-terminal (Q7); `trust_rule` (Q8); `require_approval`
   (`:1756-1785`, source gates); `allow` → allow
   `"Tool access allowed by policy."`. `explicitBlock`
   (first matched block anywhere, `:1682`) overrides only
   the trust-rule and `connection_intent` require-approval
   branches, regardless of priority. (6) Explicit grant
   (`:1798-1805`, `:1361-1376`) over existing
   `principal_permission_grants` (`0035_access_invites.sql:71-82`,
   `permission_key="tools:use"`, scope TEXT JSON — U6):
   governed-profile restriction `isToolTargetedGrant`
   (`:846-848`), strict `scopeAllowsTool` (`:850-880`,
   unknown key → false). (7) Install-block denial
   (`:1806-1809`), then profile allow (`:1811-1824`),
   then `deny/deny_default` (`:1826`). Result = TS
   `ToolAccessDecision` (`types/tool-access.ts:1795-1810`,
   builder `decision()` `:403-420`): `allowed` ⟺ allow,
   `matchedPolicyIds` 0–1, `defer_runtime` never emitted,
   explanation strings verbatim (lane 3 §6). Options
   `cache`/`admittedInvocationId`/`sharedRateDecision`
   deferred to W3-22 (admitted recheck `:1499-1533` needs
   invocations); `consumeRateLimit` honoured (Q7);
   `writeAuditEvent` is the caller's flag, unused by decide.
7. **Q7** Rate limit (`tool-access-policy.ts:1703-1731`):
   rule parse `rateLimitRule` (`:716-729`); invalid →
   `deny/deny_policy_block`; fixed windows
   `windowStart=floor(now/ws)*ws`, kinds
   minute/hour/day/month (`:811-820`); bucket key
   `${policyId}:…` default keyBy
   [company,agent,connection,tool] (`:822-831`).
   Peek reads count unless `consumeRateLimit===true`;
   consume = atomic upsert decrement in
   `tool_rate_limit_counters` preserving spent across
   limit edits (`:1378-1441`); limited → terminal
   `rate_limited` + `rateLimitState{limited,count,limit,
   windowSeconds,bucketKey}`; non-limited consuming calls
   record admission and continue (never allows alone);
   wrapper attaches `policyExplanation.consumedRateAdmissions`
   (`:1611-1615`). Admitted-version skip (policy-row
   sha256 `:217-219`) deferred with `admitInvocation`
   (W3-22). Rate state mutates via `policy/test` exactly
   as in TS when `consumeRateLimit` is set (Q10).
8. **Q8** Trust rules. Storage: `tool_policies` rows
   `policy_type="trust_rule"` with semantics in
   `config.trustRule` (`tool-access-policy.ts:115-133`:
   sourceActionRequestId, sourceInvocationId,
   sourceApprovalCount, approvalThreshold,
   argumentFilters, expiresAt, revokedAt, revokedBy*,
   revocationReason, hitCount, lastHitAt,
   catalogVersionHash, schemaHash, batchApproval); no
   dedicated table (`packages/db/src/schema/tool_access.ts:608-631`
   shared columns). Generic CRUD rejects the type (Q4).
   Walk branch (`:1732-1755`): blocked-by-install →
   continue; inactive (`:310-319`: missing rule, revoked,
   or expired — unparseable expiry counts active) →
   continue; argument filters mismatch → continue;
   `explicitBlock` → terminal deny, matched=[block], no
   policyExplanation; `trustRuleNeedsReview` (`:297-308`:
   catalog quarantined|removed, or stored version/schema
   hash ≠ current, both non-null — U10) → terminal
   `require_approval/requires_review_changed_tool`; else
   terminal `allow/allow_trust_rule` (description ??
   `"Tool access allowed by trust rule."`). Hit recording
   only when consuming (`consumeRateLimit && !admitted`):
   `hitCount++`, `lastHitAt`, audit row (Q9).
   Revoke (`:2390-2444`): missing or non-trust → 404
   `"Tool trust rule not found"`; `enabled=false`;
   `config.trustRule.revokedAt` preserved on re-revoke
   (existing ?? now), `revocationReason = reason ?? null`
   overwritten per call, revokedBy stamps; soft — row
   kept; 200 bare updated row. Promotion
   (`createTrustRuleFromActionRequest` `:2239+`) deferred
   to W3-23 (Scope).
9. **Q9** Audit writes — two systems, split substrate.
   `tool_access_audit_events` rows ship now (store op
   beside `secret_access_events` precedent,
   `lib.rs:38498-38594`): `writeAudit` first row
   (`tool-access-policy.ts:1855-1882`: action
   `"tool_access.policy_decision"`, outcome
   success|denied by `allowed`, details incl. decision /
   matchedPolicyIds / effectiveProfileIds / redactionPlan
   / policyExplanation / rateLimitState); trust-hit row
   (`action:"tool_access.trust_rule_used"`, `:1443-1497`);
   revoke rows (`action:"tool_access.trust_rule_revoked"`,
   `reasonCode:"trust_rule_revoked"`, `:2423-2431`).
   `writeAudit` failure → rethrow (500 generic,
   `:1916-1919`); runtime metric counters skipped (no
   table in 0086). `tool_call_events` second rows
   deferred loudly to W3-22 (table absent; its FK targets
   — gateways/invocations/action-requests — land
   W3-21/W3-22): `policy/test` returns
   `auditEvent:{legacyAuditEvent:<row>, toolCallEvent:null}`
   instead of TS `{legacyAuditEvent, toolCallEvent}`
   (`tool-access.ts:3360-3364`). Activity-log writes per
   Q5 (distinct from audit events, as in TS).
10. **Q10** `policy/test` endpoint
    (`POST /companies/:companyId/tools/policy/test`,
    `tool-access.ts:3353-3365`). Body per
    `toolPolicyTestRequestSchema`
    (`validators/tool-access.ts:1093-1124`): `companyId`
    guid (path wins, `:3357`), nested `actor{actorType,
    actorId, agentId?}` required, optional `runContext`,
    `request{toolName required, …}`, `consumeRateLimit?`,
    `writeAuditEvent?`. Handler gates per Q3, builds
    input `{…body, companyId: path}` (no agent override —
    unreachable, Q2/U5), calls decide only (no
    `recordInvocation`), and only when
    `writeAuditEvent===true` also `writeAudit` (Q9).
    Response `200 {decision, auditEvent}`; policy denials
    are 200 decisions, not errors; infra errors 500.
    TS pin: installed agent → `allow/allow_profile`,
    uninstalled → `deny/deny_connection_not_installed`
    (`tool-access-policy-service.test.ts:2172-2218`,
    adapted to board actor). The `writeAuditEvent` branch
    has no TS route test (lane 3 gap) — pin fresh.
11. **Q11** Store ops beside the tool-profile block
    (`crates/paperclip-db/src/lib.rs:6100-7162` ops,
    `:13917-13978` row types, `:14154-14166` column consts,
    `:14347-14415` mappers — builder re-locates after
    W3-18 drift): `ToolPolicyRow`/`NewToolPolicy` +
    columns/mapper; `list_policies` (Q4 order),
    `list_trust_rules`, `find_policy` (any) +
    `find_generic_policy` (non-trust), `create_policy`
    (tx name pre-check → Conflict), `update_policy`
    (presence-aware fields), `delete_policy` → row,
    `duplicate_policy` (tx copy + name-suffix loop),
    `reorder_policies` (one tx, Q4 checks,
    `ordinality*100`), `revoke_trust_rule` (tx, config
    JSON merge, Q8), `list_enabled_policies(company)`
    (decide order, Q6), `ToolAccessAuditEventRow` +
    `insert_audit_event`/`list_audit_events`,
    `record_trust_rule_hit` (tx increment),
    `peek_rate_counter`/`consume_rate_counter` (Q7
    upsert). Decide reads reuse existing getters:
    agents, issues, projects, routines, heartbeat runs,
    connections (`0052`), applications (`0054`), catalog
    entries (`0077`), bindings/entries/installs (0079/
    0085), `principal_permission_grants` tools:use rows.
12. **Q12** Placement: pure decide core + routes in
    `crates/paperclip-server/src/routes_tool_profiles.rs`
    (gates/helpers/resolver shared; handler shape
    `bind_profile_route` `:1878-1883` precedent), new
    `.route(...)` entries in `routes()` (`:67-118`);
    module header updated — policies stored and decidable
    via `policy/test`, runtime enforcement still inert
    until W3-21/W3-22 gateway consumption. ROUTE_CATALOG
    rows in the profiles block
    (`crates/paperclip-server/src/lib.rs:2319+`).
    No new module, no new dependencies.
13. **Q13** Tests are temp/in-memory SQLite only.
    Store tests: new
    `crates/paperclip-db/tests/tool_policies_store.rs`
    (pattern `tool_profiles_store.rs`); pure decide +
    route tests inline in `routes_tool_profiles.rs`
    (`mod tests` `:2292`). Ported pins:
    generic-CRUD trust exclusion + exact 422 messages
    (`tool-access-policy-service.test.ts:586`, `:1297`);
    reorder priorities + foreign 422
    (`tool-access-service.test.ts:5757`); duplicate copy
    (`:5794`); viewer 403 (`:19925`); first-match-wins
    + reorder flip (`:5708`); conditions allow/block
    (`tool-access-policy-service.test.ts:1387`);
    fail-closed legacy rows (`:1455`, `:1501`, `:1531`);
    glob-literal selector (`:664`); upstream toolName
    (`:715`); run-context spoof (`:744`, `:769`); rate
    limit first/second (`:1035`); trust allow / changed
    / revoke fallback (`:1623`, `:1732`, `:1767`);
    install precedence (`:2314`); audit redaction —
    secret never serialized (`:790`). Fresh pins for TS
    gaps: `policy/test` `writeAuditEvent` rows, GET
    trust-rules route, revoke audit rows, duplicate
    `priority+1`/name-suffix. Admitted-invocation suite
    (`:1119-1295`) → W3-22.
14. **Q14** Enforcement line restated: decide is live
    and tested, live execution is not gated. Nothing in
    this lane wires decide into gateway/call paths
    (substrate W3-21/W3-22); `require_approval` decisions
    persist nothing (no invocation/action-request rows
    until W3-22); approvals execution, promotion, and
    `tool_call_events` writes are deferred per Scope —
    recorded here so no reader mistakes `policy/test`
    parity for runtime enforcement.

## Open questions (lanes left UNKNOWN — builder resolves from TS/Rust bodies, records the pick)

- **U1** Unsafe-regex detector: lanes pin only two
  rejected patterns (`^(a+)+$`, `^(a|aa)*b$`,
  `tool-access-policy-service.test.ts:1355`, `:1371`)
  behind `"Tool policy fieldMatches includes an unsafe
  regular expression"` (`tool-access-policy.ts:748-768`).
  Builder ports the TS check body; default conservative
  (nested-quantifier + ambiguous-alternation) if the TS
  body is a heuristic list. Record pick.
- **U2** Signed arguments hash: `sideEffecting` calls use
  signed `toolRequestIdentityHash(arguments, secret)`
  (`tool-access-policy.ts:1289-1291`); secret source not
  surveyed in Rust. Builder finds the signing-secret
  source; default redaction-sha256 when unwired — trust
  `exactHash` then self-consistent in-Rust only. Record.
- **U3** Run snapshot fields: TS compares supplied
  issue/project/routine against the stored run snapshot
  (`boundRunIssueIdSql`, `runContextSnapshotString`
  `:154-158`, `:1125-1129`). Builder diffs Rust
  `heartbeat_runs` columns (`0001_phase1.sql:290+`);
  default compare fields Rust stores, skip absent ones
  loudly. Record.
- **U4** Disabled/archived column sources:
  connection `enabled`/`status` (`0052`) and application
  status (`0054`/`0076`) exact Rust vocabularies for
  `deny_disabled_connection` / `deny_disabled_application`
  / `deny_archived_application` (`tool-access-policy.ts:1222-1254`).
  Builder confirms; strings frozen in Q6.
- **U5** Agent-actor `policy/test` quirk: TS spreads
  top-level `actorType/actorId` for agents
  (`tool-access.ts:3357-3358`) while decide reads nested
  `input.actor.*` (`tool-access-policy.ts:1838-1850`) —
  body actor effectively wins. Unreachable under Q2
  board-only guard. When agent guard lands, decide
  replicate-verbatim vs fix; default replicate. Record.
- **U6** Grant scope encoding: Rust
  `principal_permission_grants.scope` is TEXT
  (`0035_access_invites.sql:77`); builder reads Rust
  grant write paths (`lib.rs:16670+`) for JSON encoding
  vs `scopeAllowsTool` strictness
  (`tool-access-policy.ts:850-880`). Default: parse JSON
  `Value`; null/absent → empty scope → allow-all per TS.
- **U7** Audit-row JSON projection: TS returns the
  inserted `tool_access_audit_events` row as
  `legacyAuditEvent`. Builder mirrors policy-row
  camelCase style; `gateway_id`/`gateway_token_id`/
  `gateway_public_id`/`client_name` null until W3-21.
  Record pick.
- **U8** Conditions-issue path rendering: 422
  `details.issues[{path,message}]` (`tool-access-policy.ts:748-768`)
  path format (zod-rendered) not quoted by lanes.
  Builder ports zod path rendering (dot-join); fallback
  if hand-built response proves invasive: message-only
  422, divergence recorded here at close-out.
- **U9** `gateway.defaultProfileMode`: without gateway
  rows, `includeAdditiveAppProfiles` (TAP `:1320-1325`)
  defaults true (not `gateway_only`); gateway bindings
  match on ctx id only (`targetMatches` `:706-714`).
  Builder confirms no Rust gateway source; record.
- **U10** Catalog status vocabulary for
  `trustRuleNeedsReview` (`tool-access-policy.ts:297-308`:
  quarantined|removed) vs Rust `tool_catalog_entries`
  status (`0077`). Builder confirms exact strings;
  default TS strings verbatim.

## Steps (each with its check)

1. **Migration 0086** (`tool_policies`,
   `tool_access_audit_events`, `tool_rate_limit_counters`,
   Q1) + register after 0085
   (`crates/paperclip-db/src/lib.rs:400-403`);
   `phase13_store.rs:279` count 85→86. *Check:*
   `cargo test -p paperclip-db --test phase13_store`.
2. **Store ops** beside the tool-profile block (Q11):
   policy row/new/columns/mapper, CRUD + duplicate +
   reorder + revoke txs, decide-ordered enabled list,
   audit insert/list, trust-hit increment, rate-counter
   peek/consume. *Check:*
   `cargo test -p paperclip-db --test tool_policies_store`
   — list orders + trust exclusion, name-conflict,
   reorder checks/priorities incl. trust exclusion,
   revoke `revokedAt` idempotence, counter window
   reset/upsert, company/policy cascades.
3. **Pure decide core** in `routes_tool_profiles.rs`
   (Q6/Q7/Q8): `loadContext` over store reads,
   redaction, selector + conditions evaluators, ordered
   walk, grant fallback, rate branch, trust branch;
   conditions validator shared with Q5. *Check:*
   `cargo test -p paperclip-server routes_tool_profiles`
   — first-match + reorder flip, explicitBlock overrides
   (trust + connection_intent only), unsupported-conditions
   veto vs silent skip, selector semantics (empty/single∧plural/
   null/upstream/glob-literal), conditions groups +
   `conditionsMatched`, fail-closed legacy types, rate
   peek/consume/limited + `rateLimitState`, trust
   active/expired/revoked/changed, grant governed vs
   tool-targeted, install-block ordering, early denies
   (missing agent, run mismatch, disabled conn/app),
   explanation strings verbatim.
4. **Routes ×9** in `routes_tool_profiles.rs` (Q3/Q4/Q5/
   Q10; header inertness update; ROUTE_CATALOG rows in
   server `lib.rs` profiles block). *Check:* inline
   tests — gate matrix (viewer/agent 403, masked 404s
   identical for missing vs cross-company, non-UUID 400),
   CRUD statuses/shapes (201 bare, 200 wrappers/bare),
   exact 422 messages + details payloads, duplicate
   copy/`enabled:false`/`priority+1`/name suffix,
   reorder 400/422s, trust list + revoke 404/soft-revoke,
   `policy/test` allow/profile/install decisions +
   `writeAuditEvent` audit row with secret redacted +
   `toolCallEvent:null`.
5. **Close-out**: CI filters, clippy `-D warnings`,
   fmt, regression (`tool_policies_store`,
   `tool_profiles_store`, `phase13`, server profile
   tests incl. W3-18 pins). *Check:* targeted suites
   green; commit/push/CI dispatched.

## ESCALATE triggers

- TS service/handler bodies contradict lane summaries on
  gate order, 422 strings, or decision shapes → stop,
  name the divergence.
- `loadContext` cannot be ported over existing Rust
  getters (missing run-snapshot/catalog columns beyond
  U3/U4 defaults) → stop, name the missing substrate.
- Rate-counter consume cannot be made atomic in one
  SQLite tx → stop, name the constraint.
- Existing W3-17/W3-18 profile tests break under
  header/route additions beyond test adaptation → stop,
  name the tests.
