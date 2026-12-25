# W4-23 Short acknowledgements by a quick model

Status: running, written 2026-12-25. Follows W4-25, with which it shares the account, the booking and the calls. TS:
`routes/fast-responses.ts`, `services/fast-responses.ts`, `services/fast-response-provider.ts`,
`services/fast-response-models.ts`, `services/openrouter-models.ts`, `packages/shared/src/fast-response.ts`.

Part 1 (this one): `GET` and `PUT /companies/:companyId/fast-response`, `GET …/models`, `GET …/availability`,
`POST …/test`, `GET …/history`. Part 2: the acknowledgements in tasks themselves.

## Outcome

- With `enableFastResponses` on for the instance, a manager of connections chooses a shared connection with a key and one
  of its models. A test lets it write one acknowledgement for a fixed sample, within three seconds.
- Anthropic, OpenAI, Google, xAI, OpenRouter, Bedrock and gateways are each asked in their own words
  (`services/text_provider.rs`), without tools and with as little thinking as the model allows.
- Each call is written down before it is sent and its cost after that, also when its text cannot be shown.
- W4-32 (summaries of responsibilities) writes with the same choice.

## Threat sketch

- What: the key of a shared connection, the money of the company, later the words of a private task.
- Who: a member without the right to manage connections, somebody who was removed, a provider or gateway that answers
  wrongly, a text that tries to speak for the agent.
- Way in: the settings, the test, a connection that changed between the check and the call, the text that comes back.
- Answer: only a manager sets, tests or lists models. The account is checked again in the transaction that takes a call up.
  Nothing is sent twice, no redirect is followed. A text with links, questions, mentions of all, code or thoughts is
  dropped. What a provider says when it fails is neither stored nor shown.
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
- **F-d** A call that the server forgot is closed 30 seconds after its three seconds, with an unknown cost.
- **F-e** The list of OpenRouter is kept for a minute and asked for without any key.
- **F-f** As D-c, D-d and D-g of W4-25: the same limits, no provenance of prices, and the reason after a late change.

Tests: `routes_fast_responses.rs`, `fast_responses.rs`, `text_provider.rs`, `model_prices.rs`, `model_http.rs`.
