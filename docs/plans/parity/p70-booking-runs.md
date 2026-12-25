# P70 · What a run cost is booked, once and for sure

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. W2-30 of wave 2, and what it needs. TS: `services/run-cost-accounting.ts`,
`services/accounting-integrity.ts` (`retry`), `routes/costs.ts`, `resolve…BillingType` of the adapters.

**Goal.** Until now a run was booked with its money alone, after it had ended: no tokens, nothing for a run without a price, what a plan pays for as if it
were money spent, and nothing at all when the booking failed or the server stopped then. So most reports of costs had nothing to show, and a budget could
stop agents that cost nothing more.

**Threat sketch.** Who: a member who asks again and again, an agent that reports odd numbers, and a server that stops in between. Through: the addresses, what
a program prints, and the moment between the end of a run and its booking. They must not book a run twice, lose what it cost, make a sum less, or put it on
the task of another company.

**How.** The change that ends a run also marks it as not booked. `book_run` saves the costs, adds them to what was spent, and takes the mark away, all or
nothing, under a key that is there once. What is left is tried again each minute, and by whoever asks (`POST …/accounting/retry`,
`…/costs/retry-accounting`).

**Decisions.**
- **RB-a** Who is billed is told from the environment of the run, as in TS: without a key it is the plan (`subscription_included`), which costs nothing more.
  Claude also says itself which key it used, and that overrules it.
- **RB-b** `ANTHROPIC_AUTH_TOKEN` means somebody between, whose prices nobody knows (`unknown`), and what Claude says it cost counts. TS takes it for a plan,
  so that a budget would never stop such an agent. Google's cloud (`CLAUDE_CODE_USE_VERTEX`) is paid by use, as Amazon's is,
  and so are all other clouds that Claude knows, a profile of its console, and a gateway. An address other than Anthropic's own is `unknown`, too.
- **RB-c** A run with a model and without a price is `unpriced`. TS estimates some from lists of prices; that comes later.
- **RB-d** Only a run that reported something is booked. TS also books an empty line for each run of a program without a model.
- **RB-e** What this server had to say too late, as another took the run over, is kept and booked once the run is over.
- **RB-f** No entry in the feed for each cost (`cost.reported` in TS), as none was made until now. Asking to book again is there.
- **RB-h** A price of more than 100,000 dollars for one run is taken for none (`unpriced`), and more tokens than the column holds are cut, as sums of such
  numbers would make every report fail.
- **RB-i** By hand nobody can book a cost under the key of a run.
- **RB-g** Runs that were booked before this keep their one line (`run:<id>`).

**Known limit.** A cloud, a token or an address that is only in the settings of Claude on this machine (`~/.claude/settings.json`) is not seen: such a run
counts as one of the plan.

**Not here.** Corrections of costs (P71). Costs that arrive after a run was booked, lists of prices, and holding money back while a run works.

**Checks.** Tests in `paperclip-db/src/run_costs.rs`, `services/run_costs.rs`, `routes_run_costs.rs`, `vendor/claude.rs` and `tests/phase44_tree_control.rs`.
