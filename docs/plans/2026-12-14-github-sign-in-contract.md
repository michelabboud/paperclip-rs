# Contract: GitHub sign-in with the operator's own GitHub App

Plan: [2026-12-13-github-sign-in-plan.md](2026-12-13-github-sign-in-plan.md), option 1, approved 2026-12-14. GitHub
rules below were read from docs.github.com on 2026-12-14. Four slices, in order; each is released alone after its own
deep review. The upstream reference is `server/src/services/tool-access/oauth/` and `routes/tool-access.ts`.

## GitHub's rules

| Topic | Rule |
|---|---|
| Authorize | `GET https://github.com/login/oauth/authorize` with `client_id`, `redirect_uri`, `state`, `code_challenge` (43 characters), `code_challenge_method=S256`, `scope=offline_access`, `prompt=select_account` |
| `offline_access` | Asks for an expiring token and a refresh token. It is the only scope a GitHub App accepts and grants no permission |
| Callback address | Must equal a registered one, unless the app enabled wildcard matching. We always send the exact address |
| Exchange | `POST https://github.com/login/oauth/access_token` with `client_id`, `client_secret`, `code`, `redirect_uri`, `code_verifier`; `Accept: application/json` |
| Lifetimes | Access token 8 hours, refresh token 6 months. Read both from the response. An app can opt out of expiry until 2027-01-05; then the expiry and refresh fields are missing |
| Renewal | Same address, `grant_type=refresh_token`, with the client secret. Using a refresh token ends it and the old access token |
| Errors | JSON `error` field. The documentation names no HTTP status, so a body with `error` is a failure under any status |
| Revoking | `DELETE /applications/{client_id}/token`, Basic authentication with client id and secret, body `access_token`, 204. `DELETE …/grant` ends every token of that user for the app, so it is not used |
| Reach | A user token reaches only what both the app and the user can reach |

The renewal error for a refused refresh token is not in the documentation. Only an explicit `error` body from GitHub
counts as a refusal. Which codes mean "reconnect" is listed under slice 3.

## Shared rules

- **Addresses.** Web address `PAPERCLIP_GITHUB_WEB_BASE_URL`, default `https://github.com`. If the API address is set to
  another host and the web address is not set, starting a sign-in answers 422. Credentials are never sent to a guessed
  host. HTTPS only, except loopback in tests. No redirects are followed. Bounded time and response size.
- **Callback.** `/api/tools/oauth/callback` on the configured public address, resolved as `routes_cimd` does today. Other
  than loopback, never from request headers.
- **Secrets.** Tokens, client secret and code verifier are stored only encrypted. They never appear in a response, log,
  activity record, error or `Debug` output. GitHub's error descriptions are not shown; we map the code to our own text.
- **People only.** Agents and API keys cannot start, finish, renew or remove a sign-in through a route. Viewers and
  inactive members are refused.
- **Token choice.** `select_binding` takes the first path containing "token", so a list with `oauth.refresh_token` first
  would send the refresh token to GitHub's API. Grants must use the exact path `oauth.access_token`; a refresh token or
  client secret is never a candidate, in the shared arm either.
- **A connection that signs in has no shared credential.** The shared arm refuses `auth_kind = 'oauth'`, also when the
  connection has no grants left.

## Slice 1: connect

**Setup.** `PUT /api/tool-connections/{id}/oauth-client` with `clientId` and `clientSecret`. Company administrator only.
The connection must be a GitHub one with `authKind: oauth`. The id is stored in `config.oauth.clientId`, the secret as a
company secret referenced at `oauth.client_secret`. The response gives the id, the callback address to register, and
whether a secret is stored. Changing the client id marks existing grants `needs_reauthorization`, because their tokens
belong to the old app. Changing only the secret keeps them.

**Start.** `POST /api/tools/oauth/{connectionId}/start`, body `asCurrentUser`. Policy `per_user`: an active member, for
their own account only. Policy `shared`: an administrator, for the organization. Other policies answer 422. The route
deletes expired attempts and allows at most 10 open attempts for one person and company.

**Migration (next free number), table `tool_oauth_states`:** `state_hash` (primary key, SHA-256 of 32 random bytes),
company, connection, encrypted verifier, client id, redirect address, starting user, session id, subject user (empty for
the organization), expiry (10 minutes), creation time. Differences from upstream: it stores the state and verifier as
plain text, and it has columns for agents and issue cards that this slice does not use.

**Callback.** `GET /api/tools/oauth/callback`. Order:

1. Load the attempt by hash. Missing, expired or used: the same answer, with nothing about the company.
2. The same user and the same session that started it. A mismatch does not use up the attempt.
3. Check today's rights again: membership, role, connection enabled, client id and policy unchanged.
4. Delete the attempt in a write transaction; one row deleted is the permission to continue. A refusal by the user also
   deletes it.
5. Exchange the code, outside any transaction. Then `GET /user` with the new token for the account's id and login.
6. In one write transaction: check step 3 again, store the secrets, create or update the grant, make the connection
   active and write the activity record. If it fails, revoke the new token at GitHub, best effort.

The response is a redirect (303) to the connection's page with a fixed result code, `Cache-Control: no-store` and
`Referrer-Policy: no-referrer`. The code and state never reach a log. The session cookie is `SameSite=Lax`, which a
top-level return from GitHub carries.

**Storage.** Personal sign-in: user-scoped secrets owned by that person, through a secret definition declared for this
connection and the two token paths, as `resolve_grant_reader` requires. Organization sign-in: company secrets and the
default grant. `provider_tenant.github` holds the account id and login. Reconnecting with a different GitHub account
answers 409 and revokes the new token; the person disconnects first.

New columns on `connection_grants`, all nullable: `access_token_expires_at`, `refresh_token_expires_at`, `refreshed_at`,
`refresh_lease_id`, `refresh_lease_expires_at`. Upstream keeps these in JSON; columns make the lease a plain conditional
update on both databases.

## Slice 2: manage

- `GET /api/tool-connections/{id}/grants`: members see organization grants and their own; administrators see all. Shows
  account login, status, expiry and who connected it. Never a secret or its id.
- `PUT /api/tool-connections/{id}/grants/{grantId}/members`: who may use an organization grant. Administrator or the
  person who connected it. Members must be active in the company. An empty list means everyone, and the response says so.
- `DELETE /api/tool-connections/{id}/grants/{grantId}`: the owner, or an administrator. One transaction marks the grant
  revoked, deletes its secrets and clears the lease. After that, the token is revoked at GitHub, best effort; the response
  says whether GitHub confirmed. A later sign-in reuses the row.
- Removing a connection or a member ends their grants the same way.

## Slice 3: renew

**When.** Before use, if the access token ends within 5 minutes; and once after GitHub answers 401. A 403 never renews.
Grants without an expiry never renew.

**Lease.** A conditional update takes the lease for 120 seconds if the grant is active and has none. Others wait up to 30
seconds and read again; no transaction is held while waiting. Inside one server, one renewal per grant runs at a time.
After a 401, renewal runs only if `refreshed_at` is still the value the failed request used.

**Outcomes.**

| Result | Effect |
|---|---|
| Success | Both tokens, both expiries and `refreshed_at` are replaced in one transaction, only by the lease holder and only while the grant is active |
| Connection to GitHub never opened | Lease released; the caller gets a temporary error; a later attempt may retry |
| `bad_refresh_token` | Token secrets deleted, grant `needs_reauthorization` |
| `incorrect_client_credentials` | Lease released, tokens kept, the administrator is told that the app's secret is wrong |
| Sent, but no readable answer; storing failed; or the lease ran out with its holder gone | Unknown: the old refresh token may be spent. Grant `needs_reauthorization`, never retried with the old token |
| Grant removed meanwhile | New token revoked at GitHub, nothing stored |

A renewal runs in its own task, so a cancelled request cannot stop it between GitHub's answer and the save. Server
shutdown waits for it within the existing grace period.

## Slice 4: use

- Creating a skill source and importing a project's skills accept an optional `connectionGrantId` next to
  `connectionId`. It must be usable by the caller at that moment. There is no automatic choice between sign-ins.
- A pinned source that cannot use its grant fails with "reconnect"; it never falls back to another or no credential.
- Background sync uses the saved grant with the rights of the person who saved it, checked again at every run.
- The skills page shows "reconnect needed" from the source's existing error field.

## Tests each slice must have

A local fake GitHub on loopback, never the real one. Each regression is seen failing first.

1. Wrong user, wrong session, used twice, expired, two callbacks at once, rights removed between start and callback,
   client changed meanwhile, redirect answer, oversized answer, error body with status 200, different account, failed
   save revokes the token, and no secret in logs or responses.
2. A member cannot see or remove another person's sign-in; another company gets 404; removal during a renewal.
3. Two stores on one database renew once; every row of the outcome table; the refresh token is never sent to the API,
   with the references in either order.
4. Pinned grant of another person refused; revoked grant never falls back; background sync after its owner left.

## Not in this contract

PostgreSQL runs (its own phase), webhooks for revoked access (a 401 and slice 3 cover it), GitHub App installation
pages, other providers, and sign-ins for agent runs.
