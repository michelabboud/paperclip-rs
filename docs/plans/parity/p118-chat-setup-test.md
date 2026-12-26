# P118 · A new chat connection is tried out

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p118-chat-setup-test`, from P117 · **Next** P119, making the Slack app from here (W5-09)

**What it is.** The last step of connecting Slack: somebody writes to the bot, writes once more in the same thread without naming it, and gets an answer from the agent. Then the connection counts as working. Until now this step was missing, and only the way without a test (`finish`) was there.

**How.** `POST /chat-endpoints/:id/test` (`routes_chat_activity.rs`) looks at what is there since the test began (`paperclip-db/src/chat_setup.rs`) and says which step is missing, with the codes of TS. The answer is found by the run that heard the message (P116), so another message that went out does not count.

**Threats.**
- A connection counts as working that is not: the message has to come in signed, a run of the agent of the connection has to work, and its comment has to be sent to Slack after that. The connection only becomes active when it still waits for the same test.
- Somebody without the right activates one: it is for those who manage connections.

**Decisions.**
- **QI-a** (differs from TS) The second message may also be in a thread of a direct chat. It proves the same.
- **QI-b** GitHub connections stay at the last step, as nobody is woken yet by what is written there. They are finished without a test.
- **QI-c** W5-08 also has `photon/inspect` for iMessage. Nothing of that provider is here yet, so it comes with it.

**Checks.** `routes_chat_activity::tests`, `routes_chat_lifecycle`.
