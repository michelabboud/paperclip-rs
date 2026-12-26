# P121 · Agents read Slack

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p121-slack-reading`, from P120 · **Next** P122, files, canvases and lists, and everything that writes in Slack

**What it is.** An agent with a Slack connection can look at what was said there: channels, their history, threads, single messages, people, reactions, pins and bookmarks, and search a channel for words. It sees what the person may see for whom it works, and not what its bot sees. This is the reading half of W5-11.

**How.**
- 13 tools (`services/slack_reading.rs`) come with the project tools of a run (`/api/mcp/project-tools`), only when the run may use Slack. Programs without such tools use `POST /companies/:id/slack/tasks/:taskId/tools`. `GET /companies/:id/slack/endpoints/:id/capabilities` tells people what the app is allowed.
- With whose rights (`paperclip-db/src/chat_slack_reading.rs`): whoever asked in Slack, when the run was woken by that, and else whoever the run works for, by the account that they linked to the connection.

**Threats.**
- An agent, or somebody through it, reads what they may not see: the bot has to be in the channel, and the person too, when it is private, shared with other companies, or they are a guest. Direct chats of others are closed. Their account, their membership here, the link and the connection are looked at again for each call.
- Others borrow somebody's eyes: a run looks with those of who wrote the message in Slack, and not of whom the thread belongs to. Elsewhere the person has to have asked for it themself: made the task or its routine, or written on the task. A task that an agent made, and a run that an agent started, have no Slack until they do. What everybody reads (summaries, status cards) is written without it.
- Something private gets out through the chat of a task: a task about a channel reads no other private one. That also holds for tasks below it. A task about a direct chat with the person does. What was read there is noted (`chat_slack_sources`, no text), so that writing (P122) can keep to it.
- Words in Slack give orders to the agent: they are marked as untrusted, and the tools here only read. Agents without trust have none.
- The token of the bot gets to the agent: it stays in the server. Only the methods named here are called, with checked arguments.

**Decisions.**
- **QL-a** (differs from TS) The tools stand beside the project tools and not in a server of their own, as the adapters take one.
- **QL-b** (differs from TS) Rules for tools (allow, ask first) do not cover these yet. They only read. In BACKLOG, and needed before anything writes.
- **QL-c** (differs from TS) `slack_channels` trusts what Slack says of each channel in the list, and does not ask for each one again. That spares up to 50 requests a page.
- **QL-d** (as TS) Search looks through the last 100 messages of each channel and says so. Slack's own search needs a sign-in of each person (rest of W5-11).
- **QL-f** (differs from TS) TS follows a recorded line of who asked. Here the person who made the task or wrote on it counts, which is simpler and gives Slack to fewer runs.
- **QL-g** Programs that take no tool servers are not told of the address for them yet. In BACKLOG.
- **QL-e** What agents write about it on a task can be read by whoever may read the task, as in TS.

**Checks.** `services::slack_reading::tests`, `routes_slack_tools::tests`, `routes_project_tools::tests`.
