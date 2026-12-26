# P129 · Signing in to an app on its own page

Status: running. Written 2026-12-26. Lane `lane/p129-app-sign-in`, on top of P127. Mode:
production. TS: `tool-access/oauth/` (`discovery.ts`, `client-registration.ts`,
`authorization-start.ts`, `direct-callback.ts`, `grant-refresh.ts`).

## What

Somebody connects an app, signs in on its page, comes back, and the app can be used. Until
now this ended for all apps but GitHub with an address that led nowhere.

- `services/oauth_servers.rs` finds out where somebody signs in (what the server says of
  itself, RFC 9728, RFC 8414, OpenID Connect), registers Paperclip there (RFC 7591), and gets
  and renews tokens.
- `services/app_sign_in.rs` begins a sign-in and finishes it. The three routes that begin one
  (connecting an app, `start-authorization`, `POST /api/tools/oauth/{id}/start`) use it, and
  `GET /api/tools/oauth/callback` for all that are not of GitHub.
- `services/github_renewal.rs` renews these sign-ins too, one at a time for each.
- After the first sign-in the tools are read and the app is in use, as it recommends.

## Threats

| Who | Through what | What they would get | Held by |
|---|---|---|---|
| a server of somebody else | the addresses it gives | a browser that runs their script, or a secret sent in the clear | only https (or this computer, where that is allowed), no names or marks in it |
| the same | the name of another server | a token that is good there | what it asks tokens for has to be itself |
| another sign-in server | the way back | the code | who answers is compared (RFC 9207), and PKCE. A server that says itself where to sign in could lie about who answers; it is trusted with what is signed in for |
| whoever sets a connection up | changing it while or after somebody signs in | that person's sign-in | where codes and tokens go is sealed at the start and kept with the sign-in |
| another person | the link of the way back | the sign-in | it belongs to one person and session, and is good once for ten minutes |
| who lost the right | a sign-in begun before | sharing for the company | rights are looked at again on the way back |
| a server | its words | what people read as ours | only the words of the standard, told in ours |

## Decisions

- **QU-a** (differs from TS) Where the code is exchanged is not looked for again on the way
  back. It is sealed in the attempt. TS asks the server a second time.
- **QU-b** (differs from TS) A sign-in is renewed where it is from, by the client that it is
  from, whatever the connection says by now.
- **QU-c** (differs from TS) A server that names another one as what tokens are for is
  refused, as the specification of MCP says. Known apps are left out of this: some name
  themselves differently.
- **QU-d** (differs from TS) When a server only says what it needs in general (all scopes of
  the sign-in server), none are asked for. TS asks for all of them.
- **QU-e** (differs from TS) Without a new refresh token, one from before is not kept at a new
  sign-in. It can be of another account.
- **QU-f** (as TS) An answer that does not come leaves the sign-in as it is, and it is tried
  again. GitHub's is ended, as its refresh token is good once.
- **QU-g** (differs from TS) A shared connection is signed in for everybody, by who manages
  connections, also over `start-authorization`.
- **QU-h** (differs from TS) A client that the server forgot is registered anew at the next
  sign-in.
- **QU-i** (as TS) The client: one set up for this server in the environment, else the one of
  the connection, else our address where the server reads it, else a new one.
- **QU-j** (as TS) An agent signs in again by `asAgentId`, or as the only one it can be. A
  connection signs in one agent.
- **QU-k** (differs from TS) When the client is gone that somebody signed in with, the
  sign-in ends and they are asked to sign in again. One without a secret is good as long as
  the server knows it.
- **QU-l** (differs from TS) Who only signs in on a connection that is being set up does not
  put it into use for others.

## Not here

- Finishing a request on a task (`interactionId`) when somebody comes back.
- Apps that sign in through Paperclip Cloud or Vercel begin elsewhere.
- Choosing single services of Google Workspace.
- Tools of apps that are no MCP server (LinkedIn).

**Checks.** `services::app_sign_in::tests`, `services::oauth_servers::tests`.
