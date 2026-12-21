# W3-03 — Agent permission grants

Plan: frozen from the W3-03 research workflow (8 primaries + critic + synthesis; critic corrections C1–C6 adopted). TS: `server/src/routes/agent-permission-grants.ts` (72 lines, one PATCH route, no GET), schema `packages/shared/src/validators/access.ts:107`. No migration (`principal_permission_grants` exists, 0035). Latest migration stays 0091.

## Frozen decisions

- **OD-1 boardMutationGuard:** not ported (no house global origin guard; W3-04 clone precedent). Divergence D1.
- **OD-2 store fidelity:** NEW single-key tx op `set_agent_permission_grant` (upsert scope-NULL / delete + `agent.permission_grant_updated` audit in ONE tx). `set_principal_grants` is replace-all + self-committing (critic C1/C2) — not reusable.
- **OD-3 create-path membership:** out of scope. Directly-created Rust agents have no `company_memberships` agent row (TS writes one at create, `agents.ts:1462-1476`), so enable 409s for them in Rust where TS succeeds. Recorded divergence D6 + named follow-up (run-identity step-1 completion slice). Tests seed membership.
- **OD-4 error fidelity:** TS verbatim route messages (`Missing permission: users:manage_permissions`, `Agent not found`, `Agent ID must be a UUID`, both 409 strings); statuses pinned by TS tests, messages code-derived.
- **OD-5 gate bundle:** house `permission_held` (instance-admin/local-implicit bypass, role-default, explicit null-scope rows; scoped-only holders denied — divergence D5).
- **OD-6 stamps:** `grantedByUserId` = board user id or NULL (`routes_access::board_user_id` Option vehicle, never "local-board"); audit actorId = user id or `"board"`.
- **OD-7 placement:** dedicated module `routes_agent_permission_grants.rs` cloned from `routes_agent_interactions.rs` (pub mod + merge + OpenAPI catalog tuple).
- **OD-8 step-1 gate:** proceed; core readers exist, conversation-comments/secret low-trust readers untraced (recorded).

## Route contract — `PATCH /api/agents/{id}/permission-grants`

Order (TS): validate → authenticated/board → UUID → load+fence → company access → `users:manage_permissions` → tx.

1. **Validate first** (before auth): strict body `{permissionKey: enum23, enabled: bool}`; unknown keys, invalid key, wrong types, missing fields → 400 `Validation error`.
2. `require_board`: None → 401; Agent → 403.
3. UUID shape (v1–5 + house v7 acceptance, interactions-clone helper) else 400 `Agent ID must be a UUID`.
4. Load agent (`get_agent_interaction_state`); missing → 404 `Agent not found`; `require_company` masked to same 404.
5. `permission_held(users:manage_permissions)` (local-implicit/instance-admin inside) else 403 `Missing permission: users:manage_permissions`.
6. Store tx op `set_agent_permission_grant(company, agent, key, enabled, granted_by, actor_stamp, now)`:
   - Re-read agent in company (missing → `AgentNotFound` → 404 same text).
   - Enable only: status `pending_approval|terminated` → 409 `Cannot grant permissions to an unapproved or terminated agent`; membership (`principal_type='agent'`) missing/non-active → 409 `Agent company membership is not active`.
   - Enable: upsert `(company,'agent',agent,key)` scope NULL, `granted_by_user_id`, `updated_at=now` (created_at preserved on conflict).
   - Disable: delete that one row (missing row no-op; no status/membership checks).
   - Audit same tx: `agent.permission_grant_updated`, entity `agent`, details `{permissionKey, enabled}`, actor stamp per OD-6.
7. 200 `{agentId, companyId, permissionKey, enabled}`.

No clamp (member-grants semantics do not apply — D5 covers scoped-only gate denial). No GET.

## Steps

- **S1** DB op + outcome enum. Check: db tests — enable preserves other-key scoped row; same-key scoped row overwritten scope-NULL; disable missing no-op; enable on terminated → outcome; missing membership → outcome; audit row written in tx.
- **S2** Module + registration (pub mod, merge, catalog tuple). Check: compiles; route in inventory.
- **S3** Handler gates in TS order. Check: status matrix tests — invalid key 400, extra field 400, none 401, agent 403, bad uuid 400, missing agent 404, foreign company 404, no-permission member 403 verbatim, viewer 403.
- **S4** Tx path via op. Check: happy enable 200 exact body; scope/preservation pins; disable 200 then grant gone; disable on terminated agent succeeds; pending_approval enable 409; suspended/no membership enable 409; audit rows x2 with details; concurrent identical PATCHes → 1 row.
- **S5** Close-out: fmt, clippy, regressions (routes_access lane? module filter `routes_agent_permission_grants`; interactions lane), CI lane add, commit/push/CI.

## Divergences

D1 boardMutationGuard absent · D2 (resolved by OD-2 new op; replace-all vehicle rejected) · D3 gate message TS-verbatim via bool helper (house member routes keep `Permission denied`) · D4 id 400 (TS) not 404 (routes_core path_uuid) · D5 scoped-only permission holders denied by house bundle; no actor-held clamp on the toggle · D6 create-path agent membership gap (follow-up slice) · D7 agent-actor 403 body lacks TS `board_access_required` code/remediation (house envelope `{error}` only).
