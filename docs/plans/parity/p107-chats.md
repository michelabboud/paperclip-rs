# P107 · Chats with agents

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p107-chats`, from P106 · **Next** see `HANDOFF.md`

**What it is.** `GET` and `POST /companies/{id}/chats/{agent}`: a person reads or opens their one chat with an agent. Only the chat of the first setup could be opened until now. `POST /agents/me/chat/messages`: an agent at work on a task writes there to the person it works for.

**How.** `routes_agent_chats.rs`, `paperclip-db/src/agent_chats.rs`. Chats of the first setup and others are made in one place (`insert_chat_on`). A message is an ordinary comment of the agent whose `metadata.chatMessage` names the task it comes from; comments show their `metadata` now. Message, metadata and log entry are one write, in which the task has to be still that of the run.

**Threats.**
- An agent writes to somebody it does not work for: the person is that of the run, and the credential has to name the same one.
- Something from a private task gets into a chat: only a task that everybody may read can be a source, as in TS.
- A run that was stopped, or whose task went to another one, goes on writing: looked at again in the write itself.
- Many messages: the limit on what one run says outside its task holds. A repeated request with the same `idempotencyKey` is saved once, and refused when its text differs.

**Decisions.**
- **PX-a** Chats are private to their person and agent, as those of the first setup are here.
- **PX-b** (differs from TS) The chat stays when the message is refused after it was opened, as these are two writes. All that can be known before is checked before.

**Checks.** `routes_agent_chats::tests`.
