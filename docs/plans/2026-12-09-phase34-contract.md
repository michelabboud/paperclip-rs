# Phase 34 contract — authorization `decide()` substrate tranche + worker E33-6 arm + adopt `project:read` gate (0.1.36)

Base: `checkpoint/0.1.35` (1363 tests enumerated, catalog 285
distinct paths / 370 ops — `docs/reviews/2026-12-09-phase33-review.md:78-84`,
opened). Migrations through 0052. Zero new dependencies
(standing rule). Phase 33 landed the skill-source worker
ticker whose authorize closure enforces agent deny +
missing-setup deny + `skills.import` policy ONLY; the
upstream platform re-decide arm was BLOCKED on a missing
Rust authorization `decide()` substrate (Phase 33 contract
E33-6, `docs/plans/2026-12-09-phase33-contract.md:342-357`;
blocked register `:734-739`; review MEDIUM
`docs/reviews/2026-12-09-phase33-review.md:52-60` — "revoked
setup user still processed by the unattended ticker").
Review §Next: "Phase 34 — authorization-substrate lane
first (unblocks the E33-6 arm)" (`:93-95`).

This contract takes three slices, in dependency order:

- **A (substrate)** — the first `decide()` tranche: board +
  standard-agent arms for exactly two actions
  (`project:read`, `skill_config:update`), the protected
  skill-grant tri-state, the responsible-user intersection
  (incl. the skill exception), and the project-privacy
  overlay. Needs ONE new table (E34-13).
- **W (worker arm)** — wire the E33-6 platform re-decides
  into the existing worker closure (E34-15). Discharges
  the Phase-33 security MEDIUM.
- **AD (adopt gate)** — `project:read` pre-tx + in-tx
  404-on-deny on the adopt route (E34-17/E34-18), as
  upstream pins (`skill-source-sync.ts:58`, `:74`).

`decideReads` is DEFERRED loud (E34-20): R-D1 evidence
shows open-project visibility would ride this substrate,
but its consumers (skill list/detail visibility,
`assertSource`) are a separate skill-access port with no
Phase-34 caller; the batch wrapper without consumers is
dead code.

## 1. Substrates (opened bodies; lanes re-verify by symbol)

Rust landed state:

- No authorization `decide()` exists anywhere in
  `crates/` (search hits are approval/decision paths);
  BLOCKED note at
  `crates/paperclip-server/src/services/skill_source_worker.rs:16-20`.
  Only guards: `require_board`
  (`crates/paperclip-server/src/auth.rs:134-140`) and
  `require_company` (`:148-181`).
- `Actor::Board{user_id, source, company_scope,
  instance_admin, memberships: Vec<Uuid>, read_only}`
  (`auth.rs:83-101`); `Actor::Agent{agent_id, company_id,
  responsible_user_id: String, run_id,
  relayed_human_user_id}` (`:102-116`, extractor always
  `None` relayed `:377`). `BoardSource` ∈
  {LocalImplicit, Session, BoardKey} (`:61-69`). NO
  `keyScope`, NO `authorizingUserId`, memberships are
  company-ids only (`:290-302` session; empty for
  board-key `:242` and local `:326`).
- Worker closure today: rules 1–3 only
  (`skill_source_worker.rs:81-103`), sync
  `FnMut(&WorkerBindingAuth) -> Result<(), String>`
  (`crates/paperclip-db/src/lib.rs:14474`); policy loaded
  once per company per sweep (`skill_source_worker.rs:67`).
  Denial writes the E33-8 error row in-tx, keeps
  `active=1`, `next_sync_at=+5min` (`lib.rs:14714-14731`,
  verified in the per-binding body).
  `WorkerBindingAuth` fields at `lib.rs:7208-7219` (no
  `refresh_grant_id` by E33-4 pin).
- `company_memberships(company_id, principal_type,
  principal_id, status, membership_role)`
  (`migrations/0001_phase1.sql:48-57`). `find_membership`
  returns status+role, NO status filter in WHERE
  (`lib.rs:8554-8579`) — the decide layer filters
  `status == "active"`. `list_user_company_ids` filters
  user+active (`:7908-7920`).
- `principal_permission_grants(company_id,
  principal_type, principal_id, permission_key, scope)`
  (`migrations/0035_access_invites.sql:71-81`, UNIQUE on
  the four-tuple). `list_principal_grants` returns all
  keys+scope Value rows (`lib.rs:8660-8677`);
  `set_principal_grants` (`:8613-8658`). No single-key
  find op — list+filter in the loader suffices (E34-12).
- `projects.visibility ∈ {open, private}` DEFAULT open
  (`0001_phase1.sql:115`); `get_project` returns it
  (`lib.rs:3213-3219`).
- Instance admin in Rust is the `"user".is_instance_admin`
  column (`migrations/0002_auth.sql:10`), read via
  `get_user` (`lib.rs:7819-7826`) / `User.is_instance_admin`
  (`:6496`); session extractor loads it
  (`auth.rs:299`). There is NO `instance_user_roles`
  table in Rust (E34-21 divergence).
- `skill_policy::evaluate(policy, principal, action,
  resource)` (`skill_policy.rs:764-809`): priority+id
  order, no-policy allow; NEVER consults
  `principal_permission_grants` (legacy-fallback
  divergence `:758-763`) — `decide()` is a separate
  layer, policy evaluate stays the second gate (E34-15).
- Adopt route today: `require_company_board` then store
  op (`routes_skill_sources.rs:69-72`, `:325-347`); the
  store op already 404s missing workspace/repo with
  `Project repository not found` pre-tx and in-tx
  (`lib.rs:14030-14041` area, `NOT_FOUND` const), and
  answers `StoreError::Conflict` on repo change — the
  upstream `:72` conflict shape already landed.
  `ApiError::from(StoreError::NotFound)` maps message
  verbatim to 404 (`crates/paperclip-server/src/error.rs:77`).
- Seeding ops for fixtures: `create_user` (`lib.rs:7781`),
  `ensure_membership` (always active, `:8490-8512`),
  `set_principal_grants`, `create_agent` (`:1107`),
  `set_user_instance_admin` (`:8907`).

Upstream reference (all opened this phase):

- Decision shape `{allowed, action, explanation, reason,
  code?, grant?{principalType, principalId,
  permissionKey, scope}}`
  (`server/src/services/authorization.ts:140-194`).
  Tranche reasons used: `allow_local_board`,
  `allow_instance_admin`, `allow_simple_company_member`,
  `allow_company_agent`, `allow_explicit_grant`
  (rewritten, see E34-6), `allow_direct_change`,
  `allow_consented_change` (unreachable, E34-6),
  `deny_unauthenticated`, `deny_company_boundary`,
  `deny_missing_membership`, `deny_missing_grant`,
  `deny_no_grant`, `deny_missing_consent`, `deny_scope`,
  `deny_project_private`.
- `decide()` pipeline: `decideBase` → responsible-user
  intersection → authorizing-user intersection →
  interaction → project-privacy overlay
  (`authorization.ts:3009-3080`).
- Board arms: `local_implicit` → `allow_local_board`
  FIRST (`:2142-2148`); instance-admin (flag OR
  `readInstanceAdmin` DB lookup over
  `instance_user_roles`, `:2157-2167`, `:795-801`);
  `skill_config:update` → protected grants
  `skills:create`/`skills:suggest-changes` (`:2295-2300`);
  `project:read` → simple-member list, active membership
  (viewer INCLUDED) → `allow_simple_company_member`,
  else `deny_missing_membership` (`:2337-2373`).
- Protected grants (`decideWithProtectedChangeGrants`,
  `:2042-2098`) and `decidePrincipalGrant` (`:1119-1175`):
  active-membership gate → grant lookup → `scopeAllows`
  → `allow_explicit_grant` with grant echo.
  `scopeAllows` (`:500-582`) exact semantics pinned in
  E34-5 for the requested-scope-absent case (the only
  case both Phase-34 call sites exercise — upstream
  calls pass no `scope`).
- Agent arms: no agentId → `deny_unauthenticated`
  (`:2403-2408`); cross-company →
  `deny_company_boundary` (`:2410-2416`); loaded agent
  missing/wrong company → `deny_company_boundary`
  (`:2418-2424`); `project:read` → `allow_company_agent`
  standard same-company (`:2663-2678`);
  `skill_config:update` → protected grants as agent
  principal (`:2809-2813`).
- Responsible-user intersection (`:2870-2969`): agent +
  allowed + `onBehalfOfUserId` → snapshot
  (userExists + activeMembership); skill exception
  (`:859-877`, `:2902-2915`): agent's direct/consented
  skill grant + active NON-VIEWER responsible user
  suffices (no duplicate board grant); else board
  re-decide (`ignoreInstanceAdmin: true`, session
  source); deny carries code
  `RESPONSIBLE_USER_UNAVAILABLE` (no user/membership;
  explanation "The person this agent acts for is no
  longer an active member of this company.") or
  `RESPONSIBLE_USER_UNAUTHORIZED` (plain explanation,
  E34-8). Shadow mode is env-opt-in only
  (`PAPERCLIP_RESPONSIBLE_USER_AUTHZ_MODE=shadow` /
  `..._SHADOW`, `:834-838`) — default enforce.
- Privacy overlay (`:3041-3080`, `:643-664`): only
  `project:read` + project resource + projectId +
  allowed + reason ∉ {`allow_instance_admin`,
  `allow_local_board`}; readable = `visibility='open'`
  OR `project_access_members` subject row; agent ALSO
  ANDs each delegate user (onBehalfOf/authorizing):
  delegate-readable AND delegate active company
  membership (required even for open projects).
  Missing project row ⇒ NO privacy deny (gate requires
  the row). Mode env `PAPERCLIP_ISSUE_PRIVACY_MODE`
  defaults enforce (`:631-635`).
- Call sites (prior result 1, re-verified): worker
  `project:read` over stored actor, any denial →
  forbidden "Project access changed. Choose an
  authorized GitHub connection to retry."
  (`skill-source-sync.ts:202-205`); setup authorize
  `skill_config:update` over stored actor, resource
  `{type: company, companyId}`, fatal-except tolerated
  reasons {`deny_no_grant`, `deny_missing_consent`,
  `deny_missing_grant`} else forbidden "Automatic skill
  updates are unavailable for the setup identity."
  (`:139-140`), then `assertSkill` if skillId (`:141`),
  then policy evaluate (`:142-143`); `setupActor` shapes
  (`:102-106`); adopt pre-tx decide `:58` + in-tx `:74`
  (denial ⇒ `notFound('Project repository not found')`),
  missing actor ⇒ forbidden `:56`, authorize
  `skills.import` between (`:61`).
- `project_access_members` upstream table:
  `packages/db/src/schema/project_access_members.ts:7-33`
  (id, company cascade, project cascade,
  subject_type CHECK user|agent, subject_id,
  created_at, UNIQUE(project, type, subject), subject
  lookup index).

## 2. Slice A — `decide()` substrate tranche (pins E34-1..E34-14)

### E34-1 — Actions, resources, API shape

Tranche scope is EXACTLY two actions and two resource
kinds. Every other upstream action/resource is out of
scope (no `permissionForAction` fallback port,
`authorization.ts:246-270` not ported):

```rust
pub enum DecideAction { ProjectRead, SkillConfigUpdate }
// as_str(): "project:read" | "skill_config:update"
pub enum DecideResource {
    Company { company_id: Uuid },
    Project { company_id: Uuid, project_id: Option<Uuid> },
}
pub fn decide(actor: &DecideActor, action: DecideAction,
              resource: &DecideResource,
              inputs: &AuthorizationInputs) -> AuthorizationDecision
```

- `decide()` is a PURE synchronous function in the
  server crate (`services/authorization.rs`, new file).
  It performs NO store I/O; all reads arrive preloaded
  in `AuthorizationInputs` (E34-12). This is what makes
  the synchronous worker callback (E33-4: "the store
  never awaits inside the callback") able to re-decide.
- There is NO requested-scope parameter. Both Phase-34
  call sites pass no scope upstream (`:139`, `:204`
  decide calls carry no `scope`); adding one later is
  additive. Consequences pinned in E34-5/E34-6.
- Resource/action combos: canonical combos are
  `(ProjectRead, Project)` and `(SkillConfigUpdate,
  Company)`. Cross combos follow upstream mechanically:
  board/agent base arms key on ACTION only; the privacy
  overlay (E34-11) fires only for `(ProjectRead,
  Project{project_id: Some(..)})`. `companyIdForResource`
  = the resource's company (`:198-200`).

### E34-2 — `DecideActor` and conversions

```rust
pub enum DecideActor {
    Board { user_id: Option<String>, source: BoardSource,
            is_instance_admin: bool, ignore_instance_admin: bool },
    Agent { agent_id: String, company_id: Uuid,
            on_behalf_of_user_id: Option<String> },
    None,
}
```

`BoardSource` is `crate::auth::BoardSource` reused
directly (LocalImplicit/Session/BoardKey). Conversions
live in `services/authorization.rs`:

- `stored_setup_actor(&WorkerBindingAuth) -> DecideActor`
  — verbatim mirror of `setupActor`
  (`skill-source-sync.ts:102-106`):
  - `refresh_agent_id: Some(a)` ⇒ Agent{agent_id: a,
    company_id: binding.company_id, on_behalf_of:
    `refresh_user_id` unless it is `"local-board"` →
    None (upstream `:104`)}.
  - else Board{user_id: refresh_user_id (may be None),
    source: refresh_local_trusted ? LocalImplicit :
    Session, is_instance_admin: false,
    ignore_instance_admin: false}. (`board_key` never
    arises from stored setups.)
- `http_actor(&Actor) -> DecideActor` — Board: user_id
  Some(user_id.to_string()) INCLUDING nil-UUID local
  board (source LocalImplicit short-circuits before any
  lookup, so the nil id is never queried — loader MUST
  still tolerate it, E34-12); is_instance_admin = the
  extractor flag as-is (OR-ed with the DB flag inside
  decide, E34-4); Agent: responsible_user_id trimmed
  non-empty ⇒ Some, else None; None ⇒ None.

### E34-3 — Decision shape

```rust
pub struct GrantEcho { pub principal_type: &'static str,
    pub principal_id: String, pub permission_key: String,
    pub scope: Option<Value> }   // DB scope, verbatim
pub struct AuthorizationDecision {
    pub allowed: bool, pub action: &'static str,
    pub reason: &'static str, pub explanation: String,
    pub code: Option<&'static str>, pub grant: Option<GrantEcho> }
```

Reasons are string constants (matching the
skill_policy house style of string reasons in `Value`
decisions, but typed here). `code` is set ONLY by the
responsible-user intersection (`RESPONSIBLE_USER_*`).
`grant` echoes on allow_explicit_grant-family outcomes
exactly where upstream echoes (E34-5/E34-6).

### E34-4 — Board base arms (decideBase, board branch)

In order (upstream `:2142-2373`; only the two tranche
actions exist, so the `!permissionKey` simple-member
list dispatch at `:2337-2345` collapses to action
matching in E34-1):

1. `source == LocalImplicit` ⇒ allow
   `allow_local_board`, explanation "Allowed because
   the actor is the local implicit board." — before
   everything, for BOTH actions.
2. `!ignore_instance_admin && (actor.is_instance_admin
   || inputs.is_instance_admin)` ⇒ allow
   `allow_instance_admin`, "Allowed because the actor
   is an instance admin." (E34-21: the inputs flag is
   the Rust `"user".is_instance_admin` column — the
   house divergence from upstream `instance_user_roles`
   is recorded there, not here.)
3. `ProjectRead`: `inputs.membership` present with
   `status == "active"` (ANY role incl. viewer —
   `project:read` is not in upstream's
   `requiresNonViewer` set, `:2353-2359`) ⇒ allow
   `allow_simple_company_member`, "Allowed by standard
   same-company board membership visibility." Else
   deny `deny_missing_membership`, "This user is not an
   active member of this company." (A non-active
   membership row reads identically — upstream
   `getActiveMembership` filters status=active.)
4. `SkillConfigUpdate`: protected grants as user
   principal (E34-5/E34-6).

There is no board-key special arm upstream for these
actions (source only gates the local/instance shortcuts
above); Rust `BoardKey` actors fall through to the
membership/grant arms via DB-loaded inputs — matching
upstream, where a board-key actor's decide reads the
same membership/grant rows.

### E34-5 — `decidePrincipalGrant` + unscoped `scopeAllows`

Port of `decidePrincipalGrant` (`authorization.ts:1119-1175`)
minus the `tools:*` role-default arm (unreachable:
tranche keys are `skills:*` only; upstream's role
default applies solely to `tools:*` keys, `:1130-1142`):

1. Membership gate: principal membership missing or
   `status != "active"` ⇒ deny `deny_missing_membership`,
   explanation user: "This user is not an active member
   of this company." / agent: "This agent is not an
   active member of this company." (`:1121-1128`).
2. Grant lookup: first grant in `inputs.grants` with
   `permission_key == key` (loader order is
   permission_key,id — `lib.rs:8660-8667`; the DB UNIQUE
   makes it ≤1). Missing ⇒ deny `deny_missing_grant`,
   "Missing permission: {key}."
3. Scope: `!scope_allows_unscoped(grant.scope)` ⇒ deny
   `deny_scope`, "Permission {key} does not cover the
   requested scope." WITH grant echo.
4. Else ⇒ allow `allow_explicit_grant`, "Allowed by
   explicit grant {key}." WITH grant echo.

`scope_allows_unscoped(scope: &Option<Value>) -> bool`
is `scopeAllows(db, company, grantScope, requestedScope
= None)` (`:500-582`) reduced EXACTLY for the
no-requested-scope case (the only case this tranche can
produce — E34-1 carries no scope parameter):

- `scope` None / JSON null / empty object ⇒ `true`
  (`:501`). Non-object scope (unreachable via
  `set_principal_grants` route validation) ⇒ `true`.
- Connection-family keys: if the object has OWN key
  `connectionId|connectionIds|profileId|profileIds|
  gatewayId|gatewayIds|provider|providers|purpose|
  purposes|operation|operations` ⇒ `false` (upstream:
  own-key with no values ⇒ false `:512-515`; values
  present ⇒ `scopeIncludesId(values, null)` = false
  `:518`, `scopeIncludesId` `:302-304`).
- Collected-id families, requested id always null ⇒
  `false` iff the collected list is non-empty:
  project ids (`projectId`, `projectIds`, plus
  `project:`-prefixed entries of the `allow` list,
  `:527-534`); agent target ids (`agentId`, `agentIds`,
  `assigneeAgentId(s)`, `targetAgentId(s)`, plus
  `agent:`-prefixed `allow` entries, `:536-549`); user
  ids (`userId`, `userIds`, `:551-556`); subtree roots
  (`managerAgentId(s)`, `managedSubtreeAgentId(s)`,
  `subtreeAgentId(s)`, `subtreeRootAgentId(s)`, plus
  `subtree:`-prefixed `allow` entries, `:558-573` —
  upstream returns false on null target BEFORE any
  hierarchy read, so NO hierarchy loader is ported).
- Value collection (`:283-300`): string ⇒ [trimmed] if
  non-blank; array ⇒ non-blank string entries trimmed;
  else []. Prefixed collection reads ONLY the `allow`
  key's list, strips the prefix, drops empty remainders.
- Otherwise `true` — unknown metadata keys do not
  constrain (`:575-581`).

### E34-6 — Protected skill grants (tri-state ordering)

Port of `decideWithProtectedChangeGrants`
(`authorization.ts:2042-2098`) with keys
direct=`skills:create`, suggest=`skills:suggest-changes`,
for principal (user|agent, id) from E34-4/E34-7. Order
is load-bearing and pinned verbatim:

1. `direct = decide_principal_grant(direct_key)`. If
   allowed ⇒ allow `allow_direct_change`, "Allowed by
   direct change permission skills:create.", grant =
   direct's echo.
2. If `direct.reason == deny_missing_membership` ⇒
   RETURN direct's decision unchanged.
3. `suggest = decide_principal_grant(suggest_key)`. If
   allowed ⇒ deny `deny_missing_consent`, "Permission
   skills:suggest-changes requires accepted change
   consent before applying this mutation.", WITH
   suggest's grant echo. (Upstream would allow ONLY
   with `scope.consentedChange == true` in the
   REQUESTED scope, `:2065-2074`; E34-1 has no requested
   scope, so `allow_consented_change` is UNREACHABLE in
   this tranche. Recorded HERE so a lane does not
   "fix" it.)
4. If `suggest.reason == deny_missing_membership` ⇒
   RETURN suggest's decision.
5. If `direct.reason == deny_scope` ⇒ RETURN direct.
6. If `suggest.reason == deny_scope` ⇒ RETURN suggest.
7. Else deny `deny_no_grant`, "Missing permission:
   skills:create or skills:suggest-changes." (no echo).

Note the consequence at step 3 vs 5: direct-deny_scope
+ suggest-allowed ⇒ `deny_missing_consent` (step 3
fires first). Tests pin this (E34-23).

### E34-7 — Agent base arms (decideBase, agent branch)

In order (upstream `:2403-2424`, `:2663-2678`,
`:2809-2813`):

1. `DecideActor::None` ⇒ deny `deny_unauthenticated`.
   (Upstream's none-actor arm body was NOT opened this
   phase; explanation pinned as "Authentication
   required." — INERT: no Phase-34 caller reaches
   decide with None, see §9 register item R1.)
2. Agent actor company ≠ resource company ⇒ deny
   `deny_company_boundary`, "Agent key cannot access
   another company."
3. Loaded-agent check: `inputs.agent_company_id` ≠
   resource company (missing row or wrong company) ⇒
   deny `deny_company_boundary`, "Actor agent was not
   found in the target company."
4. `ProjectRead` ⇒ allow `allow_company_agent`,
   "Allowed by standard same-company agent visibility."
   — NO membership, grant, or agent-status condition
   in the upstream standard arm (low-trust/key-scope
   pre-arms are E34-22 deferrals; with no Rust inputs
   expressing them, the standard arm is the tranche
   behavior).
5. `SkillConfigUpdate` ⇒ protected grants (E34-6) as
   agent principal.

### E34-8 — Responsible-user intersection

Port of `applyResponsibleUserIntersection`
(`authorization.ts:2870-2969`), tranche actions only.
Runs when: actor is Agent AND base decision allowed
AND `on_behalf_of_user_id` is non-blank. Otherwise the
base decision stands (upstream also exempts
`inbox:manage` and connection-management actions —
neither exists in this tranche).

Snapshot = `inputs.responsible` (E34-12): userExists +
activeMembership (status active, any role). Inputs
absent ⇒ userExists=false, membership=None.

1. Skill exception (upstream `:859-877`, `:2902-2915`):
   action == SkillConfigUpdate AND responsible
   membership active AND role != "viewer" (role None
   passes) AND base.allowed with reason
   `allow_direct_change` (the only reachable member of
   {direct, consented} this tranche) AND base grant
   echo is principal_type=agent, principal_id ==
   actor agent, permission_key ∈ {skills:create,
   skills:suggest-changes} ⇒ RETURN base unchanged.
2. Board re-decide: `decide_base` with Board{user_id:
   responsible id, source: Session,
   is_instance_admin: false, ignore_instance_admin:
   true} over the RESPONSIBLE snapshot's
   membership/grants (decideBase only — no recursive
   intersection, no privacy; upstream `:2952`-area
   direct `decideBase` call), ONLY when
   `userExists && activeMembership`; else userDecision
   = deny `deny_missing_membership`, "The person this
   agent acts for is no longer an active member of
   this company."
3. userDecision allowed ⇒ RETURN base decision.
4. Else deny: reason = userDecision.reason, grant =
   userDecision.grant, code = `RESPONSIBLE_USER_UNAUTHORIZED`
   if userExists && activeMembership else
   `RESPONSIBLE_USER_UNAVAILABLE`. Explanation:
   UNAVAILABLE ⇒ verbatim "The person this agent acts
   for is no longer an active member of this company.";
   UNAUTHORIZED ⇒ `plain_delegated_denial("The person
   this agent acts for", user_reason, action)` —
   `plainDelegatedUserDenial` (`:220-244`) with tranche
   phrases (E34-1 actions): `project:read` → "view this
   project", `skill_config:update` → "change skills"
   (`:198-218`); reason phrases: deny_missing_membership
   / deny_company_boundary /
   deny_unauthenticated-specials / deny_missing_grant /
   deny_no_grant / deny_scope / deny_missing_consent
   verbatim per `:220-238`; any other reason ⇒ fallback
   "{subject} does not have permission to {phrase}."
5. Shadow mode NOT ported: upstream returns the agent
   decision when `responsibleUserAuthzShadowMode()`
   (env opt-in, default enforce, `:834-838`, `:2968`).
   Rust has no such env surface; enforce is the
   upstream DEFAULT, so enforce-only is parity at
   default config (divergence only under upstream env
   opt-in — recorded, §8).

### E34-9 — Authorizing-user intersection: ABSENT (deferred)

Upstream `applyAuthorizingUserIntersection`
(`:2971`-area) re-decides as the `authorizingUserId`
board user with NO skill exception. Rust `Actor` has no
such field (the closest, `relayed_human_user_id`, is a
verified-relay marker the extractor always sets None —
`auth.rs:111-115`, `:377` — NOT an authorizing user).
`DecideActor::Agent` therefore carries no authorizing
field this phase; the intersection is a no-op here.
Unblock: an Actor field + its extractor provenance
lane (§9 R2). Privacy delegate AND-ing over
authorizingUserId (E34-11) is likewise absent.

### E34-10 — Interaction denial: exact no-op

Upstream computes an interaction `operation` ONLY for
`tasks:assign`, `issue:comment/mutate`,
`project:write_workspace`, `agent_config:update`,
`agent_instructions:update` (`:3024-3032`). Both
tranche actions map to null upstream, so the
interaction stage is a no-op BY UPSTREAM CONSTRUCTION
— nothing to port, nothing deferred here.

### E34-11 — Project-privacy overlay

Port of the post-intersection gate (`:3041-3080`) +
`canActorReadProjectPrivacy`/`projectPrivacyCondition`
(`:643-664`), enforce-mode only (E34-8 note applies;
upstream default enforce `:631-635`):

Gate: action == ProjectRead AND resource is
Project{project_id: Some(..)} AND current decision
allowed AND reason ∉ {allow_instance_admin,
allow_local_board} AND `inputs.project_visibility` is
Some (project row exists IN this company — loader
guarantees company match, E34-12; None ⇒ gate does not
fire, allow stands, upstream `:3055-3062`).

Readable:
- Board: `visibility == "open"` OR subjects contains
  `("user", user_id)` (user_id None ⇒ subject check
  false).
- Agent: own = open OR subjects contains
  `("agent", agent_id)`; AND, when on_behalf_of_user
  present: delegate-readable (open OR subjects contains
  `("user", on_behalf_of)`) AND responsible membership
  active (from `inputs.responsible`; absent inputs ⇒
  false). The active-membership requirement applies
  EVEN for open projects (upstream condition shape,
  `:651-659`) — pinned by test.

Not readable ⇒ deny `deny_project_private`, "Project
is private and the actor is not an access member."
(no grant echo, no code). Shadow/off modes NOT ported
(enforce-only = upstream default; §8).

### E34-12 — `AuthorizationInputs` loader (DB lane substrate)

New pub structs in `paperclip-db` (data only; the pure
`decide()` consumes them):

```rust
pub struct MembershipSnapshot { pub status: String,
    pub role: Option<String> }
pub struct GrantSnapshot { pub permission_key: String,
    pub scope: Option<Value> }
pub struct ResponsibleSnapshot { pub user_exists: bool,
    pub membership: Option<MembershipSnapshot>,
    pub grants: Vec<GrantSnapshot> }
#[derive(Debug, Clone, Default)]
pub struct AuthorizationInputs {
    pub membership: Option<MembershipSnapshot>,
    pub grants: Vec<GrantSnapshot>,
    pub is_instance_admin: bool,
    pub agent_company_id: Option<String>,
    pub responsible: Option<ResponsibleSnapshot>,
    pub project_visibility: Option<String>,
    pub project_access_subjects: Vec<(String, String)>,
}
```

Loader (one pool-read op, DB lane):
`load_authorization_inputs(&self, company_id: Uuid,
principal_type: &str, principal_id: &str,
responsible_user_id: Option<&str>, project_id:
Option<Uuid>) -> StoreResult<AuthorizationInputs>`:

- `membership`: `find_membership` (`lib.rs:8554`) →
  {status, membership_role}; row absent ⇒ None.
  Principal ids are TEXT-bound verbatim — non-UUID
  strings ("local-board", nil-UUID, legacy fakes)
  simply miss, never error.
- `grants`: `list_principal_grants` (`lib.rs:8660`) →
  GrantSnapshot{permission_key, scope} in store order.
- `is_instance_admin`: principal_type == "user" AND
  principal_id parses as Uuid AND `get_user` succeeds
  AND `is_instance_admin`; NotFound ⇒ false; other
  StoreErrors propagate.
- `agent_company_id`: principal_type == "agent" AND id
  parses AND `get_agent` succeeds ⇒ Some(company_id
  string); NotFound ⇒ None.
- `responsible`: responsible_user_id Some(s) with
  s.trim() non-empty ⇒ {user_exists: parse+`get_user`
  ok, membership: find_membership(company, "user", s),
  grants: list_principal_grants(company, "user", s)};
  else None.
- `project_visibility`/`project_access_subjects`:
  project_id Some(id): `get_project(id)` — Ok AND
  company matches ⇒ Some(visibility) + subjects from
  `list_project_access_members`; NotFound or company
  mismatch ⇒ None + empty vec. project_id None ⇒
  None + empty.
- No other reads. `project_memberships` (sidebar
  table) is NEVER read — it is not an authz input
  (upstream schema note,
  `project_access_members.ts:6`).

### E34-13 — Migration 0053: `project_access_members` (YES)

One new table; exact DDL (house TEXT style mirroring
upstream `project_access_members.ts:7-33` + cascade
migration 0313):

```sql
CREATE TABLE IF NOT EXISTS project_access_members (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  subject_type TEXT NOT NULL CHECK (subject_type IN ('user', 'agent')),
  subject_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (project_id, subject_type, subject_id)
);
CREATE INDEX IF NOT EXISTS project_access_members_subject_lookup_idx
  ON project_access_members (company_id, subject_type, subject_id, project_id);
```

File: `crates/paperclip-db/migrations/0053_project_access_members.sql`
(header comment in house style: upstream mirror +
deferred-loud PG mirror per standing "PG proof
0006–0052" register — 0053 joins that deferred list).

Ops (DB lane):
- `ProjectAccessMemberRow { id, company_id, project_id,
  subject_type, subject_id, created_at }` (house
  snake_case row struct, cf `ProjectSkillSourceRow`).
- `list_project_access_members(&self, company_id,
  project_id) -> StoreResult<Vec<ProjectAccessMemberRow>>`
  ORDER BY created_at, id.
- `insert_project_access_member(&self, company_id,
  project_id, subject_type, subject_id) ->
  StoreResult<()>` — `INSERT ... ON CONFLICT
  (project_id, subject_type, subject_id) DO NOTHING`
  (idempotent seeding/future writer; id via `new_id()`,
  created_at via `fmt_time(now())`). NO route this
  phase.

Rationale for YES (contested, pinned): the privacy
overlay (E34-11) is inside upstream's `decide()`
pipeline, not an optional extra. Without the table the
overlay cannot distinguish member from non-member
private projects; the only safe interim (fail-closed
all-private) silently breaks legitimate private
adopt/worker flows. The table+read is small, exact,
and turns the overlay into parity for board + standard
agent. The WRITE path (granting members via API) stays
deferred — rows arrive via seed/future lane only;
empty-table behavior equals upstream empty-table
behavior (fail-closed deny).

### E34-14 — Worker/adopt preload plumbing (snapshot inputs)

`decide()` is pure (E34-1), so callers preload:

- Worker: the DB op's selection phase (phase 2,
  `lib.rs:14574`-area) loads inputs PER SELECTED
  BINDING on the pool (budget ≤10, no cache — simple
  and bounded) and attaches them to
  `WorkerBindingAuth.inputs` (new pub field). Principal
  derivation inside the store op: agent setup ⇒
  ("agent", refresh_agent_id, responsible =
  refresh_user_id unless "local-board"); board setup ⇒
  ("user", refresh_user_id.unwrap_or_default(),
  responsible None); project_id = binding.project_id.
  Loader error propagates (aborts that company's call;
  ticker logs — mirrors selection-failure propagation
  E33-7). The callback stays the unchanged synchronous
  `FnMut(&WorkerBindingAuth) -> Result<(), String>`
  invoked in-tx (E33-4/E33-7 shapes untouched).
- Adopt: the HANDLER preloads once (pool reads,
  E34-17) and passes `&AuthorizationInputs` into the
  store op; the op invokes the authorize callback
  in-tx (E34-18) with that snapshot.

Snapshot age divergence (recorded, precedent =
Phase-33 carried LOW (2) "authorizes on the selection
snapshot, not in-tx setup fields"): membership/grant/
privacy inputs are read BEFORE the per-binding tx /
adopt tx, not re-read inside it. Workspace/project
rows ARE re-read in-tx by the existing op bodies.
Upstream re-reads inside its tx (`:74` decide runs on
the tx database). The window is one op-local preload;
a mid-op revocation lands on the NEXT sweep/adopt.
This is the accepted house shape (policy preload,
E33-6) — pinned loud, not hidden.

## 3. Slice W — worker E33-6 platform arm (pins E34-15, E34-16)

### E34-15 — Closure order, fatal-except, verbatim messages

`authorize_binding` (`skill_source_worker.rs:81-103`)
gains the two platform arms. FINAL order per binding
(first denial wins; messages verbatim):

1. Agent-setup deny (existing rule 1, unchanged):
   `refresh_agent_id.is_some()` ⇒ Err "Choose a GitHub
   connection to authorize this agent-created
   repository." (upstream `:120`).
2. Missing-setup deny (existing rule 2, unchanged):
   `refresh_user_id.is_none() &&
   !refresh_local_trusted` ⇒ Err "Choose a GitHub
   connection to enable automatic updates." (`:108`).
3. **`project:read` re-decide (NEW, E33-6 arm 1)**:
   `decide(stored_setup_actor(auth), ProjectRead,
   Project{company_id: auth.company_id, project_id:
   Some(auth.project_id)}, &auth.inputs)`. Any
   `!allowed` ⇒ Err "Project access changed. Choose an
   authorized GitHub connection to retry." (`:204`
   verbatim body — lane re-verifies the exact string
   in the opened file before landing).
4. **`skill_config:update` re-decide (NEW, E33-6 arm
   2)**: `decide(stored_setup_actor(auth),
   SkillConfigUpdate, Company{company_id:
   auth.company_id}, &auth.inputs)`. If `!allowed` AND
   reason ∉ {`deny_no_grant`, `deny_missing_consent`,
   `deny_missing_grant`} ⇒ Err "Automatic skill
   updates are unavailable for the setup identity."
   (`:140` verbatim). Tolerated reasons FALL THROUGH
   to policy (fatal-except semantics, upstream `:140`
   + route twin `routes/company-skills.ts:251-257`).
5. Policy evaluate (existing rule 3, unchanged):
   board principal over stored refresh user,
   `skills.import` on git locator; denied ⇒ Err
   "Automatic skill updates are denied by company
   policy." (`:143`).

Skipped upstream steps, pinned no-ops/divergences:

- `assertSkill` (`:141`): worker authorize resources
  carry no `skillId` (git locator only, upstream
  `:207`) ⇒ no-op by construction.
- Membership-liveness (`:109-115`) and agent-status
  (`:116-119`) checks inside `skillSourceSetupContext`:
  NOT separately ported. For board setups arm 3
  subsumes the revoked-user case (project:read board
  arm requires active membership) — with the upstream
  importBinding message, since upstream also decides
  project:read before contextFor (`:202-206`) in that
  path. Residual divergence: an INSTANCE-ADMIN stored
  user who is not a company member passes arms 3–4
  (upstream `:109-115` would deny after the decide).
  Recorded loud (§8 D-W2); unblock = liveness pin in a
  follow-up (inputs already carry everything needed).
- Order divergence vs upstream importBinding: upstream
  runs project:read (`:204`) BEFORE the setup-context
  checks (`:108-120`); Rust keeps Phase-33's pinned
  rules 1–2 first (E33-6 closure rules were contracted
  and tested that way; multi-fault message precedence
  differs — e.g. agent setup + revoked responsible
  user: Rust ⇒ agent deny, upstream ⇒ project-access
  changed). Single-fault behavior is identical.
  Recorded loud (§8 D-W1).

This discharges the Phase-33 security MEDIUM: a revoked
setup user (membership suspended/removed, user deleted)
now fails arm 3 on the NEXT sweep and is never linked/
stamped by the unattended ticker.

Module doc at `skill_source_worker.rs:7-20` (BLOCKED
note) is rewritten by the W lane: platform arms landed;
remaining divergences = D-W1/D-W2 + E34-16.

### E34-16 — 403-deactivation DEFERRED (E33-8 shape stands)

Upstream deactivates the binding (`active: false`) when
the import error carries status 403 (`:246-251`) — every
authorize denial above is a 403 upstream. Rust's
callback error is a bare `String` (E33-4) with no status
channel, and Phase 33 pinned the E33-8 error-row shape
(status=error, failure_count+1, next_sync=+5min,
active stays 1) for ALL denials.

PIN: Phase 34 does NOT change the callback type or the
error-row shape. Platform-denied bindings keep the
E33-8 retry shape (re-decided every sweep when due;
never linked while denied — the security property the
MEDIUM requires). DEFERRED LOUD to the standing
worker scan/publish/lease/backoff lane, where callback
error typing lands; exact unblock in §9 R3. A lane MUST
NOT fake deactivation via message-prefix sentinels.

## 4. Slice AD — adopt-route `project:read` gate (pins E34-17..E34-19)

### E34-17 — Pre-tx gate (route handler)

`adopt_project` (`routes_skill_sources.rs:325-347`)
gains, in order:

0. Existing gate unchanged: `require_company_board`
   (None ⇒ 401 `auth.rs:179`; same-company agent ⇒ 403;
   cross-company ⇒ 404 "company {id} not found";
   board ⇒ pass). Upstream's missing-actor forbidden
   (`:56`) is subsumed by the existing 401 (recorded
   house divergence, pre-existing E31-8 — not changed
   here).
1. Workspace read: NEW store op
   `get_project_skill_workspace(company_id,
   workspace_id) -> StoreResult<Option<ProjectSkillRepositoryWorkspaceRow>>`
   (DB lane; reuses the existing row struct +
   workspace⋈project projection of
   `list_project_skill_repository_workspaces`). Missing
   (incl. cross-company) ⇒ `ApiError::not_found("Project
   repository not found")` (upstream `:58` body,
   verbatim — matches the store op's NOT_FOUND).
2. Preload inputs: `load_authorization_inputs(company,
   "user", principal_id, None, Some(project_id))`
   where principal_id = board user_id string (nil-UUID
   for local implicit — loader tolerates, E34-12).
   (Agent actors never reach here — gate 0 refusals;
   the loader's agent arm serves W/future callers.)
3. Pre-tx decide: `decide(http_actor(&actor),
   ProjectRead, Project{company, Some(project_id)},
   &inputs)`; `!allowed` ⇒ same 404 verbatim
   (upstream `:58` mask — denial is indistinguishable
   from missing workspace).
4. Repo derivation `project_skill_repository(...)`:
   None ⇒ same 404 (upstream `:59-60`; the store op
   re-derives in-tx unchanged).

Then the existing store call (step 5 = E34-18 callback
wiring). 202 `{bindingId}` success shape unchanged.

### E34-18 — In-tx gate (store op callback)

Store op signature gains, DB lane:
`adopt_project_skill_source(company_id, workspace_id,
setup, inputs: &AuthorizationInputs, authorize: &mut
(dyn FnMut(&AdoptProjectAuth) -> Result<(), String> +
Send))` with
`pub struct AdoptProjectAuth { pub company_id: Uuid,
pub project_id: Uuid, pub workspace_id: Uuid, pub
repository_url: String, pub tracking_ref:
Option<String> }`.

In-tx position: AFTER the existing in-tx workspace
re-read and repo-compare (`StoreError::Conflict`
"Project repository changed. Reload Sources and try
again." — upstream `:71-72` precedence: conflict beats
in-tx denial), BEFORE the detach/capacity/enqueue body.
Callback `Err(message)` ⇒ drop tx (rollback) and return
`StoreError::NotFound(message)` ⇒ handler answers 404
with that message (`error.rs:77`).

Handler closure: `decide(http_actor(&actor),
ProjectRead, Project{inputs_company, Some(auth.
project_id)}, inputs)`; denied ⇒
`Err("Project repository not found")` (upstream `:74`
verbatim). Allowed ⇒ Ok.

Snapshot honesty (E34-14 applies): the in-tx decide
consumes the handler-preloaded inputs; it does NOT
re-read membership/grants/privacy inside the tx
(upstream `:74` runs on the tx database). Its retained
value this phase: upstream-faithful ORDER (conflict
precedence, denial-after-lock shape) and a pure-decide
checkpoint that becomes a fresh read the moment a
loader-on-executor exists. Recorded loud (§8 D-A1);
lane MUST NOT claim in-tx freshness in comments/tests.
Consequence: with one shared snapshot, handler-level
in-tx denial after a passed pre-decide is unreachable
(same inputs/project) — the arm is exercised at the
store-op level (deny closure ⇒ NotFound + no binding)
and by pure-decide tests, pinned in E34-23.

### E34-19 — `skills.import` authorize NOT wired at adopt

Upstream runs the passed `authorize('skills.import',
git locator)` between the two decides (`:61`), which
in the route is `assertCanMutateCompanySkills`
(`routes/company-skills.ts:232-275,365,382`):
skill_config fatal-except + company policy evaluate.
Rust adopt has NEVER wired policy evaluate (recorded
divergence E31-8,
`docs/plans/2026-12-09-phase33-contract.md` §13
standing; `routes_skill_sources.rs:7-9` header).

PIN: AD wires ONLY the two `project:read` decides.
The `skills.import` policy evaluate and the
skill_config fatal-except at adopt stay deferred loud
— now unblocked substrate-wise (E34-8/E34-15 shapes
exist), so the follow-up is a wiring slice, not a
substrate slice (§9 R4). The AD lane updates the
`routes_skill_sources.rs` header divergence note to
say exactly this.

### E34-20 — `decideReads`: DEFERRED loud

Batch `decideReads` (`authorization.ts:989-992`) and
its skill-access consumers (`skill-access.ts:24-47`:
projectIds/visibleSourceIds/condition) are NOT in
Phase 34. R-D1 evidence: a batch wrapper over this
substrate is mechanically trivial for OPEN projects
now that E34-13 lands the table, but the consumers are
the Rust visibility divs (company-scope-only source
lists `lib.rs:13816-13862`, actor-blind provenance
gate `routes_skills.rs:2848-2853`, always-invisible
projects-scope fail-closed) — a skill-access port
slice of its own. Wrapping decide() without consumers
ships dead code and invites a false parity claim.
DEFERRED with exact unblock (§9 R5): skill-access
visibility slice opens when `decideReads` + consumers
land together. The `projectSkillRepositories`
per-project decide-skip (`skill-source-sync.ts:42-44`)
and `refreshSource` dual-authorize (`:303-321`) ride
that same slice.

### E34-21 — Instance-admin source divergence (pinned)

Upstream `readInstanceAdmin` reads `instance_user_roles`
(role=instance_admin) (`authorization.ts:795-801`).
Rust has no such table; the equivalent fact is
`"user".is_instance_admin` INTEGER (migration 0002,
multi-admin since 0035 dropped the one-admin index).
Tranche mapping: `inputs.is_instance_admin` ← that
column (E34-12); `decide` ORs actor flag with inputs
flag (E34-4 step 2) — for session actors both are the
same read; for board-key actors the inputs flag
supplies the DB lookup the extractor doesn't do;
`ignore_instance_admin` (responsible re-decide)
suppresses both, upstream `:2897`-area semantics.
Sources `mcp_oauth`/`cloud_tenant`/`cloud_control`
(upstream carve-outs at `:2157-2160`) do not exist in
Rust `BoardSource` — no-op, nothing to map.

### E34-22 — Agent key-scope / low-trust arms: ABSENT (deferred)

Upstream pre-arms deny/bound `project:read` +
`skill_config:update` for task_bridge / skill_test key
scopes (`authorization.ts:1665-1671`, `:1736-1743`) and
low-trust boundaries (`:1502-1512`: project ancestry +
heartbeat-run reads `:1325-1344`). Rust `Actor` cannot
express any of these (no keyScope field, no trust
inputs — `auth.rs:102-116`). Tranche: standard agent
arms only (E34-7). INERT this phase (worker agent
setups denied at W step 1 before any agent decide
matters... note arm 3 runs AFTER step 1 in Rust order;
adopt agents refused at gate 0) — but the deferral is
recorded loud (§8 D-A2) because the first future
agent-facing caller MUST NOT inherit silent standard
arms. Unblock: Actor keyScope/trust extension lane
(§9 R6).

## 5. Lane assignments + file ownership (disjoint, sequential gates)

Order: **DB lane alone first** (migration + ops +
signature plumbing; the phase31/32 store-test callers
update mechanically inside this lane so the tree stays
green), **then A lane** (depends on DB types), **then
W ∥ AD in parallel** (disjoint files; both depend on
A's API). No lane touches another lane's files.

| Lane | Owns (create/edit) | Must NOT touch |
|---|---|---|
| DB | `migrations/0053_project_access_members.sql` (new); `crates/paperclip-db/src/lib.rs` (E34-12 structs+loader, E34-13 ops, E34-14 worker preload + `WorkerBindingAuth.inputs`, E34-18 adopt signature+callback+`AdoptProjectAuth`, `get_project_skill_workspace`); `tests/phase34_store.rs` (new); mechanical caller updates in `tests/phase31_store.rs` + `tests/phase32_store.rs` (adopt closure + `AuthorizationInputs::default()`) | server crate |
| A | `crates/paperclip-server/src/services/authorization.rs` (new: E34-1..E34-11, conversions E34-2, in-module tests E34-23); `services/mod.rs` (+1 line) | `skill_source_worker.rs`, `routes_skill_sources.rs`, db crate |
| W | `crates/paperclip-server/src/services/skill_source_worker.rs` (E34-15 closure + doc rewrite + in-module tests) | routes, db crate, `authorization.rs` |
| AD | `crates/paperclip-server/src/routes_skill_sources.rs` (E34-17 handler + E34-18 closure + header note); `crates/paperclip-server/tests/routes_skill_sources.rs` | worker, db crate, `authorization.rs` |

Gates between lanes: DB lands green (db tests incl.
new phase34_store) → A lands green (API frozen as
E34-1/E34-2/E34-3) → W and AD land independently.
Contradiction against an opened body at any lane ⇒
stop, name it, coordinator amendment first (Phase-32
§11 protocol stands, per Phase-33 contract `:753-755`).

### E34-23 — Test plan per slice

All fixtures fake; in-memory SQLite only
(`Store::connect_memory()`); no ports, no network.
Harness precedents: worker in-module
(`skill_source_worker.rs:123-227`), routes harness
(`tests/routes_skill_sources.rs:49-176` oneshot +
loopback ConnectInfo), DB store tests
(`tests/phase31_store.rs`/`phase32_store.rs`).

**A lane (pure decide, literal `AuthorizationInputs`,
no DB):** board local_implicit allow both actions with
empty inputs; instance_admin via flag, via inputs flag,
and suppressed by ignore flag; board project:read
viewer-active allow / suspended deny_missing_membership
/ missing deny; skill_config tri-state matrix —
direct unscoped allow_direct_change+echo; suggest-only
deny_missing_consent+echo; neither deny_no_grant;
non-member deny_missing_membership propagation;
scope pins: `{}` allow, unknown-key-only allow,
`{"projectId":"x"}` deny_scope, `{"allow":
["project:x"]}` deny_scope, `{"userIds":[]}` allow,
`{"provider":"x"}` deny_scope; ordering pin
direct-deny_scope + suggest-allowed ⇒
deny_missing_consent; agent arm: same-company allow,
cross-company deny_company_boundary, missing-agent-row
deny_company_boundary; responsible: skill exception
(direct grant + active non-viewer responsible, no
responsible grants) allow; viewer responsible ⇒
RESPONSIBLE_USER_UNAUTHORIZED deny_no_grant + plain
explanation "The person this agent acts for does not
have permission to change skills."; project:read with
responsible missing ⇒ RESPONSIBLE_USER_UNAVAILABLE +
verbatim explanation; no on_behalf_of ⇒ base stands;
privacy: board private+row allow / private-no-row
deny_project_private / open-no-row allow /
missing-project (visibility None) allow stands /
instance-admin private-no-row allow (skip); agent
delegate: private own-row + responsible active +
delegate-row allow; responsible inactive ⇒ deny even
on OPEN project; None actor deny_unauthenticated.

**DB lane (`tests/phase34_store.rs`):** migration
roundtrip via connect_memory; insert+list order;
duplicate insert idempotent (count stays 1);
subject_type CHECK rejects 'group'; cascade: deleting
the project row removes member rows (lane verifies FK
pragma state of `connect_memory` first — contradiction
⇒ stop-and-amend, do not silently drop the assertion);
loader matrix — seeded user+active membership+grants
fields; non-UUID principal ⇒ empty/false, no error;
agent principal ⇒ agent_company_id (+responsible
snapshot when passed); project in-company ⇒ visibility
+ subjects, cross-company ⇒ None/empty;
`get_project_skill_workspace` hit / miss /
cross-company miss; worker preload: seeded member
binding processed under a capturing closure ⇒
`auth.inputs.membership` is Some(active); adopt
callback: deny closure ⇒ `StoreError::NotFound`
verbatim + zero binding rows; allow closure ⇒ binding
created (plus the mechanical phase31/32 updates stay
green).

**W lane (in-module, existing 5 tests UNCHANGED in
expectation)** — the existing `board_setup()` fixture
(user "board-user-1" + `local_trusted: true`) now
decides via `allow_local_board` at both arms, so
pause/budget/policy-deny/policy-flip results are
bit-identical. New tests use `local_trusted: false`
with REAL seeded users (`create_user` +
`ensure_membership` + raw status UPDATE for revoked):
revoked member ⇒ tick 0, error row
"Project access changed. Choose an authorized GitHub
connection to retry.", active stays 1 (E34-16 pin);
seeded user without membership ⇒ same; viewer member,
open project, no grants, allow policy ⇒ links
(tolerated deny_no_grant falls through); member with
`skills:create` grant scoped `{"projectId":"…"}` ⇒
"Automatic skill updates are unavailable for the setup
identity."; private project: member-not-in-access ⇒
project-access-changed, then `insert_project_access_member`
⇒ links next sweep; instance-admin non-member setup
⇒ links (D-W2 behavior pinned by test, with comment).

**AD lane (`tests/routes_skill_sources.rs`):** existing
adopt/gates tests unchanged in expectation (harness
board session user is an active member; projects
default open ⇒ pre-decide allows). New: private
project + member board, no access row ⇒ 404
"Project repository not found" + no binding/activity;
+ access row inserted via store op ⇒ 202; cross-company
board ⇒ pre-existing 404 "company {id} not found"
(gate 0, unchanged); agent ⇒ 403 (unchanged gates
test). In-tx arm covered at DB lane (E34-18 consequence
note) — AD lane MUST NOT write a racy mid-tx-revocation
test against the snapshot design.

### E34-24 — Counts

No new routes, no new ops: catalog stays exact 285
paths / 370 ops (recount at close-out). Test
enumeration = 1363 + lanes' new tests; coordinator
recounts exact at close-out (format per Phase-33
§13). Zero dependency changes.

## 6. Substrates inventory (what already exists vs what lands)

Already in Rust, reused as-is: `find_membership`
(active-filter in decide layer), `list_principal_grants`,
`get_user`, `get_agent`, `get_project`,
`ensure_membership`, `set_principal_grants`,
`project_skill_repository` pure derivation, worker
callback shape, adopt op body (detach/capacity/upsert/
activity), `StoreError::NotFound` → 404 mapping.
New: 0053 table, access-member ops, inputs loader,
workspace single-read, worker preload, adopt callback
plumbing, `services/authorization.rs` decide().

## 7. (reserved — pins E34-1..E34-24 above are exhaustive)

## 8. Non-goals / deferrals register (loud divergences)

- **D-W1** Worker multi-fault precedence (E34-15):
  Rust rules 1–2 before platform arms; upstream
  importBinding decides project:read first. Single-
  fault identical.
- **D-W2** Instance-admin non-member stored setup:
  Rust processes it (arms allow); upstream
  `skillSourceSetupContext:109-115` liveness would
  deny. Also `:116-119` agent-status liveness not
  ported (moot while W step 1 denies all agent
  setups). Unblock §9 R7.
- **D-A1** Adopt/worker inputs are snapshots, not
  in-tx re-reads (E34-14/E34-18).
- **D-A2** Agent key-scope/low-trust arms absent
  (E34-22); authorizing-user intersection absent
  (E34-9); shadow/off privacy + responsible-shadow env
  modes absent (enforce-only = upstream default).
- **D-A3** Adopt `skills.import` policy + skill_config
  fatal-except not wired (E34-19, stands from E31-8).
- **D-A4** Instance-admin DB source is the user column,
  not `instance_user_roles` (E34-21).
- **D-A5** `decideReads` + skill-access visibility
  family deferred (E34-20): Rust skill lists stay
  company-scope/actor-blind (Phase-27/31 bounds stand);
  projects-scope sources stay fail-closed invisible.
- Worker 403-deactivation deferred (E34-16); worker
  scan/publish/lease/backoff + coordinator semantics
  remain standing deferrals (unchanged from Phase 33).
- Connection CRUD/routes/grants, Blockers A–D, D1, D6,
  OAuth-AS, PG proof (now incl. 0053): standing,
  unchanged.

## 9. Blocked / unresolved register (exact missing facts)

- **R1** Upstream `decideBase` none-actor arm body not
  opened; tranche pins deny_unauthenticated /
  "Authentication required." INERT (W steps 1–2 and AD
  gate 0 precede decide; `http_actor(None)` ⇒ None
  only from future callers). Unblock: open the arm
  when a caller can pass None.
- **R2** Authorizing intersection (E34-9): missing fact
  = a Rust `Actor` authorizing-user field with
  extractor provenance (which credential/run claims
  may set it). Until then the intersection + its
  privacy AND-ing stay absent.
- **R3** 403-deactivation (E34-16): missing fact =
  callback error typing (`String` → message+deactivate
  or status) — owned by the scan/backoff lane; also
  re-decides E33-8 test expectations there.
- **R4** Adopt authorize wiring (E34-19): substrate now
  exists; missing piece = route-level
  `assertCanMutateCompanySkills` port (guards + fatal-
  except + policy evaluate over HTTP actor, incl.
  agent-principal resolution `resolveAgentPrincipal`
  upstream `:125` — Rust has no equivalent yet).
- **R5** `decideReads` (E34-20): missing piece = the
  skill-access consumer port (visibility condition
  over lists/detail/assert/activity) + `mcp-skills`
  twin (`routes/mcp-skills.ts:42-45`) disposition.
- **R6** Key-scope/low-trust (E34-22): missing facts =
  Rust `Actor` keyScope + trust-boundary inputs
  (executionWorkspacePolicy ancestry, heartbeat-run
  resolution bodies upstream `:1325-1512` not opened
  beyond arm heads).
- **R7** Setup liveness (D-W2): facts known, code
  trivial from preloaded inputs; deferred only to keep
  W's diff to the E33-6 arm. Missing piece = a pin
  choosing message precedence vs arm 3 for the
  instance-admin-only reachable case.
- **R8** Requested-scope `scopeAllows` (E34-5/E34-6):
  missing fact = any Rust caller passing a requested
  scope (incl. `consentedChange`); subtree hierarchy
  loader likewise. Revisit when R4 lands a caller
  that needs it.
- All other contested decisions are pinned above
  (E34-1..E34-24); none is left to lane discretion.
  Contradiction found by a lane against an opened body
  ⇒ stop, name it, coordinator amendment first
  (Phase-32 §11 protocol stands).

## 13. Close-out dispositions (coordinator, 0.1.36)

- **E34-5/E34-23 AMENDED + RATIFIED (coordinator):** the
  contract's unscoped-`scopeAllows` reduction misread
  upstream `authorization.ts:500-501` (any non-empty grant
  scope denies when requested scope is absent). Correctness
  raised 2 BLOCKERs; gap-fix flipped code + pins
  (deny_scope fatal at the worker arm), mutation-checked.
  The upstream body governs; amendment ratified here.
- **A PASS as bounded (E34-1..E34-14, E34-21).** Pure sync
  `decide()` (project:read + skill_config:update) over
  DB-preloaded `AuthorizationInputs`; board arms
  (local/instance/member/protected tri-state), agent arms,
  responsible intersection with skill exception, privacy
  overlay. Migration 0053 exact DDL; loader, access-member
  ops, workspace getter landed. Ledger bumps beyond the
  contract-listed files (phase13/19/27/store.rs) RATIFIED
  — same mechanical class, each forced by 0053
  registration. E34-12 direct visibility select (domain
  Project has no visibility field) RATIFIED as
  behavior-identical.
- **W PASS with D-W2 carve-out (E34-15/E34-16).** Worker
  closure order agent→missing→project:read→skill_config
  fatal-except→policy with verbatim messages; Phase-33
  security MEDIUM discharged for ordinary revoked/
  suspended/non-member stored users. Residual MEDIUM
  D-W2 accepted loud: instance-admin stored setup passes
  without membership and skips privacy (upstream-parity
  arm order; bounds verified, worker pin test stands).
  403-deactivation stays deferred (E34-16).
- **AD PASS (E34-17..E34-19).** Pre-tx workspace read →
  preload → decide deny = masked 404; in-tx callback
  after repo-conflict check. `skills.import` evaluate at
  adopt NOT wired (E34-19/E31-8 stand).
- **decideReads DEFERRED loud (E34-20)** — consumers
  (skill-access visibility port) absent; substrate now
  exists for the follow-up slice.
- **Reviews:** security no BLOCKER, D-W2 MEDIUM accepted
  above + agent-privacy MEDIUM FIXED by gap-fix (tests
  added, both mutants killed; code already matched
  upstream :643-664); correctness 2 BLOCKERs FIXED
  (E34-5 amendment above). Gap-fix ran (unlike Phase 33)
  and edited only `authorization.rs`.
- **Carried LOWs loud (5):** (1) board arms never verify
  user existence (deleted-user latent pass; no delete op
  exists today — verify in loader before one lands).
  (2) Privacy gate fail-open when visibility is None
  (upstream-pinned; current callers safe). (3) Adopt
  in-tx arm nil freshness + pre-tx `project_id` (no
  workspace project-update op exists). (4) Worker
  snapshot window D-A1 (mid-sweep revocation links once,
  denied next sweep). (5) Scope families beyond pinned
  six untested (agent:/subtree:/targetAgent).
- **Coordinator gates (0.1.36):** fmt clean; enumeration
  exactly 1395; full workspace 1395 passed / 0 failed;
  clippy clean; audit 1 allowed chrono; catalog
  unchanged 285/370 exact; both smokes PASS; scenarios
  10/10. Disk note: first suite attempt died at 0 free
  (exit 101, 616 passed / 0 failed before the linker
  starved); pre-gate `cargo clean` freed 35G and the
  rerun went fully green. Standing lesson: coordinator
  `cargo clean` BEFORE gates whenever free disk < 30G.
- Standing: D-W2 + user-existence loader check,
  decideReads consumers slice, authorizing-user
  intersection (E34-9), keyScope/low-trust arms
  (E34-22), 403-deactivation (E34-16), connection
  CRUD/routes/grants, worker scan/publish/lease/
  backoff, Blockers A–D, D1, D6, OAuth-AS, PG proof
  0006–0053.
