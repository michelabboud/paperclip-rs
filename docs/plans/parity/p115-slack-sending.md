# P115 · Messages go out to Slack

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p115-slack-sending`, from P114 · **Next** P116, agents hear and answer in Slack · P117, actions, activity and delivering again (W5-07)

**What it is.** Until now this server took messages in from Slack and GitHub and sent none: what somebody wrote for a chat was kept as waiting. Now what waits for Slack is sent. `configure` and `reconnect` take `credentials: { botToken, signingSecret }`, Slack says whose token it is, and a job sends message after message. `POST …/publications/{id}/replay` and `…/resolve` do what they say.

**How.** `services/slack_api.rs` asks Slack (`auth.test`, `chat.postMessage` with `markdown_text`), `services/chat_sending.rs` sends, `paperclip-db/src/chat_sending.rs` keeps the order, migration `0190_chat_sending`. A message is claimed (`streaming`, two minutes), sent, and then marked. In one chat each waits for the one before. A text of more than 11000 characters becomes several messages, cut between lines.

| What Slack says | What becomes of it |
|---|---|
| taken, with `ts` | `published` |
| wait (429, `ratelimited`) | `retry` at the time it says, without counting as a try |
| no connection could be made | `retry`, at most five tries, then `failed` |
| 5xx, broken off, `fatal_error`, `internal_error`, `service_unavailable`, no `ts` | `delivery_unknown`: a person says what happened |
| the token is no good | `failed`, the connection needs attention |
| the channel or thread is gone | `cancelled`, the chat is unavailable |
| any other no | `failed`, can be replayed |

**Threats.**
- Something is said twice: only a clear no is tried again by itself. A claim that ran out counts as unknown.
- What was written long ago goes out by surprise when this ships or when Slack is connected: it is marked as failed, says so, and a person can still have it sent.
- Somebody learns or takes the token: only who manages connections sets it. It is encrypted, marked as what a connection signs in with (0185), never shown, never logged, and only goes to `https://slack.com`, without following a redirect.
- Another workspace or agent speaks: a token of another workspace or another bot is refused, also one that another connection uses, and so is a claim after the connection was paused or got another token.
- Words of Slack's answer carry something into our pages: only plain words of up to 60 characters are shown.
- What is private gets out: only what a person sends goes out in this plan, and it passes the cleaning that was there (`project_publication_text`).

**Decisions.**
- **QE-a** (differs from TS) `fatal_error`, `internal_error` and `service_unavailable` count as unknown, as Slack says of them that some of it can have been done. TS counts them as a no.
- **QE-b** (differs from TS) `not_in_channel` does not make the chat unavailable: somebody can invite the bot, and then replay.
- **QE-c** A connection that needed attention is active again once a good token came, if Slack's address was proven before. TS starts the setup anew.
- **QE-d** The answer to a new message does not wait until it was sent, as TS does. The page asks for its state anyway.
- **QE-f** What is written for a place that is turned off (direct messages, a channel) becomes `failed`, and not `cancelled` as in TS, so that it can be sent once that is on.
- **QE-g** Both secrets and the connection are kept together or not at all. A blank secret keeps the saved one, as in TS.
- **QE-e** Files, cards and changing a message that was sent come later, and other providers too. Theirs still say that nothing was sent.

**Checks.** `services::chat_sending::tests` (against a server that stands for Slack), `services::slack_api::tests`.
