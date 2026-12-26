# P120 · Somebody writes to themself in Slack from Paperclip

Status: landed 2026-12-26 (c63cd09). Written 2026-12-26. Mode: production. **Lane** `lane/p120-slack-test-message`, from P119 · **Next** Slack search and tools (W5-11), managed apps (W5-10)

**What it is.** The last part of W5-09. Whoever set up a connection presses a button, and its bot writes to them: "This is your test message. Reply here to talk to me." When it is not known who they are in Slack, they choose themself from the people there, and get an invitation in Slack to link the account first.

**How.** `POST /chat-endpoints/:id/slack/test-message` with a `requestId` (`services/slack_test_message.rs`) answers `sent`, `connection_required` with the accounts, or `connection_pending`. What went out is kept in `chat_slack_tests` (migration 0194) before Slack is asked.

**Threats.**
- Somebody links another person's account to themself: choosing one from the list links nothing. A link to agree with goes to that account only, holds ten minutes, is stored as a hash, and is not in the answer.
- An account that is linked to somebody else, or was taken off the connection, stays as it is.
- People get messages in masses: five a minute for each connection, whoever asks, and only by who manages connections.
- A message goes out twice: a request has one turn, which is taken before it is sent. What nobody knows about is not sent again.

**Decisions.**
- **QK-a** (differs from TS) The turn is taken in the database instead of holding the whole connection for as long as Slack takes.
- **QK-b** (differs from TS) Agents cannot send one, as with the rest of the setup (QJ-d). Who works at the server itself without an account gets 403, as there is nobody to link.
- **QK-d** (as TS) A second invitation to the same account takes the place of the first, also when somebody else sent that one.
- **QK-e** Making and taking away links of others is for people who manage connections, as in TS.
- **QK-c** Accounts known from managed apps come with W5-10.

**Checks.** `services::slack_test_message::tests`, with the stand-in for Slack of P119.
