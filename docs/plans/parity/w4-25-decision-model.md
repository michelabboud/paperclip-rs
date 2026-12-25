# W4-25 The model that answers small questions

Status: landed 2026-12-25 (33a46be), written 2026-12-25. Follows W5-20 (AI connections) and the limits of W4-21. TS: `routes/decision-models.ts`,
`services/decision-models.ts`, `services/decision-model-provider.ts`, `packages/shared/src/decision-models.ts`.

`GET` and `PUT /companies/:companyId/decision-model`, `GET …/availability`, `POST …/test`, `GET …/history`.

## Outcome

- A manager of connections chooses a shared OpenAI or OpenRouter connection whose model answers small questions of the
  server with numbers: how likely something is, which of some choices fits, where on a scale it is.
- A test asks a sample question. Everybody in the company can see whether it can be used, and what was asked and what it
  cost, but not the question or the answer.
- Each question is written down before it is sent, and its cost after that.

## Threat sketch

- What: the key of a shared connection, the money of the company, the words of a private task.
- Who: a member without the right to manage connections, somebody who was removed, an agent, a provider that answers
  wrongly.
- Way in: the settings, the test, a connection that changed between the check and the call, the errors of a provider.
- Answer: only a manager sets or tests it, and the caller cannot name the question, the model or the person. Connection,
  grant, secret, membership and limits are checked again in the transaction that writes the question down. Nothing is sent
  twice. What a provider says when it fails is neither stored nor shown. The history shows a task only to its readers.

## Decisions

- **D-a** The call and its booking go on when the caller hangs up. If booking fails three times, or the server stops, the
  question is closed after two minutes with an unknown cost, and is not asked again.
- **D-b** In TS a late receipt corrects a cost through its ledger of corrections. That is not in this port, so an unknown
  cost is filled in once, and a known one never changes.
- **D-c** The limits of the company that stop the timers of agents stop questions too (`agent_timers::spent_on`). No amount
  is set aside for a question, as no limit here asks for that. The reservation only says that a cost is still open.
- **D-d** Where a price comes from (`pricingProvenance`) is not stored, as the port has no place for it yet. The price
  itself is in `decision_provider.rs`.
- **D-e** Only persons can ask for now, as the test in the settings is the only use, in TS too. An agent can ask whether it
  could. What nobody asked for (`allowBackground`) is only stored.
- **D-f** An answer has to fit each question, else there is none. A cost of more than 10,000 dollars is not believed.

- **D-g** When something changes after the key was opened, the reason is always `connection_unavailable`. That a setting
  was changed is logged after it is saved, as elsewhere in the port, not in the same transaction. In TS the rows that are
  checked are locked; here one that is revoked in the same moment can still be used once.

Tests: `routes_decision_model.rs`, `decision_provider.rs`.
