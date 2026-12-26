# P117 · What happened in a chat connection, and hearing a message again

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p117-chat-activity`, from P116 · **Next** P118, checking a chat connection live (W5-08)

**What it is.** The page of a connection shows what came in and what went out, the newest first. A message for which the agent could not be woken can be tried once more from there. Until now both addresses were missing.

**How.** `Store::chat_activity` (`paperclip-db/src/chat_activity.rs`, indexes in `0192_chat_activity`) reads both kinds in one query. `routes_chat_activity.rs` answers `GET /chat-endpoints/:id/activity`, as a list of 100 or, with `limit` or `cursor`, as pages, and `POST /chat-endpoints/:id/deliveries/:id/replay`. The job of P116 then wakes the agent.

**Threats.**
- Somebody learns of a private task from the page: what is about a task that the reader cannot read is left out, and is unknown when somebody wants it worked on. The next page begins after what was looked at, so nothing gets stuck.
- What a stranger wrote starts work by hand: only what a linked person wrote can be heard again. Their rights are looked at again right before the agent is woken (P116).
- Somebody who only looks sends or starts something: hearing again, and also sending again and settling a message that nobody confirmed (P115), are for those who manage connections, as in TS.
- One message works twice: only a failed one counts, once, and the run has the key of the message.

**Decisions.**
- **QH-a** The page is for the board and the agent of the connection, as what else is read of it. It leaves out hidden tasks for everybody. TS does so for agents.
- **QH-b** (differs from TS) Hearing again answers as soon as the message waits. TS works on it at once and answers 409 when that does not succeed. What came of it is on the page.
- **QH-c** (differs from TS) While the connection rests, a message is not heard again. It would count as dealt with, and nothing would have come of it.
- **QH-d** W5-07 also has two addresses for actions at the provider: `actions/:id/resolve` and `provider-work/:id/retry`. What they are about are answers to slash commands, buttons and forms, and nothing here makes those yet. They come with the first plan that does, together with `chat_actions` and `chat_endpoint_leases`. Until then they answer 404, as TS does for an action that it does not know.
- **QH-e** How often the provider brought a message again is not counted.
- **QH-f** The mark for the next page is the time and the id of the last message that was looked at, as in TS, also when that one is hidden. It tells that something happened then, and nothing of what.

**Checks.** `routes_chat_activity::tests`, `routes_chat_publications`, `routes_chat_lifecycle`, `phase13_store`.
