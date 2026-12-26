# P127 · Runs of agents get the tools of connected apps

Status: running. Written 2026-12-26. Lane `lane/p127-assigned-tools`, on top of P128. Mode:
production. TS: `heartbeat/run-preparation.ts` (`buildPaperclipRuntimeMcpServers`),
`tool-gateway.ts`.

## What

When a company connects an app and says which agents may use it, the programs of these
agents have its tools from the next run on. Until now they had to be told of a gateway by
hand.

- `routes_assigned_tools.rs`: `POST /api/mcp/assigned-tools` tells a run its tools and uses
  one, by the same way as the gateways (rules, approval, activity, once only).
- The programs of Claude and Codex, and those over ACP that take tool servers over HTTP, are
  told of it beside the project tools (`ToolServer`), under the name `paperclip-assigned`.
- Only when the agent was given a connection that works.

## Threats

| Who | Through what | What they would get | Held by |
|---|---|---|---|
| an agent | a tool that it was not given | the app of others | only connections given to it or to all, and the rules for tools, looked at for each call |
| a run that ended, or lost its task | its old token | tools | it has to be at work and may still read its task |
| whoever reads files or arguments of the host | the token | the same | it stands in neither (P112) |
| an agent | the account of a person | what that person may do there | whose sign-in it is decides P126 |

## Decisions

- **QS-a** (differs from TS) There is one address for all, and a run signs in with its own
  token. TS makes a gateway, a profile and another token for each set of tools, and the
  token ends after an hour. Ours is good while the run works, nothing is left behind, and
  what is taken away is gone at once.
- **QS-b** (as TS) Connections that need care are left out until somebody looked, except
  personal ones.
- **QS-c** (differs from TS) A tool that is refused or fails is told as an answer of the
  tool, so that the agent reads why.
- **QS-d** (as TS) Tools that need a yes are there too. Asking files a card on the task.
- **QS-e** (differs from TS) Runs that write what everybody reads (summaries, status cards)
  use no connected apps, neither here nor through a gateway or as a test. A token of a
  gateway that somebody put into the settings of an agent names no run, and is not known
  to be used by one.
- **QS-f** (as TS) Claude then uses only the tool servers of Paperclip and of the settings
  of the agent, also in runs without a task.

## Not here

- What an agent may use but was not given (`permittedNotInstalledConnections`) is not
  reported.
- Connections whose tools cannot be used here yet (P126) are left out.

**Checks.** `routes_assigned_tools::tests`, `the_tools_of_the_server_come_without_the_token`
of both adapters.
