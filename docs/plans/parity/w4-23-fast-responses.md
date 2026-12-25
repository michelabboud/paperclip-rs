# W4-23 Short acknowledgements by a quick model

Status: landed 2026-12-25 (fcd6408), written 2026-12-25. Follows W4-25, with which it shares the account, the booking and the calls. TS:
`routes/fast-responses.ts`, `services/fast-responses.ts`, `services/fast-response-provider.ts`,
`services/fast-response-models.ts`, `services/openrouter-models.ts`, `packages/shared/src/fast-response.ts`.

Part 1: `GET` and `PUT /companies/:companyId/fast-response`, `GET …/models`, `GET …/availability`,
`POST …/test`, `GET …/history`. Part 2: the acknowledgements in tasks themselves (migration 0148).

## Outcome

- With `enableFastResponses` on for the instance, a manager of connections chooses a shared connection that is no
  subscription and one of its models. A server that wants no key is asked without one. A test lets it write one acknowledgement for a fixed sample, within three seconds.
- Anthropic, OpenAI, Google, xAI, OpenRouter, Bedrock and gateways are each asked in their own words
  (`services/text_provider.rs`), without tools and with as little thinking as the model allows.
- Each call is written down before it is sent and its cost after that, also when its text cannot be shown.
- When a person wakes the agent of a task, for a comment or for the first time, one short text in the name of the agent
  says that it was heard, within three seconds or not at all. Comments say by their `origin` which they are, and the agent
  is told that it did not write them.
- W4-32 (summaries of responsibilities) writes with the same choice.

## Threat sketch

- What: the key of a shared connection, the money of the company, later the words of a private task.
- Who: a member without the right to manage connections, somebody who was removed, a provider or gateway that answers
  wrongly, a text that tries to speak for the agent.
- Way in: the settings, the test, a connection that changed between the check and the call, the text that comes back.
- Answer: only a manager sets, tests or lists models. The account is checked again in the transaction that takes a call up.
  Nothing is sent twice, no redirect is followed. A text with links, questions, mentions of all, code or thoughts is
  dropped. What a provider says when it fails is neither stored nor shown.
- The words of a task go only to the connection that the company chose for this, and only while that person and that agent
  may both read the task, and only when the connection is given to that agent or to all. Credentials and what is in
  quarantine, also of the task itself, are taken out first. What comes back is as little trusted as what it answers.
- An acknowledgement does not count as somebody else's word on a task that a routine made, so the task keeps the secrets of
  the person it works for.
  Left: a gateway that a manager of connections chose could return any 320 characters there, in the name of the agent. The
  agent is told that these are no instructions.
- Left as in TS: a gateway may have any address over HTTPS, and one on this machine over HTTP. Only a manager of connections
  can save such an address.

## Decisions

- **F-a** What Paperclip Cloud pays for (`cloud-fast-response-key-store.ts`, its trial) is not here: this port has no cloud
  behind it. On an instance that a cloud manages the settings are only shown as managed. `allowSponsored`, for guests of a
  channel, is stored and has a use only with channels.
- **F-b** The reasons of a test are those of TS: `disabled`, `connection_unavailable`, `not_admitted` and the errors of the
  call. One that was not sent stays in the history as skipped.
- **F-c** Prices are those of TS: known for OpenAI and Anthropic themselves, reported by OpenRouter, else unknown. An unknown
  cost keeps its reservation open and is shown as unknown, never as nothing.
- **F-d** A call that the server forgot is closed with an unknown cost, 30 seconds after its three seconds or at the next
  look a minute later.
- **F-e** The list of OpenRouter is kept for a minute and asked for without any key.
- **F-f** As D-c, D-d and D-g of W4-25: the same limits, no provenance of prices, and the reason after a late change.
- **F-g** In TS a comment or a new task is acknowledged as it is saved, as that also wakes the agent. Here only the separate
  call to wake it does, so that is what is acknowledged. Else a text would promise what nobody does.
- **F-h** Nothing is acknowledged for a comment that joins a run from before, that begins with `/`, or that waits behind
  another run on the same task. A text is dropped when the task, the comment or the run ended meanwhile, or when the agent
  wrote itself. TS also drops it when the agent has begun to stream; here runs do not say that.
- **F-i** An acknowledgement that waits is not taken up again after a restart, as its three seconds are over. TS has a queue
  for that.
- **F-j** Board chat and channels (mail, Slack) are not in this port yet, and are not acknowledged.

Tests: `routes_fast_responses.rs`, `fast_responses.rs`, `text_provider.rs`, `model_prices.rs`, `model_http.rs`.
