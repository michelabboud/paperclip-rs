# Plan: connect a GitHub account, and keep it connected

Status: **approved 2026-12-14, option 1.** Contract:
[2026-12-14-github-sign-in-contract.md](2026-12-14-github-sign-in-contract.md). Written 2026-12-13. Replaces the narrower "OAuth refresh for grants"
task (Phase 43 contract, E43-8).
Dev mode: none recorded for this repository; the plan assumes production.

## Why the task changed

The queued task was to renew expired GitHub sign-ins of connection grants. Two facts came up while preparing it:

1. Nothing in the app can create such a sign-in. `connection_grants` rows are written only by tests. There is no start
   route, no callback route and no route to list or remove one. Renewal alone would be code that nobody can reach.
2. Upstream renews GitHub sign-ins through a hosted Paperclip service (`my.paperclip.app`), which holds the GitHub App's
   client secret. Each renewal sends that service the user's refresh token, and the server must be enrolled with it.

## Proposal

Build the whole path, with a GitHub App that the operator registers. Tokens travel only between this server and GitHub.

| Step | Result | Depends on |
|---|---|---|
| 1. Connect | An administrator saves the GitHub App's client id and secret. A member connects their own account, or an administrator connects one for the organization, and the grant is stored | none |
| 2. Manage | List, disconnect and reconnect; removing a grant also removes its saved tokens | 1 |
| 3. Renew | Tokens renew before they expire, one renewal at a time across servers; a refused renewal marks the sign-in "reconnect needed" | 1 |
| 4. Use | Skill imports and background sync use and renew these sign-ins | 3 |

Storage: one new table for sign-in attempts in progress (hashed state, encrypted verifier, short expiry). Grants and
secrets use the existing tables.

## Threat sketch

- **Stolen or forged callback:** the state is single-use, short-lived, stored hashed and bound to the browser session
  that started it; PKCE is used.
- **Connecting someone else's account:** the session user is checked again at the callback; organization sign-ins need an
  administrator.
- **Token exposure:** tokens and the client secret are stored only as encrypted secrets, never logged or returned.
- **Redirect abuse:** the callback address comes from the configured public address, never from the request.
- **Two servers renewing at once:** GitHub replaces the refresh token on use, so renewal takes a database lease and
  stores the new pair in one transaction. An unknown outcome is never retried with the old token.
- **A member who leaves:** their sign-in stops working, as grants already enforce.

## Not included

- The hosted Paperclip service, and providers other than GitHub.
- Automatic choice between several sign-ins, and giving them to agent runs (E43-12).

## Decision for the owner

1. **Recommended: the operator's own GitHub App, as above.** Private and independent. Each installation needs a one-time
   registration at GitHub.
2. **The hosted Paperclip service, as upstream.** No registration, but this port depends on another company's service,
   sends it users' refresh tokens, and needs its agreement to enroll.
3. **Postpone.** Saved GitHub tokens keep working as they do today.

Before building (done 2026-12-14): a contract that checks GitHub's current token, PKCE and expiry rules against its documentation.
Owner of each step: one development lane, with a deep review per step because all of them handle credentials.
