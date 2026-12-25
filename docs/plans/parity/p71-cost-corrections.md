# P71 · Costs are corrected, with a reason

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. W2-29 of wave 2. TS: `services/accounting-corrections.ts`, `services/billing-reconciliation.ts`
(`adjust`, `adjustments`), `routes/costs.ts`.

**Goal.** Who looks after the costs of a company says what one really was, when an invoice or a price list says something else than the program did. What it
was before, who changed it and why stays there.

**Threat sketch.** Who: a member who only reads, a member of another company, two people at once, and a request that is sent twice. Through: the address and
the numbers in it. They must not change a cost unseen, twice, to a sum that breaks all others, or on the word of an invoice about something else.

**How.** One step takes the correction down (`cost_adjustments`, migration 0174), changes the cost, and tells it in the feed. It is refused when the cost is
not any more what the person saw. A line of an invoice can prove a correction once, when it is about this cost and says that amount.

**Decisions.**
- **CC-a** Who may write in a company may correct its costs, as in TS. Those who only read may not.
- **CC-b** At most 100,000 dollars, as for each other cost, since a sum that is too large makes every report fail. TS takes more.
- **CC-c** Reasons and proofs are masked like other texts, as somebody can paste a key.
- **CC-d** A budget counts the corrected cost from the next look on. An agent that was stopped for its budget is not woken by that.
- **CC-e** Bad requests are 422, as everywhere in this server. (TS: 400.)
- **CC-f** Money that TS holds back for looking at what people paste (`prompt_injection`) is not let go, as nothing holds it back here yet.

**Checks.** Tests in `routes_cost_corrections.rs`.
