# W3-01 — GitHub sign-in and core connection grants (contract slices 1+2)

Governing contract: `docs/plans/2026-12-14-github-sign-in-contract.md` (approved 2026-12-14). This slice builds contract **slices 1 (connect) + 2 (manage)** only. Slice 3 (renewal lease) and slice 4 (use) belong to W3-10; expiry/lease columns land here, no renewal logic. Research: W3-01 workflow (6 primaries + critic + synthesis; prior-1 notes part unreadable on disk, inline summary used, synthesis independently verified).

## Frozen decisions

- **Contract wins over upstream TS** on every conflict (divergence list below). Upstream mirrors only where the contract is silent.
- **People-only**: session-source Board only (`browser_user_id()` Some). Agent, BoardKey, LocalImplicit, anon refused (403 mutations / masked 404 GETs). LocalImplicit has no DB session and cannot start/finish/remove. Viewers + inactive members refused on mutations (403).
- **Administrator** = instance_admin OR active membership role owner/admin. (`tools:manage_connections` upstream manager path omitted — no Rust equivalent established; recorded divergence D-MGR.)
- **Migration 0090**: `tool_oauth_states` (state_hash PK = SHA-256 hex of 32 random bytes, company_id FK, connection_id, code_verifier_enc, client_id, redirect_uri, credential_policy snapshot, created_by_user_id, session_id, subject_user_id NULL=org, expires_at, created_at; FK(company,connection) → tool_connections; indexes (company,connection), (company,created_by,expires_at), (expires_at)) + `connection_grants` ADD `access_token_expires_at, refresh_token_expires_at, refreshed_at, refresh_lease_id, refresh_lease_expires_at` (all nullable TEXT). Update `ConnectionGrantRow` + `CONNECTION_GRANT_COLUMNS` in the same step. Latest before: 0089.
- **Config**: add `PAPERCLIP_GITHUB_WEB_BASE_URL` (default `https://github.com`, https-only except loopback) + `PAPERCLIP_GITHUB_WEB_BASE_URL` set-detection for the API-host 422 rule (API base host set to non-`github.com` while web unset → start 422). Detect API host by parsing the configured API base URL, never substring.
- **Callback address**: reuse `routes_cimd::resolve_base` + `CALLBACK_PATH` (widen to `pub(crate)`), loud 422 when unresolvable, never guessed from non-loopback headers. Callback route exempt from `require_auth` (live-events precedent) with handler self-auth; always answers 303 (never JSON/401 on the return path) with `Cache-Control: no-store`, `Referrer-Policy: no-referrer`, `Location: /apps/{connectionId}/permissions?oauth=connected|failed&code=<fixed>`. Add `state` to log redaction keys. Read only `state`/`code`/`error` query params (never `error_description`).
- **Session binding**: re-resolve per handler (`session_token_from_headers` + `sha256_hex` + `get_session_user`); store session row id at start; callback requires same user AND same session, mismatch does not consume. Actor unchanged.
- **GitHub HTTP**: reuse `AppState.skill_scan_shared.client` (30s, no redirects). New bounded helper: read body on ALL statuses (cap 1 MiB), JSON `error` field = failure under any status incl. 200, 3xx = failure, transport/timeout/oversize = failure; map codes to fixed house texts, never echo descriptions. Exchange = `POST {webBase}/login/oauth/access_token` form `client_id, client_secret, code, redirect_uri, code_verifier`, `Accept: application/json`. `/user` = `GET {apiBase}/user` Bearer, validate `id > 0` and login `^[A-Za-z0-9-]{1,39}$`. Revoke = `DELETE {webBase}/applications/{clientId}/token` Basic base64(clientId:secret), JSON `{access_token}`, expect 204, never `/grant`.
- **Storage**:
  - Client secret: company secret named `tool_oauth:{connectionId}:oauth.client_secret`, binding `sync_secret_refs_for_target(tool_connection, config_path=oauth.client_secret, replace_all=false)`. Client id in `config.oauth.clientId` (merge preserving other keys). Secret never in config.
  - Personal: user-secret definitions `tool_oauth.{connectionId}.oauth.access_token` / `.oauth.refresh_token` (get-or-create), declarations via `sync_user_secret_declarations_for_target` (`oauth.access_token`, `oauth.refresh_token`) so `resolve_grant_reader` passes; refresh secret stored only when present (else keep existing ref). Org: company secrets at same paths referenced from the default grant's `credential_secret_refs`.
  - `provider_tenant` JSON merge `github = {id: string, login: string}` preserving other keys.
- **Activity in-tx**: widen `log_activity_on` to `pub(crate)` (db) so step-6/revoke/audience transactions write activity atomically.

## Routes

### A. `PUT /api/tool-connections/{id}/oauth-client` {clientId, clientSecret}
Order: session-board (403) → admin (403) → connection visible (404-mask) → GitHub provider + `auth_kind=oauth` (422) → callback resolvable (422, before writes) → body non-empty strings (422). One tx: encrypt + create/rotate client secret + binding; merge `config.oauth.clientId`; clientId changed ⇒ all grants `needs_reauthorization` same tx; secret-only keeps grants. 200 `{clientId, callbackAddress, secretStored: true}`.

### B. `POST /api/tools/oauth/{connectionId}/start` {asCurrentUser?}
Order: session-board (403) → visible (404-mask) → active non-viewer (403) → policy: `per_user` requires `asCurrentUser=true` (422) subject=self; `shared` requires admin (403) and `asCurrentUser!=true` (422), subject=NULL; other policies 422 → enabled + not archived (409) → GitHub + oauth (422) → clientId + secret configured (422) → API-host/web-base rule (422) → redirect resolvable (422). Effects: delete expired attempts for (company, starter); open ≥ 10 → 429; insert state row (hash, encrypted verifier, snapshots, session id, expires +10m). 200 `{authorizationUrl, expiresAt}` with verbatim params `client_id, redirect_uri, state, code_challenge (43ch), code_challenge_method=S256, scope=offline_access, prompt=select_account`.

### C. `GET /api/tools/oauth/callback` (always 303)
1. Hash-load attempt; missing/expired/used → identical 303 `oauth=failed&code=failed`, no company info.
2. Same user + same session else same 303, NOT consumed (no cookie → same 303).
3. Rights recheck: membership/role for stored policy, enabled/not archived, clientId == snapshot, policy == snapshot; else same 303, NOT consumed. `error` param (after 1–2) → step-4 delete then 303 `code=denied`; missing `code` = refusal.
4. Delete attempt in tx; rows != 1 → 303 failed (concurrent double-callback: exactly one proceeds).
5. Exchange outside tx (error field any status = failure); then `GET /user` validation. Expiries optional-null.
6. One tx: recheck 3; ensure definitions/declarations; store/rotate token secrets; upsert grant REUSING row incl. revoked (personal unique (connection, subject); org default grant), status=active, revoked*=NULL, provider_tenant.github merged, expiry cols, refreshed_at=now, lease NULL; if existing `github.id` != new id → abort tx, revoke new token best-effort, 303 `code=different_account`; connection active+enabled; activity in tx. Any step-6 failure → rollback + revoke new token best-effort + 303 failed.

### D. `GET /api/tool-connections/{id}/grants`
Session-board → visible (404-mask; inactive 404) → filter: org grants to all members; user grants own unless admin; agent grants admin-only. Narrow projection `{id, kind, login, status, accessTokenExpiresAt, refreshTokenExpiresAt, createdByUserId, isDefault, updatedAt, capabilities:{canRevoke, canEditAudience}}` (login from `provider_tenant.github.login`, null when absent). NEVER secret ids/raw tenant. Envelope `{connectionId, grants, currentUserId, canConfigure, canViewOtherPersonalIdentities, members}`; `members` = default org grant audience only when canConfigure else `[]`.

### E. `PUT /api/tool-connections/{id}/grants/{grantId}/members` {memberUserIds[]}
Session-board → active non-viewer (403) → visible (404) → grant exists (404) → org-kind only (400) → admin or grant creator (403). Strict list, dedup/trim, max 1000 (422). Every id must be an active member else 422 `audience_member_not_in_company` + `unknownUserIds`. Empty: if current audience contains inactive members → 409 `audience_widening_blocked`; else delete all rows (everyone). Non-empty: tx-replace audience. Activity `grant_audience_replaced` in tx. 200 `{grant, members, everyone}` (`everyone:true` when empty).

### F. `DELETE /api/tool-connections/{id}/grants/{grantId}`
Session-board → active non-viewer (403) → visible (404-mask) → grant exists (404) → subject OR creator OR admin (403). Pre-tx decrypt access token + client secret in memory. One tx: grant revoked (is_default=0, revoked_at/by, lease cols NULL, `credential_secret_refs=[]`); delete token secrets unless referenced by another active grant/connection binding (fail-closed retain); activity in tx. Tx failure → 500, GitHub NOT called. Post-commit best-effort GitHub revoke. 200 `{grant, githubRevoked: bool}`.

### Removal hooks
Connection removal (existing DELETE handler path): same tx revokes all grants + secrets (retain-guard) + lease clear + discard oauth states, then archive; post-tx GitHub revoke per token. Member removal (where the house removes company members): owned user grants revoked + secrets deleted + post-tx revoke; audience rows deleted EXCEPT sole-audience marker rows on active org grants retained fail-closed. (Wire only into house removal paths that exist; record any path not wired.)

## Steps (each ends with its check)

- **S1** Migration 0090 + row/column updates + oauth-state store CRUD (insert/get/delete-expired/count-open/delete-returning-count) + grant write ops used later (mark needs_reauthorization, replace audience, revoke tx helpers as plain store fns). Check: fresh migrate + round-trip store test.
- **S2** Substrate: config web-base + validator, `routes_cimd` widening, `state` log redaction, `log_activity_on` widening, session re-resolution helper, callback auth-exempt entry. Check: config unit cases, cimd tests unchanged, redaction test.
- **S3** GitHub HTTP helper (exchange/user/revoke, bounded all-status reader) + loopback fake GitHub test server in tests. Check: expiries both/absent, 200+error fails, oversized fails, redirect fails, /user validation, revoke shape spy.
- **S4** Route A. Check: admin 200 encrypted/no-plaintext, 403/422 matrix, callback-422 zero writes, clientId-change needs_reauth vs secret-only keeps.
- **S5** Route B. Check: 403s (viewer/agent/key), per_user own, shared admin-only, other-policy 422, no-client 422, archived 409, 11th attempt 429, expired sweep, hash-only storage, verbatim authorize params.
- **S6** Callback steps 1–5. Check: identical 303 for missing/expired/used + headers, wrong session not consumed, rights-removed → exchange spy not called, `error` param deletes, concurrent callbacks exactly one exchange.
- **S7** Callback step 6 store. Check: personal vs org storage shapes, reuse-row after revoke, different-account revoke, save-fail revoke (force tx failure), no secret in response/activity.
- **S8** Route D. Check: visibility matrix, other-company 404, body scan contains no secret ids.
- **S9** Route E. Check: empty→everyone:true, 400 non-org, 422 unknown ids, 409 widening-blocked, 403 other member.
- **S10** Route F. Check: secrets gone, lease NULL, revoke-after-commit spy, GitHub 500 → `githubRevoked:false`, tx-fail → no GitHub call, 403/404s.
- **S11** Removal hooks. Check: connection removal counts (grants revoked, secrets, states discarded); member-removal sole-audience retention.
- **S12** Close-out: fmt, clippy db+server, regressions (tool_connections, cimd, read_views, secrets), ledger bump in phase13 (len 90), commit/push/CI.

## Recorded divergences

D-MGR (role-only admin; upstream `tools:manage_connections` omitted), D-303 (always-303 vs upstream JSON/interstitial), D-STATE (hashed state + encrypted verifier vs plaintext), D-COLS (expiry/lease columns vs JSON CAS), D-SESS (same-session enforced for per-user too; upstream user-only), D-REVOKE (GitHub revoke + secret deletion on DELETE/failures; absent upstream), D-GETPROJ (narrow projection; upstream leaks credentialSecretRefs), D-EVERYONE (explicit `everyone` flag; upstream `[]` only), D-CAP (10-attempt cap; absent upstream), D-WEBBASE (env + 422 rule; absent upstream), D-CLIENTCHG (needs_reauthorization on clientId change; absent upstream), D-SELBIND (`select_binding` substring hazard + shared-arm oauth refusal deferred to slice 4/W3-10), D-NOPERSU-creds (no per-user client_secret fallback copy), D-AUDERR (house `{error}` envelope only; upstream `audience_member_not_in_company` code + `unknownUserIds` not echoed), D-MEMBER-REVOKE (member-removal GitHub-side revocation not wired at the handler — local revoke + secret deletion in-tx only; connection-removal revocation IS wired post-commit), D-TX (Route A secret write commits in its own store transactions before the config merge; idempotent on retry).

Evidence gaps carried (non-blocking): managementGuard body unopened (contract people-only enforced explicitly in Rust regardless); discovery endpoint derivation unopened (contract fixes github.com URLs directly); remote-http size cap unlocated upstream (contract cap implemented house-side).
