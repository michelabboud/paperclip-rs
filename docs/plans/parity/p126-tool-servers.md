# P126 · Calls to tool servers outside

Status: running. Written 2026-12-26. Lane `lane/p126-tool-servers`, on top of P124.
TS: `tool-gateway.ts` (`executeRemoteHttpTool`, `resolveConnectionGrant`,
`resolveCredentialHeaders`, `buildRemoteHeaders`, `normalizeMcpToolResult`), `mcp-http.ts`,
`connection-credentials.ts`, `tool-content-guards.ts`.

## What

A tool of a connected app is really used: through a gateway session, the MCP address of a
gateway, the test call of a connection, a view of an app, and after a person approved it.
Until now each of these failed with "not available on this gateway yet".

- `services/tool_server_http.rs` speaks MCP over HTTP: finds out which version a server
  speaks, opens a session where it wants one, reads an answer as JSON or as a stream.
- `services/tool_servers.rs` says whose sign-in a call uses, opens its credentials, and
  cleans what comes back.
- Migration 0197 lets go of the keys of calls that were never made, from before this.

## Threats

| Who | Through what | What they would get | Held by |
|---|---|---|---|
| an agent | a connection of one person | the account of somebody else | the sign-in is chosen by the run's own person, by the policy of the connection, and by the audience of the sign-in; memberships are looked at each time |
| a person | a session that they open for an agent | a colleague's sign-in | only their own personal one counts there |
| a client outside | a token of a gateway | the account of whoever made the token | who made it does not act; only a run or a person named on the token does |
| an agent | a test call for another agent | the account of that one | both have to come to the same sign-in |
| who made a connection | another address for it | what others signed in with | once others signed in, only who manages connections changes it; a sign-in to a known app is sent only to that app, whatever the address was when they signed in |
| who makes a connection | an address inside our network | what is reachable there | the address is checked and dialled as checked; no redirects |
| a tool server | its answer | instructions for the agent, or our own keys back in a log | instructions block the answer, what we sent as a key is taken out, size and time have an end |
| a tool server | asking for a second try | something is done twice | a call is never sent twice |

## Decided

- **QP-a** A connection of the policy `shared` without any sign-in of its own uses the
  secrets named on the connection. In TS every connection has a sign-in; ours made by
  `POST /tool-connections` have none. The same is done for GitHub (`skill_github_auth.rs`).
- **QP-b** The version of a server is found out before the first call and kept in memory
  for half an hour with its session. TS writes it on the connection and else sends the
  call without knowing.
- **QP-c** Questions of a server (elicitation), tasks that go on by themselves, and
  "try again with this" are not answered. The call ends with a reason that says so. We do
  not tell servers that we could.
- **QP-d** A sign-in that ended is renewed for GitHub only. For others the call says that
  somebody has to sign in again. Renewing them is P129.
- **QP-e** Not here, each with an honest reason: AWS, Google Workspace, the extra tools of
  Railway, Vercel Connect, apps over plain REST, local programs, plugins as connections.
- **QP-f** Headers of callers are not passed on (`passthrough`), as our gateway has none.
- **QP-g** The model that looks for instructions in answers is not asked; the four
  patterns of TS are.
- **QP-h** What was approved for a tool server and left by a stop of the server is begun
  again after a minute, as for Slack. What was being done is not.

- **QP-i** With what a person is asked to approve we keep for whom it is, where the
  tool leads and whose sign-in it would use. When it is approved these have to be the
  same, and the rules for tools are looked at again. Else it fails and says that it has to
  be asked for again. TS compares a longer list of the same kind.
- **QP-j** The same call in the same run is done once: what came of it is told again. TS
  says so too, but tells a failed one as if it had worked. Ours tells the failure, and when
  it surely was not done (no sign-in, the tool itself said no) the same can be called
  again. When it may be done (no answer in time, an error of the server above 500, an
  error inside of it, a result that we could not read or held back) it is not sent a second
  time, also when a person approved it. Before the call goes out nothing can be done of it.
- **QP-m** The company's own saved secret may get a new value between asking and
  approving, as long as it is the same secret. Another secret, or another account behind
  the same sign-in, has to be asked for again.
- **QP-n** A sign-in to a known app goes to the addresses that the app has in the
  gallery, or for GitHub also to one beside its own pages. Who made the connection for
  themself, or manages connections, can lead it elsewhere. TS does not look at this. The
  same holds when a sign-in is made and where tokens are exchanged. What the company
  signs in with is nobody's own, whoever filed it.
- **QP-k** A key that a caller chose and that stands for another call already is refused.
- **QP-l** Test calls and calls from views of apps that needed an approval are done too
  once they are approved. Since P124 they ended with "not an agent-origin action".

## Not here

- Results of tools with a view are not kept for the chat yet (`recordMcpAppView`), nor is
  the `_meta` of a server given to views.
- A run that is stopped does not stop its calls. They end after 30 seconds at the latest.

## Found on the way: P128

Connecting an app from the gallery saves nothing that a call could use: the header gets
the name of the field instead of the one of the app, the address of the app is not taken
over, a key in an address is saved without its address, the first look at the server is
without the key, personal keys are saved as the company's, and the sign-in is not the
default one. That is P128, before runs of agents get these tools (P127).
