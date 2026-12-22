# W4-33 — Onboarding chat and greeting

Wave-4 plan. Research: workflow 6 angles + synthesis (TS
`routes/onboarding-chat.ts`, `services/onboarding-chat.ts`,
`packages/shared/src/question-set.ts`; builder re-verified
against source). First = W4-34 (landed `ec78db7`). **No
migration** — greeting eligibility is derived state.

## Scope

Build: store `ensure_onboarding_chat` (find-or-create unnumbered
conversation + seed-context description + activity),
`get_onboarding_conversation`, `prepare_onboarding_greeting`
(system welcome comment + human-only welcome-choice interaction,
exactly once, no wake), and the two POST routes with TS-parity
gates.

**Deferred loudly:** model-voiced greeting run (W4-33b),
wake-on-answer delivery, interview work-lookup,
`suggest_tasks` acceptance, legacy greeting-run dedupe
(unreachable in v1), realtime publish. `enableAgentChat`
feature gate omitted (unreachable in TS; named divergence).
`agentRef` UUID-only (slug/ambiguous follow-up).

## Frozen decisions

- **D1** No migration; 0106 stays free.
- **D2** agentRef: UUID parse + same-company fence; else 404
  `Agent not found`.
- **D3** Gates (both POSTs, TS order): anon 401 `Unauthorized` →
  company access (agent-foreign 403, scoped-key
  company_scope_denied/scope_denied, no-access 403, active 403,
  viewer 403) → board-user 403 `Board user access required` →
  agent resolution. LocalImplicit bypasses company block;
  identity via `p13_presence_user` (`local-board` sentinel).
  No body validation (TS reads none).
- **D4** Find-or-create by (company, agent, user) triple;
  unnumbered insert: title `Chat with {name}`, scope chat,
  private, origin onboarding_chat, waiting/in_review,
  assignee=agent; unique-index race → re-select.
- **D5** Description JSON (create only): `{organization,
  goals[company-level], initialIdea, initialDetails}` with
  explicit nulls when seed absent.
- **D6** Greeting predicate derived (origin + generation 0 +
  zero live comments); greeting POST pre-fetches by triple
  (miss → 404 `Conversation not found`, also the privacy gate).
  Welcome choice: ask_user_questions, idempotency
  `onboarding-welcome-choice:<issueId>`, human_only +
  wake_assignee, payload v1 two questions.
- **D7** Greeting writes one system comment (exact curly-
  apostrophe body + metadata) + card + activities in one tx;
  neither POST wakes anything.
- **D8** Exact strings frozen (401/403s/404s above); greeting
  body `{started, runId}` with runId always null in v1.
- **D9/D10** Feature gate omitted; legacy run branch deferred.

## Steps

- **S1** Store ensure + get ops + tests (seed present/absent,
  replay identity, separate triples).
- **S2** Store greeting tx + tests (once-only, predicate ends,
  zero wakeups).
- **S3** Routes module + gates + tests; wiring + catalog.
- **S4** CI lanes; fmt/clippy; commit/push/dispatch.

## Build record

S1+S2: store ops + 4 tests green. S3: routes module + 3
in-module tests green (gate matrix exact strings, open/replay/
greeting/privacy, local-board identity). S4: CI lanes wired;
fmt clean; clippy clean.
