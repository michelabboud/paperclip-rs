# W3-28 — Public MCP assistant OAuth and connections (personal mode)

Research: 12-angle workflow + critic (2026-12-21). TS owners:
`server/src/routes/public-mcp.ts`, `server/src/services/public-mcp/oauth.ts`
(+ discovery.ts/setup.ts/client-metadata.ts), `packages/db/src/schema/public_mcp.ts`,
`packages/shared/src/public-mcp.ts` + `mcp-setup.ts`.

## Scope decision (D1)

Personal assistant mode only. Deferred loudly as W3-28b/c:
Dot agent mode (`/mcp/runner*`, dot-pairing, dot principal), Muse mode,
CIMD client-metadata fetching + admission quotas + client mirror/cloud
cutover/revocation-index sync, MCP executor capabilities + events +
file transfers (endpoint authenticates, then loud deferred errors),
warm-standby 503 gate, private-hostname guard.

## D2 — Migration 0099 (5 tables)

`mcp_oauth_clients` (id TEXT PK = `pcmcp_client_…`, name, registration_source_hash NULL,
redirect_uris JSON, grant_types JSON default code+refresh, created_at);
`mcp_oauth_grants` (id uuid, company_id FK companies cascade, user_id FK user cascade,
client_id FK clients cascade, resource, purpose personal|agent default personal,
agent_id FK agents cascade NULL, scopes JSON, revoked_at NULL, revocation_revision int
default 0, revocation_index_receipt JSON NULL (never written; cloud sync deferred),
created_at; idx (user_id,company_id));
`mcp_oauth_requests` (id TEXT PK `pcmcp_request_…`, client_id FK, redirect_uri, resource,
scopes JSON, state NULL, challenge, requested_company_id uuid NULL no FK, grant_id FK NULL,
code_hash NULL UNIQUE, decided_at/consumed_at NULL, expires_at, created_at; expiry idx);
`mcp_oauth_tokens` (id uuid, grant_id FK cascade, token_hash UNIQUE, kind access|refresh,
used_at NULL, revocation_revision default 0, expires_at NULL, created_at; idx grant/expiry);
`mcp_oauth_device_requests` (id uuid, client_id FK, ingress_owner tenant|cloud CHECK default
tenant (always tenant in personal mode), device_code_hash UNIQUE, user_code_hash UNIQUE,
resource, scopes JSON, requested_company_id NULL, source_hash, status default pending,
grant_id FK NULL, interval_seconds default 5, next_poll_at, expires_at, created_at; expiry idx).
No admissions/mirror tables (deferred). phase13 ledger bump 98→99 (`versions[98]`).

## D3 — Config + mounting

`public_mcp_config()` from env (CIMD `resolve_base` precedent): origin =
PAPERCLIP_PUBLIC_URL else first PUBLIC_BASE env key; must be HTTPS (HTTP loopback
localhost/127.0.0.1/[::1] only), no userinfo/query/hash, pathname `/`; optional
PAPERCLIP_MCP_AUTHORIZATION_ORIGIN validated identically; resource = origin+`/mcp/paperclip`.
Invalid/absent → ingress handlers answer 404 (TS: routes unregistered).
Ingress `public_routes()` merged between require_auth and host_origin_guard layers
(W3-27 pattern); management routes inside layered router under `/api/mcp/*`.
Origin checks stay in-handler (host_origin_guard is not a substitute).

## S1 — Ingress OAuth server (`routes_public_mcp.rs` + `services/public_mcp_oauth.rs`)

- Discovery: GET `/.well-known/oauth-protected-resource` and `…/mcp/paperclip`
  ({resource, authorization_servers:[issuer], scopes_supported minus offline_access,
  bearer_methods_supported:["header"]}); GET `/.well-known/oauth-authorization-server`
  (issuer=origin, authorize/token/registration/revocation/device_authorization endpoints,
  grant_types incl device_code, token_endpoint_auth_methods_supported:["none"],
  code_challenge_methods_supported:["S256"], iss param, CIMD fields absent).
  Cache-Control no-store on oauth subtree + endpoint.
- Rate limit: one handler-level static budget for the `/mcp/oauth` subtree,
  60/60s fixed window per peer IP (ConnectInfo), 10000-key cap → 429
  `{error:"temporarily_unavailable"}` (Retry-After: 60 only when over count),
  TS fragmented-budget divergence accepted (single instance here).
- POST `/mcp/oauth/register` (201): strict schema (client_name 1-100, redirect_uris ≤10
  valid https-or-loopback-no-userinfo/hash, token_endpoint_auth_method literal `none`,
  grant_types ⊆ {authorization_code,refresh_token,device_code}, response_types [code]);
  unknown keys stripped; no secret. Returns {client_id, client_id_issued_at}.
  (CIMD https client_ids deferred: resolveClient DB-only → unknown client errors.)
- POST `/mcp/oauth/device_authorization`: client must exist + grant_types ∋ device_code;
  resource must equal config.resource; scopes ⊆ supported and ⊇ paperclip:read;
  device_code `pcmcp_device_`+32B b64url, user_code 8 chars alphabet
  `BCDFGHJKLMNPQRSTVWXYZ23456789` formatted XXXX-XXXX; hashes only; 10m expiry;
  returns {device_code,user_code,verification_uri:{authOrigin}/mcp-device,
  verification_uri_complete,expires_in:600,interval:5}. Form or JSON body accepted
  (TS global JSON + urlencoded 16kb; Rust: parse JSON body or form map).
- GET `/mcp/oauth/authorize`: exact resource, client exists + supports authorization_code,
  redirect_uri registered (exact or native-loopback port-flex per mcpRedirectMatches),
  response_type=code, scope ⊇ paperclip:read ⊆ supported, PKCE S256 challenge regex,
  optional company_id uuid; inserts pending request (10m) id `pcmcp_request_…`;
  303 → {authorizationOrigin}/mcp-connect/{id}. Errors via oauthErrors envelope.
- POST `/mcp/oauth/token`: body client_id + exact resource required.
  authorization_code: PKCE verifier S256 compare, consumed/expiry/grant checks,
  single-use (consumed_at), issueTokens. device_code: polling semantics
  (authorization_pending / slow_down +5s persisted interval / access_denied /
  expired_token / invalid_grant one message), single-use consume. refresh_token:
  rotation (mark usedAt, mint new pair), replay of used → revoke whole grant,
  scope must equal grant scopes verbatim else invalid_scope, expired/null-expiry rejected.
  issueTokens: access `pcmcp_at_`+32B 15m, refresh `pcmcp_rt_`+32B 30d only with
  offline_access; bump grant revocation_revision; old access tokens NOT revoked
  (TS parity). Secrets via getrandom (routes_auth precedent), sha256-hex stored.
- POST `/mcp/oauth/revoke`: hash+client+resource match → revoke grant; unknown silent 200 {}.
- POST `/mcp/paperclip` endpoint: Origin-if-present must equal config.origin else
  403 {error:"Invalid origin"}; Bearer required → authenticateToken (hash lookup,
  kind=access, unexpired, grant not revoked, actorForGrant recheck: active membership,
  company not archived, purpose personal, resource match) else 401 invalid_token +
  WWW-Authenticate Bearer resource_metadata="…",scope="paperclip:read paperclip:write
  paperclip:configure" (offline_access excluded personal). Non-POST → 405.
  initialize → {serverInfo:{name:"paperclip"}}; tools/list → {tools:[]};
  tools/call → JSON-RPC -32603 deferred message. (Executor = W3-28b.)
- Errors: McpOAuthError → {error:code,error_description:message} at its status;
  other → 500 {error:"server_error",error_description:"Paperclip could not complete
  the connection request."}. Local error type in routes module.

## S2 — Management (`/api/mcp/*`, inside require_auth)

Actor checks in-handler (TS realUser): board + userId + source==Session else
401 access_denied "Sign in to manage assistant connections." (cloud_tenant source
does not exist in Rust — divergence). sameOrigin: Origin else Referer-origin must
equal config.origin or authorizationOrigin else 403 "Connection changes require
the Paperclip browser origin." (malformed Referer → 500 server_error envelope).
Cache-Control: no-store on all management routes.
- GET `/api/mcp/setup` (realUser): {enabled:true, serverUrl:resource,
  invitationUrl, invitation} (shared mcp-setup text).
- GET `/api/mcp/device?user_code=` (rate-limited budget shared with ingress limiter?
  TS: separate instance — use second static budget; no realUser): regex
  ^[A-Za-z0-9 -]{8,12}$ else 400 "Enter the code shown by your assistant.";
  describeDevice → McpConnectionRequest or 404 text.
- POST `/api/mcp/device/consent` (realUser+sameOrigin+rate-limit): strict consent
  schema + userCode; success {status:"approved"|"denied"}.
- GET `/api/mcp/requests/{id}` (no realUser/sameOrigin): describeRequest or 404.
- POST `/api/mcp/requests/{id}/consent` (realUser+sameOrigin): strict schema;
  success {redirectUrl} with iss/state/code or error=access_denied.
- consentContext: actor's active-membership non-archived companies (filtered to
  requestedCompanyId), canWrite = role != viewer, logoUrl /api/assets/{id}/content
  or null; unauthenticated → companies [], requiresSignIn true.
- approveGrant: board-session, active membership, company not archived,
  requestedCompany match, viewer+write/configure → 403 "Viewer access is read-only.";
  scopes filtered by allowWrites/allowConfiguration.
- GET `/api/mcp/connections` (realUser): author's grants (all purposes in table;
  personal rows only creatable here) mapped per listConnections incl revoked.
- DELETE `/api/mcp/connections/{id}` (realUser+sameOrigin): uuid else 400
  "Invalid connection ID."; owner-only revoke; 204 always (unknown silent).

## S3 — Setup page (ingress)

GET `/mcp/setup` + `/mcp/setup.md`: unauthenticated; `?company=` optional uuid else
400 "Invalid organization hint."; headers Cache-Control no-store, Referrer-Policy
no-referrer, X-Content-Type-Options nosniff, CSP default-src 'none';base-uri 'none';
frame-ancestors 'none';form-action 'none', Vary Accept. .md path or Accept
text/markdown → markdown body; else HTML. Bodies ported from TS setup.ts/mcp-setup.ts
(read at build time; per-client steps text included verbatim where feasible).

## S4 — Close-out

ROUTE_CATALOG entries; CI lanes (db `public_mcp_oauth_store`, server
`routes_public_mcp`); clippy db+server; fmt check; regressions
(routes_cimd, routes_auth, routes_tool_gateways, phase13); commit/push/CI confirm.
Tests: store CRUD/fences/consume/revoke; ingress register→authorize→consent→token→
authenticate→refresh-rotate→replay-revoke; device flow + slow_down persistence;
management guards (realUser/sameOrigin/204 idempotent); setup page content types.
