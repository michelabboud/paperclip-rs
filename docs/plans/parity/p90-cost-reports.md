# P90 · Reports of costs as the pages read them, and prices that no program said

Status: landed 2026-12-26 (bbeb665). Written 2026-12-25. Mode: production. **Lane** `lane/p90-cost-reports`, from P89 · **Next** what programs over ACP cost, then money held back for runs

**What it is.** The page of costs, and that of an agent, read names (`costCents`, `spendCents`, `budgetCents`, the tokens of plans) that most reports here did not have, and the sum of the company and its
agents were told for all time only. Now they say all that the original says. And a run that is paid by use, but whose program did not say what it cost, gets the list price of its maker. That is each
run of Codex with a key, which until now counted as free for every budget, and one of Claude that was stopped. TS: `services/costs.ts`, `codex-pricing.ts`, `anthropic-pricing.ts`.

**Threats.**
- A wrong price stops an agent, or lets it go over its budget. Only the maker's own bill is estimated: no plan, nobody between, no model without a price, and nothing where it is not known how much was
  written to a cache that costs more. The entry says `estimated`, and how it came about.
- A run pays again for the runs before it. Codex tells what its whole session used, also when it goes on with one. See BJ-e.
- A program says itself that a price is an estimate, or from where. Only the server says that.
- Whoever may read the costs sees more. The reports keep their guards; names of agents are for all members already, and what is of a hidden project keeps no name.

**Parts.** db `cost_reports.rs`, `run_costs.rs`; `services/run_costs.rs` (`estimate`), `services/model_prices.rs`; `vendor/claude.rs` (what was written to the cache), `vendor/codex.rs` (fast use).

**Decisions.**
- **BJ-a** Without a period a report is of this month, as in TS. Before, it was of all time. `period=all` is that.
- **BJ-b** All rows are told, unless `limit` is given. Before, it was a hundred, so that the sums of a page could be too small.
- **BJ-c** The names from before (`amountSubCents`, `spendCents`, `totalAmountSubCents`) stay beside those of the original. `GET …/costs/by-agent` is a list now, no longer `{ byAgent }`, and
  `…/costs/summary` has no `byAgent` any more. Agents may read both as before, and see more there now: the budget, the tokens and the status of all agents. TS also asks agents for `company_scope:read`.
- **BJ-d** Fast use of Codex costs twice as much, as in TS. Here also when it is asked for by arguments.
- **BJ-e** (differs from TS) A run keeps the totals that Codex told of its session (`sessionTotals`), and is booked with what came on top since the last run of that session. TS books the totals with each run, so
  that ten equal runs on a task cost as much as fifty-five. When a run goes on with a session of which no totals are kept, as from before this change, it stays `unpriced`, and its tokens are those of the session.
- **BJ-f** (differs from TS) A date without a time as `to` covers that whole day, in all reports of costs, as it did before in most of them. In TS it leaves that day out. The pages send full times.
- **BJ-g** A wrong period or date is 400 in all these reports, as in TS. Before, it was 422 in those by provider, biller, project, and agent with model.
- **BJ-h** A stopped run of Claude whose messages are of several models gets no estimate, as no one price is right.

**Known limits.** When Codex shortens a long session it can begin to count anew, so that the run after that is booked with a little too much or too little. Runs over ACP are still without a price. Codex without a model in its settings does not say which it used, so that such a run stays `unpriced`.

**Checks.** `paperclip-db/tests/store.rs`, `tests/routes_issues.rs`, `services/run_costs.rs`, `vendor/claude.rs`. Also what the reviews of P88 and P89 missed, in `services/run_accounts.rs`.
