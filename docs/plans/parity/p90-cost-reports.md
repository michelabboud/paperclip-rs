# P90 · Reports of costs as the pages read them, and prices that no program said

Status: running. Written 2026-12-25. Mode: production. **Lane** `lane/p90-cost-reports`, from P89 · **Next** what programs over ACP cost, then money held back for runs

**What it is.** The page of costs, and that of an agent, read names (`costCents`, `spendCents`, `budgetCents`, the tokens of plans) that most reports here did not have, and the sum of the company and its
agents were told for all time only. Now they say all that the original says. And a run that is paid by use, but whose program did not say what it cost, gets the list price of its maker. That is each
run of Codex with a key, which until now counted as free for every budget, and one of Claude that was stopped. TS: `services/costs.ts`, `codex-pricing.ts`, `anthropic-pricing.ts`.

**Threats.**
- A wrong price stops an agent, or lets it go over its budget. Only the maker's own bill is estimated: no plan, nobody between, no model without a price, and nothing where it is not known how much was
  written to a cache that costs more. The entry says `estimated`, and how it came about.
- A program says itself that a price is an estimate, or from where. Only the server says that.
- Whoever may read the costs sees more. The reports keep their guards; names of agents are for all members already, and what is of a hidden project keeps no name.

**Parts.** db `cost_reports.rs`, `run_costs.rs`; `services/run_costs.rs` (`estimate`), `services/model_prices.rs`; `vendor/claude.rs` (what was written to the cache), `vendor/codex.rs` (fast use).

**Decisions.**
- **BJ-a** Without a period a report is of this month, as in TS. Before, it was of all time. `period=all` is that.
- **BJ-b** All rows are told, unless `limit` is given. Before, it was a hundred, so that the sums of a page could be too small.
- **BJ-c** The names from before (`amountSubCents`, `spendCents`, `totalAmountSubCents`) stay beside those of the original. `GET …/costs/by-agent` is a list now, no longer `{ byAgent }`.
- **BJ-d** Fast use of Codex costs twice as much, as in TS.

**Known limits.** Runs over ACP are still without a price. Codex without a model in its settings does not say which it used, so that such a run stays `unpriced`.

**Checks.** `paperclip-db/tests/store.rs`, `tests/routes_issues.rs`, `services/run_costs.rs`, `vendor/claude.rs`. Also what the reviews of P88 and P89 missed, in `services/run_accounts.rs`.
